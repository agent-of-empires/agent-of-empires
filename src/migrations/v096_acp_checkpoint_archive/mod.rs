//! Preserve v9 checkpoints without making them admissible to any fold.

mod evidence;
mod layout;
mod snapshot;

pub(crate) use snapshot::SourceIdentity;

#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, types::ValueRef, Connection, OpenFlags};
use sha2::{Digest, Sha256};

use crate::acp::event_store::EventStore;

pub(super) const VERSION: u32 = 96;

const CHECKPOINT: &str = "acp_control_checkpoint";
const COLUMNS: &str = "session_id, last_seq, fold_version, sidebar_status, state_json";
const ARCHIVE: &str = "acp_checkpoint_v9_archive";
const BACKUPS: &str = "acp_checkpoint_v9_backups";
const COMPLETION: &str = "acp_checkpoint_v9_completion";

// Deliberately use no affinity for the copied columns. Even malformed TEXT or a
// BLOB in a TEXT column must survive with the same SQLite type and bytes.
const CREATE: &str = "
    CREATE TABLE acp_checkpoint_v9_archive (
        incarnation TEXT NOT NULL, row_key BLOB NOT NULL,
        session_id, last_seq, fold_version, sidebar_status, state_json,
        layout TEXT NOT NULL, disposition TEXT NOT NULL,
        admission_seq INTEGER, terminal_seq INTEGER,
        PRIMARY KEY (incarnation, row_key),
        CHECK ((admission_seq IS NULL) = (terminal_seq IS NULL)),
        CHECK ((disposition = 'historical_native_failure') = (terminal_seq IS NOT NULL))
    ) WITHOUT ROWID;
    CREATE TABLE acp_checkpoint_v9_backups (reference TEXT PRIMARY KEY NOT NULL);
    CREATE TABLE acp_checkpoint_v9_completion (
        id INTEGER PRIMARY KEY CHECK (id = 1), incarnation TEXT NOT NULL,
        archive_digest BLOB NOT NULL, fresh INTEGER NOT NULL CHECK (fresh IN (0, 1))
    );";

const RECOVERY: &str = "The ACP checkpoint archive could not be verified. Keep the event database, its sidecars and backups. Stop the Daemon and restore a matching complete application backup before retrying. Do not reset the schema version.";

pub(super) fn run() -> Result<()> {
    migrate_in(&crate::session::get_app_dir()?).context(RECOVERY)?;
    tracing::info!(target: "migrations.v096", "Preserved legacy ACP control checkpoints");
    Ok(())
}

fn migrate_in(app: &Path) -> Result<()> {
    let path = app.join("acp_events.db");
    if absent(&path)? {
        return initialize_fresh(app, &path);
    }
    snapshot::migrate(&path, |tx, snapshot| {
        let store = incarnation(tx)?;
        let finished = has_table(tx, COMPLETION)?;
        if finished {
            let references = validate_completion(tx, &store)?;
            if !archive_sources(tx, &store, Scan::FindNew)? {
                for reference in references {
                    snapshot.verify(&reference)?;
                }
                return Ok(());
            }
        }
        // Take the backup before any writes can spill dirty pages. The immediate
        // transaction prevents another writer changing the committed snapshot.
        let reference = snapshot.publish()?;
        if !finished {
            tx.execute_batch(CREATE)?;
        }
        archive_sources(tx, &store, Scan::Copy)?;
        tx.execute(&format!("INSERT INTO {BACKUPS} VALUES (?1)"), [reference])?;
        write_completion(tx, &store, false)?;
        archive_sources(tx, &store, Scan::Verify)?;
        for reference in validate_completion(tx, &store)? {
            snapshot.verify(&reference)?;
        }
        Ok(())
    })
}

