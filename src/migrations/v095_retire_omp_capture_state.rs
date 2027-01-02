//! Drop the launch metadata core saved for its deleted OMP breadcrumb reader. plugin-omp
//! captures the session id. A saved `Omp` capture no longer decodes, so migrations that read
//! typed rows before this one decode a stripped copy.

use super::sessions_file::{parse_rows, raw_fields, warn_ambiguous, PinnedSessions, Row};
use crate::session::AnchoredDir;
use anyhow::{Context, Result};
use serde_json::{value::RawValue, Map, Value};
use std::path::Path;

type Object = Map<String, Value>;

pub fn run() -> Result<()> {
    run_with_database(&crate::session::get_app_dir()?, |path| {
        super::v092_reconcile_acp::event_scope::migrate_with_snapshot(path, migrate_seals)
    })
}

fn run_with_database(app: &Path, migrate_database: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    use super::v045_runner_scope_ownership::{migrate_journal, JournalOutcome};
    let sessions = super::v094_handoff_native_history::preflight(app)?;
    migrate_database(&app.join("acp_events.db"))?;
    sessions.revisit(migrate_pinned)?;
    let root = AnchoredDir::open(app)?;
    let _identity = crate::session::acquire_session_identity_lock()?;
    let path = app.join(crate::session::purge_owners::FILE_NAME);
    match migrate_journal(&root)? {
        JournalOutcome::Unchanged => {}
        JournalOutcome::Rewritten => {
            tracing::info!(target: "migrations.v095", path = %path.display(), "Removed saved OMP capture state from pending purges");
        }
        // It fences deletes until repaired, which is no reason to keep AoE from starting.
        JournalOutcome::Undecodable(error) => {
            tracing::warn!(target: "migrations.v095", path = %path.display(), error = %format!("{error:#}"), "Preserved an unreadable pending purge journal; deletes stay refused until it is repaired and aoe migrate has run");
        }
    }
    sessions.verify_current()
}

/// An Applied row keeps only the attempt id. Attach checks the original attempt in SQLite.
pub(super) fn migrate_seals(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='acp_establishment_commit')",
        [],
        |row| row.get(0),
    )?;
    if !present {
        return Ok(());
    }
    let mut read = tx.prepare("SELECT session_id, seal_json FROM acp_establishment_commit")?;
    let mut rows = read.query([])?;
    let mut updates = Vec::new();
    while let Some(row) = rows.next()? {
        let rusqlite::types::ValueRef::Text(raw) = row.get_ref(1)? else {
            continue;
        };
        // Do not turn malformed or ambiguous evidence into an attachable receipt.
        let Ok(mut seal) = crate::session::serde_helpers::parse_unique(raw) else {
            continue;
        };
        if seal
            .pointer_mut("/receipt/attempt")
            .is_some_and(strip_attempt)
        {
            updates.push((row.get::<_, String>(0)?, serde_json::to_string(&seal)?));
        }
    }
    for (session, seal) in updates {
        tx.execute(
            "UPDATE acp_establishment_commit SET seal_json = ?1 WHERE session_id = ?2",
            (&seal, &session),
        )?;
    }
    Ok(())
}

/// A pending purge can hold the only copy of its session's row.
pub(crate) fn strip_purge_journal(journal: &mut Value) -> bool {
    let Some(owners) = journal.get_mut("owners").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for owner in owners {
        if let Some(row) = owner
            .pointer_mut("/request/instance")
            .and_then(Value::as_object_mut)
        {
            changed |= strip_row(row);
        }
    }
    changed
}

fn migrate_pinned(path: &Path, pinned: &PinnedSessions) -> Result<()> {
    let file = &pinned.file;
    let Some((mut snapshot, _)) = file
        .open_read_snapshot()
        .with_context(|| format!("reading {}", path.display()))?
    else {
        return Ok(());
    };
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut snapshot, &mut bytes)?;
    if bytes.trim_ascii().is_empty() {
        return Ok(());
    }
    let mut rows = match parse_rows(&bytes) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(target: "migrations.v095", path = %path.display(), %error, "Preserved an invalid session list; repair it and run aoe migrate");
            return Ok(());
        }
    };
    let ambiguous = warn_ambiguous(path, "v095", &rows);
    let mut stripped = 0;
    for row in &mut rows {
        match row {
            Row::Parsed(Value::Object(fields)) => stripped += usize::from(strip_row(fields)),
            Row::Ambiguous(raw) => {
                if let Some(cleaned) = clean_readable_row(raw) {
                    *raw = cleaned;
                    stripped += 1;
                }
            }
            _ => {}
        }
    }
    // Storage's next save keeps one of an ambiguous row's values, so its text needs a copy too.
    if stripped > 0 || ambiguous {
        pinned.backup(path, &bytes)?;
    }
    if stripped > 0 {
        file.replace_preserving_permissions(&serde_json::to_vec_pretty(&rows)?)?;
        tracing::info!(target: "migrations.v095", path = %path.display(), stripped, "Removed saved OMP capture state");
    }
    // Also on a rerun: an earlier attempt may have rewritten the file and failed to sync it.
    file.sync_parent()
}

const ROW_CAPTURES: &[&str] = &["active_execution/capture"];
const ATTEMPT_CAPTURES: &[&str] = &[
    "preimage/choice/active/capture",
    "destination/choice/active/capture",
    "switch_source/binding/choice/active/capture",
];
const HANDOFF_CAPTURES: &[&str] = &[
    "source_conversation/active/capture",
    "terminal/active/capture",
];
const LAUNCH_CAPTURES: &[&str] = &["prior/active/capture", "launched/active/capture"];

