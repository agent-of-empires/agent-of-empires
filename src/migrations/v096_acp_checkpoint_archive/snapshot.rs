//! Private, standalone copies of committed history before a v096 transaction commits.

use std::ffi::{CStr, OsStr};
use std::fmt::Write as _;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use rusqlite::{
    backup::{Backup, StepResult},
    ffi, Connection, OpenFlags, Transaction, TransactionBehavior,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::super::store_fs::{barrier, sync_to_drive};

pub(super) const SNAPSHOT_SUFFIX: &str = ".pre-v096-";
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

#[derive(Clone, Copy, PartialEq, Eq)]
struct Inode(u64, u64);

impl From<&Metadata> for Inode {
    fn from(metadata: &Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }
}

/// Bind the requested route, its canonical parent, and the original database inode.
pub(crate) struct SourceIdentity {
    requested: PathBuf,
    canonical: PathBuf,
    parent: Inode,
    database: Inode,
}

impl SourceIdentity {
    pub(super) fn capture(path: &Path) -> Result<Self> {
        let canonical = path.canonicalize().context("resolve ACP history store")?;
        let this = Self {
            requested: path.to_owned(),
            parent: Inode::from(&private_parent(&canonical)?),
            database: Inode::from(&private_file(&canonical)?),
            canonical,
        };
        this.recheck_path()?;
        Ok(this)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.canonical
    }

    fn recheck_path(&self) -> Result<[Option<Inode>; 3]> {
        ensure!(
            self.requested
                .canonicalize()
                .context("resolve ACP history store again")?
                == self.canonical
                && Inode::from(&private_parent(self.path())?) == self.parent
                && Inode::from(&private_file(self.path())?) == self.database,
            "ACP history store changed during cutover"
        );
        let mut identities = [None; 3];
        for (i, suffix) in SIDECARS.into_iter().enumerate() {
            if let Some(metadata) = metadata_if_present(&with_suffix(self.path(), suffix))? {
                check_private_file(&metadata)?;
                identities[i] = Some(Inode::from(&metadata));
            }
        }
        Ok(identities)
    }

    pub(crate) fn recheck(&self, conn: &Connection) -> Result<()> {
        self.check_connection(conn)?;
        self.recheck_path()?;
        Ok(())
    }

    fn check_connection(&self, conn: &Connection) -> Result<()> {
        // Metadata alone cannot distinguish the inode SQLite opened from the current path entry.
        check_connection_path(conn, self.path())
    }
}

pub(super) struct SnapshotContext<'a> {
    source: &'a SourceIdentity,
    writer: &'a Connection,
    locked_sidecars: [Option<Inode>; 3],
}

pub(super) fn migrate(
    path: &Path,
    apply: impl FnOnce(&Transaction<'_>, &SnapshotContext<'_>) -> Result<()>,
) -> Result<()> {
    let source = SourceIdentity::capture(path)?;
    let initial_sidecars = source.recheck_path()?;
    let mut conn = open(source.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    source.recheck(&conn)?;
    sqlite(
        conn.pragma_update(None, "synchronous", "FULL"),
        "configure durable ACP history cutover",
    )?;
    // Refuse competing writers rather than waiting on an unreviewed store image.
    let tx = sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        "lock ACP history store",
    )?;
    source.check_connection(&tx)?;
    let locked_sidecars = source.recheck_path()?;
    ensure!(
        initial_sidecars
            .iter()
            .zip(locked_sidecars)
            .all(|(initial, locked)| initial.is_none() || *initial == locked),
        "ACP history store sidecars changed while taking the migration lock"
    );
    let ctx = SnapshotContext {
        source: &source,
        writer: &tx,
        locked_sidecars,
    };
    apply(&tx, &ctx)?;
    ctx.recheck()?;
    sqlite(tx.commit(), "commit ACP history cutover")
}