/// The daemon must not open a replacement or start an empty archive after the
/// outer schema marker was published. The fold never reads archived state.
pub(crate) fn open_migrated(path: &Path) -> Result<(Connection, SourceIdentity)> {
    (|| {
        let identity = snapshot::SourceIdentity::capture(path)?;
        let mut conn = Connection::open_with_flags(
            identity.path(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        identity.recheck(&tx)?;
        ensure!(
            EventStore::event_table_shape(&tx)? == crate::acp::event_store::EventTableShape::Scoped,
            "ACP event journal is missing or unsupported"
        );
        let store = incarnation(&tx)?;
        for reference in validate_completion(&tx, &store)? {
            snapshot::inspect_reference(path, &reference)?;
        }
        archive_sources(&tx, &store, Scan::Verify)?;
        identity.recheck(&tx)?;
        tx.commit()?;
        Ok((conn, identity))
    })()
    .context(RECOVERY)
}

fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1 AND type = 'table')",
        [name],
        |row| row.get(0),
    )?)
}

fn incarnation(conn: &Connection) -> Result<String> {
    let mut statement = conn.prepare("SELECT id, incarnation FROM acp_history_store")?;
    let mut rows = statement.query([])?;
    let row = rows.next()?.context("ACP history identity is missing")?;
    let id: i64 = row.get(0)?;
    let store: String = row.get(1)?;
    ensure!(
        id == 1
            && store.len() == 32
            && store.bytes().all(|b| b.is_ascii_hexdigit())
            && rows.next()?.is_none(),
        "ACP history identity is invalid"
    );
    Ok(store)
}

fn validate_completion(conn: &Connection, store: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(&format!(
        "SELECT id, incarnation, archive_digest, fresh FROM {COMPLETION}"
    ))?;
    let (id, bound, digest, fresh): (i64, String, Vec<u8>, i64) = statement
        .query_one([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
    let (computed, archive_empty, backups) = manifest(conn, store)?;
    ensure!(
        id == 1
            && bound == store
            && digest == computed
            && match fresh {
                0 => !backups.is_empty(),
                1 => archive_empty && backups.is_empty(),
                _ => false,
            },
        "invalid ACP checkpoint archive completion"
    );
    Ok(backups)
}

fn write_completion(conn: &Connection, store: &str, fresh: bool) -> Result<()> {
    let (digest, _, _) = manifest(conn, store)?;
    conn.execute(
        &format!("INSERT OR REPLACE INTO {COMPLETION} VALUES (1, ?1, ?2, ?3)"),
        params![store, digest, fresh],
    )?;
    Ok(())
}

fn manifest(conn: &Connection, store: &str) -> Result<([u8; 32], bool, Vec<String>)> {
    let mut hash = Sha256::new();
    hash.update(b"aoe-checkpoint-archive-v9\0");
    hash_value(&mut hash, ValueRef::Text(store.as_bytes()));
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS}, incarnation, row_key, layout, disposition, admission_seq, terminal_seq
         FROM {ARCHIVE} ORDER BY incarnation, row_key"
    ))?;
    let mut rows = statement.query([])?;
    let mut empty = true;
    while let Some(row) = rows.next()? {
        empty = false;
        let key = row_key(row, store)?;
        ensure!(
            row.get_ref(5)? == ValueRef::Text(store.as_bytes())
                && row.get_ref(6)? == ValueRef::Blob(&key),
            "corrupt archived ACP checkpoint"
        );
        for column in 6..11 {
            hash_value(&mut hash, row.get_ref(column)?);
        }
    }
    hash.update(b"backup-references\0");
    let mut statement = conn.prepare(&format!(
        "SELECT reference FROM {BACKUPS} ORDER BY reference"
    ))?;
    let mut backups = Vec::new();
    for reference in statement.query_map([], |row| row.get::<_, String>(0))? {
        let reference = reference?;
        hash_value(&mut hash, ValueRef::Text(reference.as_bytes()));
        backups.push(reference);
    }
    Ok((hash.finalize().into(), empty, backups))
}