// Only the capture tokens change. The validation projection is never written back.
fn clean_readable_row(raw: &RawValue) -> Option<Box<RawValue>> {
    let mut ranges = Vec::new();
    for (prefix, paths) in [
        ("", ROW_CAPTURES),
        ("acp_establishment/attempt/", ATTEMPT_CAPTURES),
        ("terminal_handoff/", HANDOFF_CAPTURES),
        ("terminal_handoff/launch/", LAUNCH_CAPTURES),
        ("native_birth_checkpoint/", LAUNCH_CAPTURES),
    ] {
        'path: for path in paths {
            let mut current = raw;
            for key in prefix.split_terminator('/').chain(path.split('/')) {
                let fields = raw_fields(current, key).ok()?;
                match fields.as_slice() {
                    [] => continue 'path,
                    [field] => current = field,
                    _ => return None,
                }
            }
            let capture =
                crate::session::serde_helpers::parse_unique(current.get().as_bytes()).ok()?;
            if is_omp_capture(&capture) {
                let start = current.get().as_ptr() as usize - raw.get().as_ptr() as usize;
                ranges.push(start..start + current.get().len());
            }
        }
    }
    if ranges.is_empty() {
        return None;
    }
    let mut cleaned = raw.get().to_owned();
    ranges.sort_unstable_by_key(|range| range.start);
    for range in ranges.into_iter().rev() {
        cleaned.replace_range(range, "null");
    }
    if serde_json::from_str::<crate::session::Instance>(&cleaned).is_err() {
        validate_with_equal_display_fields(&cleaned).ok()?;
    }
    RawValue::from_string(cleaned).ok()
}

// Keep all other raw fields in the validation copy. Instance can ignore unknown repetitions,
// but must see repeated recognized fields itself rather than receive a last-key-wins map.
fn validate_with_equal_display_fields(raw: &str) -> serde_json::Result<()> {
    use super::v094_handoff_native_history::SESSION_DISPLAY_FIELDS;
    use serde::de::{Error, MapAccess, Visitor};
    use serde::Deserializer;

    struct DisplayProjection;
    impl<'de> Visitor<'de> for DisplayProjection {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a session object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut display = [None::<&RawValue>; SESSION_DISPLAY_FIELDS.len()];
            let mut copy = String::from("{");
            while let Some(key) = map.next_key::<&RawValue>()? {
                let value = map.next_value::<&RawValue>()?;
                let name = serde_json::from_str::<String>(key.get()).map_err(A::Error::custom)?;
                if let Some(index) = SESSION_DISPLAY_FIELDS
                    .iter()
                    .position(|field| *field == name)
                {
                    if let Some(previous) = display[index] {
                        let text =
                            |raw: &RawValue| serde_json::from_str::<Option<String>>(raw.get());
                        if text(previous).map_err(A::Error::custom)?
                            != text(value).map_err(A::Error::custom)?
                        {
                            return Err(A::Error::custom(format_args!(
                                "conflicting display field {name:?}"
                            )));
                        }
                        continue;
                    }
                    display[index] = Some(value);
                }
                if copy.len() > 1 {
                    copy.push(',');
                }
                copy.push_str(key.get());
                copy.push(':');
                copy.push_str(value.get());
            }
            copy.push('}');
            serde_json::from_str::<crate::session::Instance>(&copy)
                .map(|_| ())
                .map_err(A::Error::custom)
        }
    }

    serde_json::Deserializer::from_str(raw).deserialize_map(DisplayProjection)
}

/// Decode a row that may predate this migration.
pub(super) fn decode_row(row: &Value) -> serde_json::Result<crate::session::Instance> {
    let mut row = row.clone();
    if let Some(fields) = row.as_object_mut() {
        strip_row(fields);
    }
    serde_json::from_value(row)
}

fn strip_row(row: &mut Object) -> bool {
    let mut changed = row.remove("omp_capture_generation").is_some();
    changed |= strip_captures(row, ROW_CAPTURES);
    if let Some(authority) = row.get_mut("acp_establishment") {
        changed |= strip_establishment(authority);
    }
    if let Some(handoff) = object(row, "terminal_handoff") {
        changed |= strip_handoff(handoff);
    }
    if let Some(checkpoint) = object(row, "native_birth_checkpoint") {
        changed |= strip_launch(checkpoint);
    }
    changed
}

pub(super) fn strip_establishment(authority: &mut Value) -> bool {
    authority.get_mut("attempt").is_some_and(strip_attempt)
}

fn strip_attempt(attempt: &mut Value) -> bool {
    attempt
        .as_object_mut()
        .is_some_and(|attempt| strip_captures(attempt, ATTEMPT_CAPTURES))
}

pub(super) fn strip_handoff(handoff: &mut Object) -> bool {
    let mut changed = strip_captures(handoff, HANDOFF_CAPTURES);
    if let Some(launch) = object(handoff, "launch") {
        changed |= strip_launch(launch);
    }
    changed
}

fn strip_launch(launch: &mut Object) -> bool {
    let mut changed = launch.remove("omp_capture_metadata").is_some();
    changed |= strip_captures(launch, LAUNCH_CAPTURES);
    changed
}

fn strip_captures(parent: &mut Object, paths: &[&str]) -> bool {
    let mut changed = false;
    for path in paths {
        let (parents, key) = path.rsplit_once('/').expect("capture has a parent object");
        let mut current = Some(&mut *parent);
        for key in parents.split('/') {
            current = current.and_then(|fields| object(fields, key));
        }
        if let Some(capture) = current.and_then(|fields| fields.get_mut(key)) {
            if is_omp_capture(capture) {
                *capture = Value::Null;
                changed = true;
            }
        }
    }
    changed
}

fn is_omp_capture(capture: &Value) -> bool {
    // Mixed tags are malformed and stay for their readers to refuse.
    capture
        .as_object()
        .is_some_and(|entries| entries.len() == 1 && entries.contains_key("Omp"))
}