impl SnapshotContext<'_> {
    pub(super) fn recheck(&self) -> Result<()> {
        ensure!(
            !self.writer.is_autocommit(),
            "ACP history migration lost its transaction"
        );
        self.source.check_connection(self.writer)?;
        let sidecars = self.source.recheck_path()?;
        // The rollback journal can be created by our own writes; WAL and SHM must not change.
        ensure!(
            sidecars[..2] == self.locked_sidecars[..2],
            "ACP history store WAL sidecars changed during cutover"
        );
        Ok(())
    }

    pub(super) fn publish(&self) -> Result<String> {
        self.publish_named(Uuid::new_v4())
    }

    fn publish_named(&self, id: Uuid) -> Result<String> {
        self.recheck()?;
        let path = self.source.path();
        let parent = path
            .parent()
            .context("ACP history store has no backup directory")?;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(parent)
            .context("open ACP snapshot directory")?;
        ensure!(
            Inode::from(&dir.metadata()?) == self.source.parent,
            "ACP snapshot directory changed"
        );
        let mut stage = tempfile::Builder::new()
            .prefix(".aoe-v096-stage-")
            .tempfile_in(parent)
            .context("stage private ACP snapshot")?;
        check_named_file(stage.path(), stage.as_file())?;
        {
            // A second SQLite connection sees the committed database including WAL, never the
            // changes made by the migration transaction holding the write reservation.
            let reader = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            self.source.check_connection(&reader)?;
            self.recheck()?;
            let mut dest = open(stage.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            check_connection_path(&dest, stage.path())?;
            {
                let backup = sqlite(Backup::new(&reader, &mut dest), "start ACP snapshot")?;
                ensure!(
                    matches!(
                        sqlite(backup.step(-1), "copy ACP snapshot")?,
                        StepResult::Done
                    ),
                    "ACP snapshot was busy or incomplete"
                );
            }
            self.source.check_connection(&reader)?;
            let mode: String = sqlite(
                dest.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0)),
                "make ACP snapshot standalone",
            )?;
            ensure!(mode == "delete", "ACP snapshot depends on a journal");
            let healthy = sqlite(
                dest.query_row("PRAGMA quick_check(1)", [], |row| {
                    Ok(row.get::<_, String>(0)? == "ok")
                }),
                "check ACP snapshot integrity",
            )?;
            ensure!(healthy, "ACP snapshot failed SQLite integrity checks");
            check_connection_path(&dest, stage.path())?;
            sqlite(dest.close().map_err(|(_, err)| err), "close ACP snapshot")?;
        }
        let staged = snapshot_metadata(stage.path(), stage.as_file())?;
        let digest = digest(stage.as_file_mut())?;
        ensure!(
            file_version(&snapshot_metadata(stage.path(), stage.as_file())?)
                == file_version(&staged),
            "ACP snapshot changed while staging it"
        );
        sync_to_drive(stage.as_file()).context("sync ACP snapshot contents")?;
        self.recheck()?;
        let backup_path = backup_path(path, id);
        let published = stage
            .persist_noclobber(&backup_path)
            .map_err(|err| err.error)
            .context("publish private ACP snapshot without replacing prior copies")?;
        sync_to_drive(&dir).context("sync ACP snapshot directory")?;
        barrier(&dir).context("make ACP snapshot publication durable")?;
        let published = snapshot_metadata(&backup_path, &published)?;
        ensure!(
            Inode::from(&published) == Inode::from(&staged)
                && published.len() == staged.len()
                && published.modified()? == staged.modified()?,
            "ACP snapshot changed during publication"
        );
        self.recheck()?;
        Ok(format!("{}:{digest}", id.simple()))
    }

    pub(super) fn verify(&self, reference: &str) -> Result<()> {
        self.recheck()?;
        verify_reference(self.source.path(), reference)?;
        self.recheck()
    }
}

/// Check presence and privacy at startup without hashing the entire backup.
pub(super) fn inspect_reference(path: &Path, reference: &str) -> Result<()> {
    let source = SourceIdentity::capture(path)?;
    let (backup, _) = referenced_file(source.path(), reference)?;
    private_file(&backup)?;
    check_no_sidecars(&backup)?;
    source.recheck_path()?;
    Ok(())
}

/// Read-only verification of the private, standalone file bound by the caller's DB marker.
pub(super) fn verify_reference(path: &Path, reference: &str) -> Result<()> {
    let source = SourceIdentity::capture(path)?;
    let (path, expected) = referenced_file(source.path(), reference)?;
    // Never open a ledger-supplied path, symlink, FIFO, or device in the backup directory.
    let before = private_file(&path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .context("open recorded ACP snapshot")?;
    ensure!(
        file_version(&snapshot_metadata(&path, &file)?) == file_version(&before),
        "recorded ACP snapshot was replaced"
    );
    ensure!(
        digest(&mut file)? == expected,
        "recorded ACP snapshot contents changed"
    );
    ensure!(
        file_version(&snapshot_metadata(&path, &file)?) == file_version(&before),
        "recorded ACP snapshot changed during verification"
    );
    source.recheck_path()?;
    Ok(())
}

fn referenced_file<'a>(source: &Path, reference: &'a str) -> Result<(PathBuf, &'a str)> {
    let (id, expected) = reference
        .split_once(':')
        .context("invalid ACP snapshot reference")?;
    let lower_hex =
        |s: &str, len| s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ensure!(
        lower_hex(id, 32) && lower_hex(expected, 64),
        "invalid ACP snapshot reference"
    );
    let id = Uuid::parse_str(id).map_err(|_| anyhow!("invalid ACP snapshot reference"))?;
    Ok((backup_path(source, id), expected))
}