fn row_key(row: &rusqlite::Row<'_>, store: &str) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    hash.update(b"aoe-checkpoint-row-v9\0");
    hash_value(&mut hash, ValueRef::Text(store.as_bytes()));
    for column in 0..5 {
        hash_value(&mut hash, row.get_ref(column)?);
    }
    Ok(hash.finalize().into())
}

fn hash_value(hash: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => hash.update([0]),
        ValueRef::Integer(n) => {
            hash.update([1]);
            hash.update(n.to_be_bytes());
        }
        ValueRef::Real(n) => {
            hash.update([2]);
            hash.update(n.to_bits().to_be_bytes());
        }
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            hash.update([if matches!(value, ValueRef::Text(_)) {
                3
            } else {
                4
            }]);
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
    }
}

#[derive(Clone, Copy)]
enum Scan {
    FindNew,
    Copy,
    Verify,
}

fn archive_sources(conn: &Connection, store: &str, scan: Scan) -> Result<bool> {
    if !has_table(conn, CHECKPOINT)? {
        return Ok(false);
    }
    let encoding: String = conn.pragma_query_value(None, "encoding", |row| row.get(0))?;
    let columns = conn
        .prepare(&format!(
            "SELECT name, pk, hidden FROM pragma_table_xinfo('{CHECKPOINT}') ORDER BY cid"
        ))?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        encoding == "UTF-8"
            && columns
                .iter()
                .map(|(name, pk, hidden)| (name.as_str(), *pk, *hidden))
                .eq(COLUMNS.split(", ").enumerate().map(|(index, name)| (
                    name,
                    i64::from(index == 0),
                    0
                ))),
        "unsupported ACP checkpoint table"
    );

    let mut source = conn.prepare(&format!(
        "SELECT {COLUMNS}, rowid FROM {CHECKPOINT} WHERE fold_version = 9"
    ))?;
    let mut archived = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM {ARCHIVE} WHERE incarnation = ?1 AND row_key = ?2"
    ))?;
    let mut rows = source.query([])?;
    let mut added = false;
    while let Some(row) = rows.next()? {
        let key = row_key(row, store)?;
        let mut matches = archived.query(params![store, key.as_slice()])?;
        if let Some(old) = matches.next()? {
            for column in 0..5 {
                ensure!(
                    row.get_ref(column)? == old.get_ref(column)?,
                    "ACP checkpoint archive key collision"
                );
            }
            continue;
        }
        match scan {
            Scan::FindNew => return Ok(true),
            Scan::Verify => bail!("ACP checkpoint has no byte-exact archive copy"),
            Scan::Copy => {}
        }
        let (layout, disposition, admission, terminal) = classify_source(conn, row)?;
        let rowid: i64 = row.get(5)?;
        conn.execute(
            &format!(
                "INSERT INTO {ARCHIVE}
                 SELECT ?1, ?2, {COLUMNS}, ?3, ?4, ?5, ?6 FROM {CHECKPOINT} WHERE rowid = ?7"
            ),
            params![
                store,
                key.as_slice(),
                layout,
                disposition,
                admission,
                terminal,
                rowid
            ],
        )?;
        added = true;
    }
    Ok(added)
}

type Classification = (&'static str, &'static str, Option<i64>, Option<i64>);