fn object<'a>(parent: &'a mut Object, key: &str) -> Option<&'a mut Object> {
    parent.get_mut(key).and_then(Value::as_object_mut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::sessions_file::{MigratedSessions, SessionsTarget};
    use crate::session::Instance;
    use serde_json::json;
    use std::fs;

    fn migrate_file(path: &Path) -> Result<Option<SessionsTarget>> {
        PinnedSessions::migrate(path, |pinned| migrate_pinned(path, pinned))
    }

    fn metadata() -> Value {
        json!({
            "layout": {"sessions": "/s", "managed_sessions": "/s", "terminal_sessions": "/t", "kind": "managed"},
            "launched_at_ms": 1, "launch_id": "l", "launch_marker": "m",
            "routing_fingerprint": "f", "container_runtime": null,
        })
    }

    fn execution(capture: Value) -> Value {
        json!({
            "launch_id": "l",
            "binding": {
                "agent": "omp", "stores": ["/s"], "configuration": [], "cwd": "/tmp",
                "cwd_filesystem": "host", "filesystem": "host", "exported_default_store": null,
            },
            "capture": capture, "container": null, "container_cwd": null,
        })
    }

    fn handoff(storage: &crate::session::Storage) -> Result<Instance> {
        let mut row = Instance::new("handoff", "/tmp");
        row.runtime = crate::session::View::Structured;
        row.agent_session_id = Some("terminal".into());
        row.active_execution = Some(serde_json::from_value(execution(Value::Null))?);
        row.arm_acp_establishment_for_view_switch(storage)?;
        Ok(row)
    }

    #[test]
    #[serial_test::serial]
    fn pending_and_blocked_handoffs_keep_the_original_attempt() -> Result<()> {
        use crate::acp::establishment::EstablishmentBlockReason;
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let store = crate::session::Storage::new_unwatched("default")?;
        for blocked in [false, true] {
            let mut row = handoff(&store)?;
            if blocked {
                let attempt = row
                    .acp_establishment
                    .as_ref()
                    .unwrap()
                    .attempt()
                    .unwrap()
                    .clone();
                row.block_acp_establishment(&store, &attempt, EstablishmentBlockReason::Rejected)?;
            }
            let mut old = serde_json::to_value(&row)?;
            old["acp_establishment"]["attempt"]["preimage"]["choice"]["active"]["capture"] =
                json!({"Omp": metadata()});
            std::fs::write(store.sessions_path(), json!([old]).to_string())?;
            std::fs::write(app.join(".schema_version"), "94")?;
            crate::migrations::run_migrations()?;
            let loaded = store.load()?;
            assert_eq!(loaded[0].acp_establishment, row.acp_establishment);
            assert!(loaded[0].has_unresolved_acp_establishment());
        }
        Ok(())
    }

    fn completed_receipt(
        row: &mut Instance,
        storage: &crate::session::Storage,
    ) -> Result<crate::acp::establishment::NativeEstablishmentReceipt> {
        use crate::acp::establishment::{
            NativeEstablishmentOutcome, NativeEstablishmentReceipt, NativeReplayClosure,
        };
        let attempt = row
            .acp_establishment
            .as_ref()
            .unwrap()
            .attempt()
            .unwrap()
            .clone();
        let attempt = row.bind_acp_producer(storage, &attempt, uuid::Uuid::new_v4())?;
        Ok(NativeEstablishmentReceipt {
            attempt: attempt.into(),
            owner: crate::acp::runner_lifecycle::RunnerIdentity {
                pid: 123,
                generation: 1,
                birth_fingerprint: Some(serde_json::from_value(json!({
                    "boot": vec![1u8; 32], "process": vec![2u8; 32]
                }))?),
            },
            store: None,
            transcript_shared_with_cli: Some(false),
            outcome: NativeEstablishmentOutcome::Succeeded {
                session_id: "native".into(),
            },
            replay: NativeReplayClosure {
                notifications: 0,
                closed: true,
                lost: false,
            },
        })
    }

    #[test]
    #[serial_test::serial]
    fn completed_handoff_keeps_its_certified_attach_seal() -> Result<()> {
        use crate::acp::event_store::EventStore;
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let store = crate::session::Storage::new_unwatched("default")?;
        let mut row = handoff(&store)?;
        let receipt = completed_receipt(&mut row, &store)?;
        let db = app.join("acp_events.db");
        let events = EventStore::open(&db, 0, Default::default())?;
        let mut seal = json!({"version":2,"receipt":receipt,"first":0,"through":0});
        let conn = rusqlite::Connection::open(&db)?;
        let save = |seal: &Value| {
            conn.execute(
            "INSERT OR REPLACE INTO acp_establishment_commit(session_id,seal_json) VALUES (?1,?2)",
            (&receipt.attempt.session_id, seal.to_string()),
        )
        };
        save(&seal)?;
        let proof = events.establishment_seal(&receipt)?;
        row.commit_acp_establishment(&store, &receipt, &proof, receipt.attempt.context)?;
        std::fs::write(store.sessions_path(), json!([row]).to_string())?;
        seal["receipt"]["attempt"]["preimage"]["choice"]["active"]["capture"] =
            json!({"Omp": metadata()});
        save(&seal)?;
        assert!(events.establishment_seal(&receipt).is_err());
        drop(events);
        drop(conn);
        std::fs::write(app.join(".schema_version"), "94")?;
        crate::migrations::run_migrations()?;
        let events = EventStore::open(&db, 0, Default::default())?;
        let loaded = store.load()?;
        events.establishment_seal(&receipt)?;
        events.certified_attach_store(&loaded[0], &store, &receipt.owner)?;
        assert_eq!(crate::session::migration_backups(&db)?.len(), 1);
        Ok(())
    }

    #[test]
    fn strips_every_saved_location_once_and_nothing_else() -> Result<()> {
        let row = |capture: Value| {
            let state = json!({"session_id": "sid", "active": execution(capture.clone())});
            json!({
                "id": "a",
                "active_execution": execution(capture),
                "terminal_handoff": {
                    "source_conversation": state, "terminal": state,
                    "launch": {"generation": 1, "prior": state, "launched": state},
                },
                "native_birth_checkpoint": {"generation": 1, "prior": state, "launched": state},
                // A name match outside the known places is not ours to touch.
                "opaque": {"omp_capture_metadata": 1, "capture": {"Omp": 2}},
            })
        };
        let mut old = row(json!({"Omp": metadata()}));
        old["omp_capture_generation"] = json!("g");
        old["terminal_handoff"]["launch"]["omp_capture_metadata"] = metadata();
        old["native_birth_checkpoint"]["omp_capture_metadata"] = metadata();
        let other = row(json!({"Hooks": "/hooks"}));
        let mixed = row(json!({"Omp": null, "Hooks": "/hooks"}));

        // Through a linked profile directory, as an account switcher makes.
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("default"))?;
        std::os::unix::fs::symlink("default", root.path().join("alias"))?;
        let path = root.path().join("alias/sessions.json");
        std::fs::write(&path, serde_json::to_vec(&json!([old, other, mixed]))?)?;
        for _ in 0..2 {
            migrate_file(&path)?;
            let migrated: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            assert_eq!(migrated, json!([row(Value::Null), other, mixed]));
            assert_eq!(crate::session::migration_backups(&path)?.len(), 1);
        }
        Ok(())
    }

    fn purge_journal(row: &Instance, version: u32, capture: Value) -> String {
        let mut row = serde_json::to_value(row).unwrap();
        row["active_execution"] = execution(capture);
        json!({"version": version, "owners": [{
            "token": uuid::Uuid::nil(), "session_id": row["id"], "profile": "default",
            "generation": 0, "protection": {"paths": [], "branches": []},
            "runner": {"state": "unresolved", "error": "e"}, "additional_protection": null,
            "request": {
                "session_id": row["id"], "instance": row, "delete_worktree": false,
                "delete_branch": false, "delete_sandbox": false, "force_delete": false,
                "detach_hooks": true, "keep_scratch": true,
            },
        }]})
        .to_string()
    }

    #[test]
    #[serial_test::serial]
    fn main_and_preview_upgrades_preserve_decisions_in_profiles_and_frozen_purges() -> Result<()> {
        for (version, preview) in [(93, false), (94, false), (94, true)] {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let app = crate::session::get_app_dir()?;
            let store = crate::session::Storage::new_unwatched("default")?;
            let mut row = Instance::new("handoff", "/tmp/repo");
            let mut intent = crate::session::test_support::launch_owed_handoff(&row);
            intent.preserve_native_history = !preview;
            row.terminal_handoff = Some(Box::new(intent));
            let mut owner: Value = serde_json::from_str(&purge_journal(&row, 3, Value::Null))?;
            let frozen = &mut owner["owners"][0]["request"]["instance"];
            if version == 93 {
                frozen["terminal_handoff"]
                    .as_object_mut()
                    .unwrap()
                    .remove("preserve_native_history");
                frozen["acp_session_id"] = json!("failed");
                frozen["resume_probe_failed_sid"] = json!("failed");
            }
            if !preview {
                frozen["terminal_handoff"]["source_conversation"]["active"] =
                    execution(json!({"Omp":metadata()}));
            }
            fs::write(store.sessions_path(), json!([frozen]).to_string())?;
            let journal = app.join(crate::session::purge_owners::FILE_NAME);
            fs::write(&journal, owner.to_string())?;
            super::super::set_version(version)?;
            crate::migrations::run_migrations()?;
            let loaded = store.load()?;
            let frozen: Value = serde_json::from_slice(&fs::read(journal)?)?;
            let saved = &frozen["owners"][0]["request"]["instance"]["terminal_handoff"];
            assert_eq!(saved["preserve_native_history"], !preview);
            let sessions: Value = serde_json::from_slice(&fs::read(store.sessions_path())?)?;
            assert_eq!(sessions[0]["terminal_handoff"], *saved);
            let handoff = loaded[0].terminal_handoff.as_deref().unwrap();
            assert_eq!(handoff.preserve_native_history, !preview);
            if !preview {
                let active = handoff.source_conversation.active.as_ref().unwrap();
                assert_eq!(active.launch_id, "l");
                assert!(active.capture.is_none());
            }
            assert_eq!(super::super::get_current_version(), 95);
        }
        Ok(())
    }

    #[test]
    fn an_old_purge_journal_decodes_clean_for_migration_and_restore() -> Result<()> {
        use crate::session::purge_owners::{upcast_journal, JournalInput};
        let row = Instance::new("omp", "/tmp/repo");
        let clean = purge_journal(&row, 3, Value::Null);
        for version in [2, 3] {
            let old = purge_journal(&row, version, json!({"Omp": metadata()}));
            for input in [JournalInput::Migration, JournalInput::CompleteBackup] {
                assert_eq!(upcast_journal(&old, input)?.as_ref(), clean.as_bytes());
            }
            let legacy = old.replacen(r#""instance":{"#, r#""instance":{"view":"structured","#, 1);
            let restored = upcast_journal(&legacy, JournalInput::CompleteBackup)?;
            let journal: Value = serde_json::from_slice(&restored)?;
            let instance = &journal["owners"][0]["request"]["instance"];
            assert_eq!(instance["runtime"], "structured");
            assert!(instance.get("view").is_none());
            assert!(instance["active_execution"]["capture"].is_null());
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn positional_purge_records_cannot_replay_an_unchecked_handoff() -> Result<()> {
        use crate::session::purge_owners::{protection, upcast_journal, JournalInput, FILE_NAME};
        let mut row = Instance::new("handoff", "/tmp/repo");
        row.terminal_handoff = Some(Box::new(crate::session::test_support::launch_owed_handoff(
            &row,
        )));
        let mut journal: Value = serde_json::from_str(&purge_journal(&row, 3, Value::Null))?;
        let owner = &mut journal["owners"][0];
        owner["request"]["instance"]["terminal_handoff"]
            .as_object_mut()
            .unwrap()
            .remove("preserve_native_history");
        let mut positional_request = owner.clone();
        positional_request["request"] = json!([
            row.id,
            owner["request"]["instance"],
            false,
            false,
            false,
            false,
            true,
            true
        ]);
        let positional_owner = json!([
            owner["token"],
            row.id,
            "default",
            0,
            owner["protection"],
            owner["runner"],
            owner["request"],
            null
        ]);
        for record in [positional_request, positional_owner] {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let path = crate::session::get_app_dir()?.join(FILE_NAME);
            let bytes = json!({"version": 3, "owners": [record]}).to_string();
            fs::write(&path, &bytes)?;
            super::super::set_version(94)?;
            crate::migrations::run_migrations()?;
            assert_eq!(super::super::get_current_version(), 95);
            assert_eq!(fs::read_to_string(path)?, bytes);
            let store = crate::session::Storage::new_unwatched("default")?;
            assert!(protection(&store, None).is_err());
            assert!(upcast_journal(&bytes, JournalInput::CompleteBackup).is_err());
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn startup_cleans_a_pending_purge_and_keeps_a_damaged_journal() -> Result<()> {
        let row = Instance::new("omp", "/tmp/repo");
        let old = purge_journal(&row, 3, json!({"Omp": metadata()})).into_bytes();
        let clean = purge_journal(&row, 3, Value::Null).into_bytes();
        let mixed = purge_journal(&row, 3, json!({"Omp": null, "Hooks": "/hooks"})).into_bytes();
        let damaged = [
            mixed,
            Vec::new(),
            b"\xff".to_vec(),
            b"{}".to_vec(),
            b"[3,[]]".to_vec(),
            br#"{"version":3,"owners":[],"\uDEAD":1}"#.to_vec(),
            br#"{"version":3,"owners":{}}"#.to_vec(),
            br#"{"version":3,"owners":[null,{"request":{}}]}"#.to_vec(),
        ]
        .map(|bytes| (bytes.clone(), bytes));
        for (before, after) in [(old, clean)].into_iter().chain(damaged) {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let app = crate::session::get_app_dir()?;
            let journal = app.join(crate::session::purge_owners::FILE_NAME);
            std::fs::write(&journal, &before)?;
            std::fs::write(app.join(".schema_version"), "94")?;
            crate::migrations::run_migrations()?;
            assert!(!crate::migrations::has_pending_migrations());
            assert_eq!(std::fs::read(&journal)?, after);
            let backups = crate::session::migration_backups(&journal)?;
            assert_eq!(backups.len(), usize::from(before != after));
            if before == after {
                let store = crate::session::Storage::new_unwatched("default")?;
                assert!(crate::session::purge_owners::protection(&store, None).is_err());
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn aoe_migrate_reports_a_damaged_journal_and_cleans_a_repaired_one() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        crate::tmux::tool_retirement::initialize(&app)?;
        let current = crate::migrations::current_schema_version().to_string();
        std::fs::write(app.join(".schema_version"), current)?;
        let journal = app.join(crate::session::purge_owners::FILE_NAME);
        std::fs::write(&journal, "{")?;
        assert!(crate::migrations::run_migrations_announced(None).is_err());
        assert_eq!(std::fs::read(&journal)?, b"{");

        let row = Instance::new("omp", "/tmp/repo");
        std::fs::write(&journal, purge_journal(&row, 3, json!({"Omp": metadata()})))?;
        // Scope recovery comes after the cleanup and may still refuse the unresolved runner.
        _ = crate::migrations::run_migrations_announced(None);
        let clean = purge_journal(&row, 3, Value::Null);
        assert_eq!(std::fs::read_to_string(&journal)?, clean);
        Ok(())
    }

    #[test]
    fn a_session_list_that_cannot_be_read_is_retried_but_a_damaged_one_is_kept() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sessions.json");
        std::fs::create_dir(&path)?;
        assert!(migrate_file(&path).is_err());
        std::fs::remove_dir(&path)?;
        let repeated = br#"[{"id": "a", "id": "b", "omp_capture_generation": "g"}]"#;
        for damaged in [b"{".as_slice(), b"\xff", repeated] {
            std::fs::write(&path, damaged)?;
            migrate_file(&path)?;
            assert_eq!(std::fs::read(&path)?, damaged);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_profile_lookup_error_keeps_the_schema_pending() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let profiles = app.join("profiles");
        std::fs::create_dir_all(&profiles)?;
        std::os::unix::fs::symlink("loop", profiles.join("loop"))?;
        std::fs::write(app.join(".schema_version"), "94")?;
        assert!(crate::migrations::run_migrations().is_err());
        assert!(crate::migrations::has_pending_migrations());
        Ok(())
    }

    #[test]
    fn a_profile_link_that_moves_mid_migration_leaves_the_other_profile_alone() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("profiles"))?;
        let [first, second] = ["first", "second"].map(|name| root.path().join(name));
        let old = |id: &str| json!([{"id": id, "omp_capture_generation": "g"}]).to_string();
        for (profile, id) in [(&first, "a"), (&second, "b")] {
            std::fs::create_dir(profile)?;
            std::fs::write(profile.join("sessions.json"), old(id))?;
        }
        let alias = root.path().join("profiles/alias");
        std::os::unix::fs::symlink(&first, &alias)?;
        let path = alias.join("sessions.json");
        let lock = crate::session::STORAGE_LOCK_FILENAME;
        let held = crate::session::acquire_storage_flock(&first, lock)?;
        let (waiting, contended) = std::sync::mpsc::channel();
        let app = root.path().to_path_buf();
        let migration = std::thread::spawn(move || {
            let _observer = crate::session::observe_lock_contention_for_test(waiting);
            MigratedSessions::run(&app, migrate_file)?.verify_current()
        });
        contended.recv_timeout(std::time::Duration::from_secs(10))?;
        std::fs::remove_file(&alias)?;
        std::os::unix::fs::symlink(&second, &alias)?;
        drop(held);

        assert!(migration.join().unwrap().is_err(), "the new target is owed");
        let read = |profile: &Path| std::fs::read_to_string(profile.join("sessions.json"));
        assert_eq!(
            serde_json::from_str::<Value>(&read(&first)?)?,
            json!([{"id": "a"}])
        );
        let backups = crate::session::migration_backups(&first.join("sessions.json"))?;
        assert_eq!(std::fs::read_to_string(&backups[0].1)?, old("a"));
        assert_eq!(read(&second)?, old("b"));
        assert_eq!(std::fs::read_dir(&second)?.count(), 1, "no lock or backup");

        migrate_file(&path)?;
        assert_eq!(
            serde_json::from_str::<Value>(&read(&second)?)?,
            json!([{"id": "b"}])
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_profile_relinked_during_the_purge_wait_keeps_the_schema_pending() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let old = r#"[{"omp_capture_generation":"g"}]"#;
        let [first, second] = ["first", "second"].map(|name| home.path().join(name));
        for profile in [&first, &second] {
            std::fs::create_dir(profile)?;
            std::fs::write(profile.join("sessions.json"), old)?;
        }
        std::fs::create_dir_all(app.join("profiles"))?;
        let alias = app.join("profiles/alias");
        std::os::unix::fs::symlink(&first, &alias)?;
        std::fs::write(app.join(".schema_version"), "94")?;

        let journal = crate::session::purge_owners::FILE_NAME;
        let (lock, lock_path) = AnchoredDir::open(&app)?
            .bind_file(journal.as_ref())?
            .open_sidecar()?;
        let held = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
        let (waiting, contended) = std::sync::mpsc::channel();
        let migration = std::thread::spawn(move || {
            let _observer = crate::session::observe_lock_contention_for_test(waiting);
            crate::migrations::run_migrations()
        });
        let waited_on = contended.recv_timeout(std::time::Duration::from_secs(10))?;
        assert_eq!(waited_on.file_name(), lock_path.file_name());
        std::fs::remove_file(&alias)?;
        std::os::unix::fs::symlink(&second, &alias)?;
        drop(held);

        assert!(migration.join().unwrap().is_err());
        assert_eq!(std::fs::read(app.join(".schema_version"))?, b"94");
        let read = |profile: &Path| std::fs::read_to_string(profile.join("sessions.json"));
        assert_eq!(read(&second)?, old);
        crate::migrations::run_migrations()?;
        assert!(!read(&second)?.contains("omp_capture_generation"));
        assert!(!crate::migrations::has_pending_migrations());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_profile_relinked_during_database_migration_is_not_the_preflight_target() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let first = home.path().join("first");
        let second = home.path().join("second");
        let alias = app.join("profiles/alias");
        fs::create_dir_all(alias.parent().unwrap())?;
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        fs::write(first.join("sessions.json"), "[]")?;
        let ambiguous = r#"[{"terminal_handoff":{},"omp_capture_generation":"g"}]"#;
        fs::write(second.join("sessions.json"), ambiguous)?;
        std::os::unix::fs::symlink(&first, &alias)?;
        super::super::set_version(94)?;
        rusqlite::Connection::open(app.join("acp_events.db"))?;
        let result = run_with_database(&app, |path| {
            super::super::v092_reconcile_acp::event_scope::migrate_with_snapshot(path, |tx| {
                fs::remove_file(&alias)?;
                std::os::unix::fs::symlink(&second, &alias)?;
                migrate_seals(tx)
            })
        });
        assert!(format!("{:#}", result.unwrap_err()).contains("changed profiles"));
        assert_eq!(fs::read_to_string(alias.join("sessions.json"))?, ambiguous);
        assert_eq!(super::super::get_current_version(), 94);
        assert!(crate::migrations::run_migrations().is_err());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_repeated_ignored_key_keeps_its_omp_session_through_save() -> Result<()> {
        check_recovered_session(r#"{"ignored":1, "ign\u006fred":2,"#, None, false)
    }

    #[test]
    #[serial_test::serial]
    fn identical_titles_keep_the_omp_session_through_save() -> Result<()> {
        check_recovered_session(r#"{"tit\u006ce":"readable","#, None, false)
    }

    #[test]
    #[serial_test::serial]
    fn identical_titles_and_repeated_ignored_keys_keep_the_omp_session_through_save() -> Result<()>
    {
        check_recovered_session(
            r#"{"tit\u006ce":"readable","ignored":1,"ign\u006fred":2,"#,
            None,
            false,
        )
    }

    #[test]
    #[serial_test::serial]
    fn identical_titles_and_a_recorded_handoff_survive_in_the_same_omp_session() -> Result<()> {
        for decision in [false, true] {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let store = crate::session::Storage::new_unwatched("default")?;
            let mut instance = Instance::new("readable", "/tmp/repo");
            instance.agent_session_id = Some("native".into());
            instance.active_execution = Some(serde_json::from_value(execution(Value::Null))?);
            let mut intent = crate::session::test_support::launch_owed_handoff(&instance);
            intent.preserve_native_history = decision;
            let (handoff_id, generation) = (intent.id, intent.generation);
            let conversation = serde_json::to_value(&intent.source_conversation)?;
            instance.terminal_handoff = Some(Box::new(intent));
            let mut clean = serde_json::to_value(&instance)?;
            let handoff = &mut clean["terminal_handoff"];
            handoff["terminal"] = conversation.clone();
            handoff["launch"] = json!({
                "generation": generation, "prior": conversation, "launched": conversation,
                "capture_started_at": null, "confirm_desired_conversation": false, "receipt": null,
            });
            // Do not change similarly named plugin data.
            let capture = json!({"Omp": metadata()});
            clean["opaque"] = json!({"capture": capture});
            let mut old = clean.clone();
            let locations = [
                "/terminal_handoff/source_conversation/active",
                "/terminal_handoff/terminal/active",
                "/terminal_handoff/launch/prior/active",
                "/terminal_handoff/launch/launched/active",
                "/active_execution",
            ];
            for path in locations {
                old.pointer_mut(path).unwrap()["capture"] = capture.clone();
            }
            let raw = |row: &Value| {
                row.to_string()
                    .replacen('{', r#"{"tit\u006ce":"readable","#, 1)
            };
            let original = format!("[{}]", raw(&old));
            fs::write(store.sessions_path(), &original)?;
            super::super::set_version(94)?;
            crate::migrations::run_migrations()?;

            assert_eq!(super::super::get_current_version(), 95);
            let migrated = fs::read(store.sessions_path())?;
            let rows: Vec<&RawValue> = serde_json::from_slice(&migrated)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get(), raw(&clean));
            let backups = crate::session::migration_backups(store.sessions_path())?;
            assert_eq!(backups.len(), 1);
            assert_eq!(fs::read(&backups[0].1)?, original.as_bytes());
            store.update(|rows, _| {
                assert_eq!(rows[0].id, instance.id);
                rows[0].title = "saved".into();
                Ok(())
            })?;
            let loaded = store.load()?;
            assert_eq!(loaded.len(), 1);
            let row = &loaded[0];
            assert_eq!(row.id, instance.id);
            assert_eq!(row.title, "saved");
            assert_eq!(row.agent_session_id.as_deref(), Some("native"));
            let handoff = row.terminal_handoff.as_deref().unwrap();
            assert_eq!(handoff.id, handoff_id);
            assert_eq!(handoff.preserve_native_history, decision);
            let saved: Vec<Value> = serde_json::from_slice(&fs::read(store.sessions_path())?)?;
            assert_eq!(
                saved[0]["terminal_handoff"]["preserve_native_history"],
                decision
            );
            for path in locations {
                let active = saved[0].pointer(path).unwrap();
                assert_eq!(active["launch_id"], "l");
                assert!(active["capture"].is_null());
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_recorded_handoff_and_repeated_fields_survive_in_either_order() -> Result<()> {
        for preserve in [false, true] {
            for first in [false, true] {
                check_recovered_session(r#"{"title":"readable","#, Some(preserve), first)?;
            }
        }
        Ok(())
    }

    fn check_recovered_session(prefix: &str, preserve: Option<bool>, first: bool) -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let store = crate::session::Storage::new_unwatched("default")?;
        let instance = Instance::new("readable", "/tmp/repo");
        let mut row = serde_json::to_value(&instance)?;
        let capture = json!({"Omp": metadata()});
        row["active_execution"] = execution(capture.clone());
        let old = row.to_string().replacen('{', prefix, 1);
        let mut pending = Instance::new("pending", "/tmp/repo");
        let original = if let Some(decision) = preserve {
            let mut intent = crate::session::test_support::launch_owed_handoff(&pending);
            intent.preserve_native_history = decision;
            pending.terminal_handoff = Some(Box::new(intent));
            let handoff = serde_json::to_string(&pending)?;
            if first {
                format!("[{handoff},{old}]")
            } else {
                format!("[{old},{handoff}]")
            }
        } else {
            format!("[{old}]")
        };
        let index = usize::from(first);
        fs::write(store.sessions_path(), &original)?;
        super::super::set_version(94)?;
        crate::migrations::run_migrations()?;
        let bytes = fs::read(store.sessions_path())?;
        let rows: Vec<&serde_json::value::RawValue> = serde_json::from_slice(&bytes)?;
        assert_eq!(super::super::get_current_version(), 95);
        assert_eq!(rows[index].get(), old.replace(&capture.to_string(), "null"));
        let backups = crate::session::migration_backups(store.sessions_path())?;
        assert_eq!(fs::read_to_string(&backups[0].1)?, original);
        run()?;
        assert_eq!(fs::read(store.sessions_path())?, bytes);
        store.update(|rows, _| {
            assert_eq!(rows[index].id, instance.id);
            rows[index].title = "saved".into();
            Ok(())
        })?;
        let loaded = store.load()?;
        assert_eq!(loaded[index].id, instance.id);
        assert_eq!(loaded[index].title, "saved");
        assert_eq!(
            loaded[index].active_execution.as_ref().unwrap().launch_id,
            "l"
        );
        if let Some(decision) = preserve {
            let other = &loaded[1 - index];
            assert_eq!(other.id, pending.id);
            assert_eq!(
                other
                    .terminal_handoff
                    .as_ref()
                    .unwrap()
                    .preserve_native_history,
                decision
            );
            let saved: Value = serde_json::from_slice(&fs::read(store.sessions_path())?)?;
            assert_eq!(
                saved[1 - index]["terminal_handoff"]["preserve_native_history"],
                decision
            );
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_row_with_a_repeated_field_does_not_cost_its_neighbor() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let store = crate::session::Storage::new_unwatched("default")?;
        let old = |title: &str| {
            let mut row = serde_json::to_value(Instance::new(title, "/tmp/repo")).unwrap();
            row["active_execution"] = execution(json!({"Omp": metadata()}));
            row.to_string()
        };
        let repeated = old("repeated").replacen('{', r#"{"id":"other","#, 1);
        let original = format!("[{repeated},{}]", old("neighbor"));
        std::fs::write(store.sessions_path(), &original)?;
        std::fs::write(app.join(".schema_version"), "94")?;
        crate::migrations::run_migrations()?;

        let migrated = std::fs::read(store.sessions_path())?;
        let rows: Vec<Box<serde_json::value::RawValue>> = serde_json::from_slice(&migrated)?;
        assert_eq!(rows[0].get(), repeated);
        for _ in 0..4 {
            migrate_file(store.sessions_path())?;
        }
        assert_eq!(std::fs::read(store.sessions_path())?, migrated);
        let backups = crate::session::migration_backups(store.sessions_path())?;
        assert_eq!(std::fs::read_to_string(&backups[0].1)?, original);

        // An ordinary save drops rows that do not decode.
        store.update(|instances, _| {
            instances[0].title = "saved".into();
            Ok(())
        })?;
        let loaded = store.load()?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "saved");
        let active = loaded[0].active_execution.as_ref().expect("kept execution");
        assert!(active.capture.is_none());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_purge_journal_with_a_repeated_field_is_refused_and_kept() -> Result<()> {
        use crate::session::purge_owners;
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let journal = app.join(purge_owners::FILE_NAME);
        let backup = home.path().join("backup.json");
        let row = Instance::new("omp", "/tmp/repo");
        for version in [2, 3] {
            let repeated = purge_journal(&row, version, json!({"Omp": metadata()}))
                .replacen(r#""instance":{"#, r#""instance":{"view":"terminal","#, 1)
                .replacen(
                    r#""delete_worktree":false"#,
                    r#""delete_worktree":true,"delete_worktree":false"#,
                    1,
                );
            std::fs::write(&journal, &repeated)?;
            for (schema, starts) in [("92", false), ("93", false), ("94", true), ("44", false)] {
                std::fs::write(app.join(".schema_version"), schema)?;
                assert_eq!(crate::migrations::run_migrations().is_ok(), starts);
                assert_eq!(std::fs::read_to_string(&journal)?, repeated);
                assert!(crate::session::migration_backups(&journal)?.is_empty());
                assert!(purge_owners::protection(
                    &crate::session::Storage::new_unwatched("default")?,
                    None
                )
                .is_err());
            }
            std::fs::rename(&journal, &backup)?;
            let transaction = crate::daemon::lifecycle::Transaction::acquire_blocking_for(
                std::time::Duration::from_secs(1),
            )?;
            let serve = crate::daemon::serve_lock::try_lock_serve()?.unwrap();
            let restore = |serve: &_| {
                purge_owners::restore_from_complete_backup(&backup, &transaction, serve)
            };
            let restored = crate::daemon::serve_lock::with_inactive_serve_state(
                &transaction,
                Some(&serve),
                restore,
            );
            assert!(restored.is_err());
            assert_eq!(std::fs::read_to_string(&backup)?, repeated);
            assert!(!journal.exists());
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn retired_fields_cannot_bypass_the_purge_guard_after_a_skipped_upgrade() -> Result<()> {
        use crate::session::purge_owners;
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let store = crate::session::Storage::new_unwatched("default")?;
        let row = Instance::new("omp", "/tmp/repo");
        let original = purge_journal(&row, 3, Value::Null);
        let duplicate = original.replacen(
            r#""instance":{"#,
            r#""instance":{"omp_capture_generation":"a","omp_capture_generation":"b","#,
            1,
        );
        let path = app.join(purge_owners::FILE_NAME);
        std::fs::write(&path, &duplicate)?;
        std::fs::write(app.join(".schema_version"), "94")?;
        crate::migrations::run_migrations()?;
        assert!(purge_owners::protection(&store, None).is_err());
        assert_eq!(std::fs::read_to_string(path)?, duplicate);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn recovery_refuses_a_session_row_with_a_repeated_field() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let sessions = crate::session::get_app_dir()?.join("sessions.json");
        let row = serde_json::to_string(&Instance::new("omp", "/tmp/repo"))?;
        std::fs::write(&sessions, format!("[{row}]"))?;
        assert!(crate::migrations::recovery::profile_locks().is_ok());
        let repeated = format!("[{}]", row.replacen('{', r#"{"id":"other","#, 1));
        std::fs::write(&sessions, repeated)?;
        assert!(crate::migrations::recovery::profile_locks().is_err());
        Ok(())
    }

    /// v045 skips a file with a row it cannot decode; v048 and v060 fail on such a handoff.
    /// Handoffs did not exist before v048's release.
    #[test]
    #[serial_test::serial]
    fn an_older_install_upgrades_with_a_saved_omp_launch() -> Result<()> {
        for (version, with_handoff) in [("44", false), ("47", true)] {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let app = crate::session::get_app_dir()?;
            crate::session::purge_owners::initialize(&app)?;
            let storage = crate::session::Storage::new_unwatched("default")?;
            let mut instance = Instance::new("omp", "/tmp/repo");
            instance.agent_session_id = Some("sid".into());
            let saved = execution(json!({"Omp": metadata()}));
            let mut row = serde_json::to_value(&instance)?;
            row["active_execution"] = saved.clone();
            row["view"] = json!("terminal");
            row.as_object_mut().unwrap().remove("terminal_scopes");
            if with_handoff {
                let mut intent = crate::session::test_support::launch_owed_handoff(&instance);
                intent.terminal = Some(instance.conversation_state());
                let mut handoff = serde_json::to_value(&intent)?;
                handoff["terminal"]["active"] = saved;
                handoff.as_object_mut().unwrap().remove("outcome");
                row["terminal_handoff"] = handoff;
            }
            std::fs::write(storage.sessions_path(), serde_json::to_vec(&json!([row]))?)?;
            std::fs::write(app.join(".schema_version"), version)?;

            crate::migrations::run_migrations()?;

            let raw: Value = serde_json::from_slice(&std::fs::read(storage.sessions_path())?)?;
            assert_eq!(raw[0]["runtime"], "terminal", "v093");
            assert!(raw[0].get("view").is_none());
            if with_handoff {
                assert_eq!(raw[0]["terminal_handoff"]["outcome"], "continue", "v060");
            } else {
                assert_eq!(raw[0].get("terminal_scopes"), Some(&Value::Null), "v045");
            }
            let loaded = storage.load()?;
            let active = loaded[0].active_execution.as_ref().expect("kept execution");
            assert_eq!(active.launch_id, "l");
            assert!(active.capture.is_none());
            assert_eq!(loaded[0].agent_session_id.as_deref(), Some("sid"));
        }
        Ok(())
    }
}