fn backup_path(source: &Path, id: Uuid) -> PathBuf {
    with_suffix(source, &format!("{SNAPSHOT_SUFFIX}{}.db", id.simple()))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn metadata_if_present(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).context("inspect ACP history store file"),
    }
}

fn private_parent(path: &Path) -> Result<Metadata> {
    let parent = path
        .parent()
        .context("ACP history store has no parent directory")?;
    let metadata = fs::symlink_metadata(parent).context("inspect ACP history store directory")?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o022 == 0,
        "ACP history store directory is not owner-controlled"
    );
    Ok(metadata)
}

fn private_file(path: &Path) -> Result<Metadata> {
    let metadata = fs::symlink_metadata(path).context("inspect ACP history store or snapshot")?;
    check_private_file(&metadata)?;
    Ok(metadata)
}

fn check_private_file(metadata: &Metadata) -> Result<()> {
    ensure!(
        metadata.is_file()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o7177 == 0
            && metadata.mode() & 0o400 != 0
            && metadata.nlink() == 1,
        "ACP history store, sidecar or snapshot is not a private regular file"
    );
    Ok(())
}

fn check_named_file(path: &Path, file: &File) -> Result<Metadata> {
    let held = file.metadata()?;
    ensure!(
        Inode::from(&private_file(path)?) == Inode::from(&held),
        "ACP snapshot file was replaced"
    );
    Ok(held)
}

fn snapshot_metadata(path: &Path, file: &File) -> Result<Metadata> {
    check_no_sidecars(path)?;
    check_named_file(path, file)
}

fn check_no_sidecars(path: &Path) -> Result<()> {
    for suffix in SIDECARS {
        ensure!(
            metadata_if_present(&with_suffix(path, suffix))?.is_none(),
            "ACP snapshot has an unexpected SQLite sidecar"
        );
    }
    Ok(())
}

fn file_version(m: &Metadata) -> (Inode, u64, i64, i64, i64, i64, u32) {
    (
        Inode::from(m),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
        m.mode(),
    )
}

fn digest(file: &mut File) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let size = file.read(&mut buffer).context("read ACP snapshot bytes")?;
        if size == 0 {
            let mut encoded = String::with_capacity(64);
            for byte in hash.finalize() {
                write!(encoded, "{byte:02x}")?;
            }
            return Ok(encoded);
        }
        hash.update(&buffer[..size]);
    }
}

fn open(path: &Path, mode: OpenFlags) -> Result<Connection> {
    let conn = sqlite(
        Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NOFOLLOW),
        "open existing ACP SQLite file",
    )?;
    sqlite(
        conn.busy_timeout(Duration::ZERO),
        "configure ACP SQLite lock handling",
    )?;
    Ok(conn)
}

fn sqlite<T>(result: rusqlite::Result<T>, action: &'static str) -> Result<T> {
    // SQLite error messages can include database content. Keep only the result code.
    result.map_err(|error| match error {
        rusqlite::Error::SqliteFailure(code, _) => {
            anyhow::Error::new(rusqlite::Error::SqliteFailure(code, None)).context(action)
        }
        _ => anyhow!(action),
    })
}