fn classify_source(conn: &Connection, row: &rusqlite::Row<'_>) -> Result<Classification> {
    let ok = |layout, disposition| Ok((layout, disposition, None, None));
    let (session, last_seq, status, json) = match (
        row.get_ref(0)?,
        row.get_ref(1)?,
        row.get_ref(3)?,
        row.get_ref(4)?,
    ) {
        (
            ValueRef::Text(session),
            ValueRef::Integer(seq),
            ValueRef::Text(status),
            ValueRef::Text(json),
        ) => (session, seq, status, json),
        _ => return ok("unidentified", "invalid_row_types"),
    };
    let layout = match layout::classify(json) {
        Ok(layout) => layout,
        Err(reason) => return ok("unidentified", reason),
    };
    let name = layout.name();
    let session = match std::str::from_utf8(session) {
        Ok(id) if !id.is_empty() && !id.contains('\0') => id,
        _ => return ok(name, "invalid_session"),
    };
    if last_seq <= 0
        || !std::str::from_utf8(status)
            .is_ok_and(|s| serde_json::from_value::<crate::session::Status>(s.into()).is_ok())
    {
        return ok(name, "invalid_coordinates_or_status");
    }
    match layout {
        layout::Layout::Main(evidence) if evidence.last_seq != last_seq => {
            ok(name, "conflicting_checkpoint_sequence")
        }
        layout::Layout::Main(evidence) => {
            match evidence::corroborate(conn, session, last_seq, &evidence)? {
                Ok(historical) => Ok((
                    name,
                    "historical_native_failure",
                    Some(historical.admission_seq),
                    Some(historical.terminal_seq),
                )),
                Err(reason) => ok(name, reason),
            }
        }
        _ => ok(name, "no_historical_claim"),
    }
}

fn absent(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err.into()),
    }
}

fn initialize_fresh(app: &Path, path: &Path) -> Result<()> {
    verify_no_expected_store(app)?;
    let temporary = tempfile::NamedTempFile::new_in(app)?;
    // Use the ordinary empty store constructor, never an old checkpoint decoder.
    drop(EventStore::open(temporary.path(), 0, Default::default())?);
    let mut conn = Connection::open(temporary.path())?;
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let tx = conn.transaction()?;
    tx.execute_batch(CREATE)?;
    let store = incarnation(&tx)?;
    write_completion(&tx, &store, true)?;
    tx.commit()?;
    conn.close().map_err(|(_, error)| error)?;
    temporary.as_file().sync_all()?;
    verify_no_expected_store(app)?;
    temporary
        .persist_noclobber(path)
        .context("publish empty ACP history store")?;
    fs::File::open(app)?.sync_all()?;
    Ok(())
}

fn verify_no_expected_store(app: &Path) -> Result<()> {
    for entry in fs::read_dir(app)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.starts_with(b"acp_events.db")
            || name.starts_with(b"cockpit_events.db")
            || name.starts_with(b"plugin_events.db")
            || matches!(
                name,
                b"serve.launch" | b"serve.rollback.launch" | b"serve.url"
            )
        {
            bail!("An ACP event store is expected but its database is missing");
        }
    }
    for path in session_inventory(app)? {
        if absent(&path)? {
            continue;
        }
        let bytes = fs::read(&path)?;
        let rows: Vec<crate::session::Instance> = serde_json::from_slice(&bytes).map_err(|_| {
            anyhow::anyhow!("cannot inventory sessions with the ACP event store missing")
        })?;
        ensure!(
            rows.iter().all(|row| !row.is_structured()
                && row.acp_session_id.is_none()
                && row.acp_establishment.is_none()
                && row.terminal_handoff.is_none()),
            "A session expects an ACP event store but its database is missing"
        );
    }
    let purge_path = app.join(crate::session::purge_owners::FILE_NAME);
    if !absent(&purge_path)? {
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(&purge_path)?).map_err(|_| {
                anyhow::anyhow!("cannot inventory pending purges with the ACP event store missing")
            })?;
        ensure!(
            state
                .get("owners")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty),
            "Pending purge records may expect a missing ACP event store"
        );
    }
    Ok(())
}

fn session_inventory(app: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = vec![app.join("sessions.json")];
    let profiles = app.join("profiles");
    if !absent(&profiles)? {
        for entry in fs::read_dir(profiles)? {
            let entry = entry?;
            if fs::metadata(entry.path())?.is_dir() {
                paths.push(entry.path().join("sessions.json"));
            }
        }
    }
    Ok(paths)
}