fn check_connection_path(conn: &Connection, path: &Path) -> Result<()> {
    let mut moved: std::ffi::c_int = 0;
    // SAFETY: conn lives through both SQLite calls; main's filename is valid until it closes.
    // SQLITE_FCNTL_HAS_MOVED takes an int pointer to compare the live descriptor with its path.
    unsafe {
        let raw = conn.handle();
        let filename = ffi::sqlite3_db_filename(raw, c"main".as_ptr());
        ensure!(
            !filename.is_null()
                && Path::new(OsStr::from_bytes(CStr::from_ptr(filename).to_bytes())) == path,
            "SQLite opened a different ACP history store or snapshot"
        );
        let code = ffi::sqlite3_file_control(
            raw,
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            std::ptr::from_mut(&mut moved).cast(),
        );
        ensure!(
            code == ffi::SQLITE_OK && moved == 0,
            "SQLite history store or snapshot moved or could not be bound"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn database(path: &Path, wal: bool) -> Connection {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        let conn = Connection::open(path).unwrap();
        if wal {
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                .unwrap();
        }
        conn.execute_batch(
            "CREATE TABLE retained (value BLOB); INSERT INTO retained VALUES (x'00FF10');",
        )
        .unwrap();
        conn
    }

    fn archive_exists(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='archive')",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn standalone_snapshot_includes_committed_wal_but_not_cutover_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let alias = dir.path().join("acp_events.db");
        symlink("history.db", &alias).unwrap();
        let writer = database(&path, true);
        let bare = dir.path().join("without-wal.db");
        fs::copy(&path, &bare).unwrap();
        assert!(Connection::open(bare)
            .unwrap()
            .prepare("SELECT value FROM retained")
            .is_err());
        let mut reference = String::new();
        migrate(&alias, |tx, ctx| {
            tx.execute_batch("CREATE TABLE archive (cutover); DELETE FROM retained;")?;
            reference = ctx.publish()?;
            ctx.verify(&reference)
        })
        .unwrap();
        inspect_reference(&alias, &reference).unwrap();
        let (backup, _) = referenced_file(&path, &reference).unwrap();
        let copy = Connection::open_with_flags(backup, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let value: Vec<u8> = copy
            .query_row("SELECT value FROM retained", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, [0, 255, 16]);
        assert!(!archive_exists(&copy));
        assert!(archive_exists(&writer));
    }

    #[test]
    fn replacement_after_the_lock_rolls_back_without_touching_the_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let original = dir.path().join("original.db");
        let replacement = dir.path().join("replacement.db");
        drop(database(&path, false));
        drop(database(&replacement, false));
        let replacement_bytes = fs::read(&replacement).unwrap();
        let mut swapped = false;
        let result = migrate(&path, |tx, _ctx| {
            tx.execute_batch("CREATE TABLE archive (cutover)")?;
            fs::rename(&path, &original)?;
            fs::rename(&replacement, &path)?;
            swapped = true;
            Ok(())
        });
        assert!(swapped);
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), replacement_bytes);
        assert!(!archive_exists(&Connection::open(original).unwrap()));
    }

    #[test]
    fn competing_writer_prevents_callback_without_creating_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let mut writer = database(&path, true);
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let err = migrate(&path, |_, _| {
            panic!("migration ran without its writer lock")
        })
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(SNAPSHOT_SUFFIX)));
        assert!(!archive_exists(&tx));
    }

    #[test]
    fn failed_publication_cannot_commit_or_replace_existing_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let db = database(&path, false);
        let id = Uuid::new_v4();
        let mut prior = String::new();
        migrate(&path, |_, ctx| {
            prior = ctx.publish_named(id)?;
            Ok(())
        })
        .unwrap();
        let err = migrate(&path, |tx, ctx| {
            ctx.verify(&prior)?;
            tx.execute_batch("CREATE TABLE archive (cutover)")?;
            ctx.publish_named(id)?;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert!(!archive_exists(&db));
        let mut retry = String::new();
        migrate(&path, |_, ctx| {
            retry = ctx.publish()?;
            Ok(())
        })
        .unwrap();
        assert_ne!(retry, prior);
        verify_reference(&path, &retry).unwrap();
        verify_reference(&path, &prior).unwrap();
    }

    #[test]
    fn verification_requires_private_snapshot_and_matching_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        drop(database(&path, false));
        let mut reference = String::new();
        migrate(&path, |_, ctx| {
            reference = ctx.publish()?;
            Ok(())
        })
        .unwrap();
        let (backup, _) = referenced_file(&path, &reference).unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(verify_reference(&path, &reference).is_err());
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&backup, b"different bytes").unwrap();
        assert!(verify_reference(&path, &reference).is_err());
        fs::remove_file(&backup).unwrap();
        symlink(&path, &backup).unwrap();
        assert!(inspect_reference(&path, &reference).is_err());
    }

    #[test]
    fn linked_source_sidecar_is_rejected_before_sqlite_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let target = dir.path().join("unrelated");
        drop(database(&path, false));
        fs::write(&target, b"unrelated").unwrap();
        symlink(&target, with_suffix(&path, "-wal")).unwrap();
        assert!(migrate(&path, |_, _| panic!("accepted a linked WAL")).is_err());
        assert_eq!(fs::read(target).unwrap(), b"unrelated");
    }
}
