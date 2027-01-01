//! Private, durable approval for a Session's first physical launch.
//!
//! Absence of a Session entry means unbound, but absence or corruption of the
//! journal never does. Only migration/first-install initialization creates it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use nix::fcntl::{openat, OFlag};
use nix::sys::stat::Mode;
use serde::{Deserialize, Serialize};

use super::anchored_fs::AnchoredDir;
use super::storage::{
    acquire_open_storage_flock, replace_anchored_file, try_acquire_open_storage_flock, StorageFlock,
};
use crate::plugin::RegistryIdentity;

const FILE: &str = "initial-launch-admissions.json";
const LOCK: &str = ".initial-launch-admissions.lock";
// A failed publication must not turn a failed clear into permission to launch.
// Keep the previous bytes until the new journal has been durably published.
const ROLLBACK: &str = ".initial-launch-admissions.rollback";
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acceptance {
    pub daemon_epoch: String,
    pub registry: RegistryIdentity,
}

impl Acceptance {
    pub fn capture(epoch: &str) -> Self {
        Self {
            daemon_epoch: epoch.to_owned(),
            registry: crate::plugin::registry_identity(),
        }
    }

    /// Check a captured setup before a Session row or journal binding exists.
    pub fn check(&self, epoch: Option<&str>) -> Result<()> {
        self.check_identity(epoch, &crate::plugin::registry_identity())
    }

    /// Serialize a pre-Session operation with the setup it accepted. The callback
    /// must be synchronous and must not perform registry lookups or journal operations.
    pub fn with_birth<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        // Initialize before taking the read guard; initialization needs the write lock.
        drop(crate::plugin::registry());
        let registry = crate::plugin::hold_registry();
        self.check_identity(None, &crate::plugin::registry_identity_held(&registry))?;
        f()
    }

    fn check_identity(&self, epoch: Option<&str>, identity: &RegistryIdentity) -> Result<()> {
        if self.registry != *identity || epoch.is_some_and(|epoch| self.daemon_epoch != epoch) {
            return Err(Refused::ChangedSetup.into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub generation: u64,
    pub acceptance: Acceptance,
}

/// Downcast this error anywhere in the chain to recognize an admission refusal.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error("The agent setup changed since this Session's first start was approved. Start the Session explicitly to approve the current setup.")]
    ChangedSetup,
    #[error("The saved first-start approval is unreadable. No agent was started; follow the first-start approval journal recovery steps in docs/upgrading.md before trying again.")]
    Unreadable {
        #[source]
        source: anyhow::Error,
    },
}

/// The canonical mutation is durable, but rollback-name cleanup is unconfirmed.
/// Callers must stop dependent admission without restoring the previous snapshot.
#[derive(Debug, thiserror::Error)]
#[error("The first-start approval change was applied, but its recovery-file cleanup could not be confirmed")]
pub struct CleanupUnconfirmed {
    #[source]
    source: anyhow::Error,
}

fn unreadable(error: anyhow::Error) -> anyhow::Error {
    Refused::Unreadable { source: error }.into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteBoundary {
    InitialPublished,
    BeforePrepareWrite,
    BeforePrepareFileSync,
    BeforePrepareDirSync,
    Prepared,
    Replaced,
    CanonicalSynced,
    Unlinked,
    CleanupSynced,
    RecordBarrier,
}

#[cfg(test)]
thread_local! {
    static WRITE_FAULT: std::cell::Cell<Option<WriteBoundary>> = const { std::cell::Cell::new(None) };
}

fn write_boundary(boundary: WriteBoundary) -> Result<()> {
    #[cfg(test)]
    if WRITE_FAULT.with(|fault| fault.get() == Some(boundary)) {
        anyhow::bail!("injected first-start journal cut at {boundary:?}");
    }
    _ = boundary;
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalData {
    version: u32,
    #[serde(deserialize_with = "unique_admissions")]
    admissions: BTreeMap<String, Admission>,
}

fn unique_admissions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Admission>, D::Error> {
    struct Admissions;
    impl<'de> serde::de::Visitor<'de> for Admissions {
        type Value = BTreeMap<String, Admission>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of unique Session approvals")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let mut entries = BTreeMap::new();
            while let Some((id, admission)) = map.next_entry::<String, Admission>()? {
                if entries.insert(id, admission).is_some() {
                    return Err(serde::de::Error::custom("duplicate first-start approval"));
                }
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Admissions)
}

impl JournalData {
    fn read(dir: &AnchoredDir) -> Result<Self> {
        let data: Self = serde_json::from_reader(std::io::BufReader::new(open_journal_file(dir)?))
            .context("reading first-start approvals")?;
        data.validate()
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self = serde_json::from_slice(bytes).context("reading first-start approvals")?;
        data.validate()
    }

    fn validate(self) -> Result<Self> {
        ensure!(
            self.version == VERSION,
            "unsupported first-start approval version"
        );
        for id in self.admissions.keys() {
            super::validate_instance_id(id)?;
        }
        Ok(self)
    }
}

struct Journal {
    dir: AnchoredDir,
    _flock: StorageFlock,
}

impl Journal {
    fn open(root: &Path) -> Result<(AnchoredDir, File)> {
        let dir = AnchoredDir::open(root)?;
        let fd = openat(
            dir.descriptor(),
            LOCK,
            OFlag::O_RDWR
                | OFlag::O_CREAT
                | OFlag::O_CLOEXEC
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )
        .context("opening first-start approval exclusion")?;
        let file = File::from(fd);
        require_private(&file)?;
        Ok((dir, file))
    }

    fn lock(root: &Path) -> Result<Self> {
        let (dir, file) = Self::open(root)?;
        Self::from_locked(dir, acquire_open_storage_flock(file, &root.join(LOCK))?)
    }

    fn try_lock(root: &Path) -> Result<Option<Self>> {
        let (dir, file) = Self::open(root)?;
        try_acquire_open_storage_flock(file)?
            .map(|flock| Self::from_locked(dir, flock))
            .transpose()
    }

    fn from_locked(dir: AnchoredDir, flock: StorageFlock) -> Result<Self> {
        require_no_rollback(&dir)?;
        Ok(Self { dir, _flock: flock })
    }

    fn read(&self) -> Result<JournalData> {
        JournalData::read(&self.dir)
    }

    fn read_for_update(&self) -> Result<(JournalData, Vec<u8>)> {
        let mut file = open_journal_file(&self.dir)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let data = JournalData::parse(&bytes)?;
        Ok((data, bytes))
    }

    fn replace(&self, bytes: &[u8]) -> Result<()> {
        replace_anchored_file(
            &self.dir.descriptor().try_clone_to_owned()?,
            std::ffi::OsStr::new(FILE),
            bytes,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?;
        write_boundary(WriteBoundary::Replaced)?;
        self.dir.sync()
    }

    fn write(&self, data: &JournalData, previous: &[u8]) -> Result<()> {
        // Honor an intentionally read-only evidence slot, including under root.
        let file = self
            .dir
            .open_regular(Path::new(FILE), usize::MAX)?
            .context("first-start approval journal disappeared")?;
        require_private(&file)?;
        ensure!(
            file.metadata()?.mode() & 0o200 != 0,
            "first-start approvals are read-only"
        );
        let bytes = serde_json::to_vec(data)?;
        // A returned write or file-sync error must not leave a published fence.
        let staging = format!(".initial-launch-admissions.{}.tmp", uuid::Uuid::new_v4());
        let path = Path::new(&staging);
        let mut rollback = self
            .dir
            .create_new_regular(path)?
            .context("first-start approval staging file already exists")?;
        let prepared = (|| -> Result<()> {
            write_boundary(WriteBoundary::BeforePrepareWrite)?;
            rollback.write_all(previous)?;
            write_boundary(WriteBoundary::BeforePrepareFileSync)?;
            rollback.sync_all()?;
            Ok(())
        })();
        drop(rollback);
        let published =
            prepared.and_then(|()| self.dir.publish_staged(path, Path::new(ROLLBACK), None));
        if !matches!(&published, Ok(true)) {
            _ = self.dir.remove_file(path);
        }
        ensure!(
            published?,
            "a first-start approval recovery copy already exists"
        );
        // Once published, the fence must be durable before canonical replacement.
        write_boundary(WriteBoundary::BeforePrepareDirSync)?;
        self.dir.sync()?;
        write_boundary(WriteBoundary::Prepared)?;
        // Any failure here retains both evidence files. Readback is not proof
        // that a failed directory sync committed, nor authority to restore older bytes.
        self.replace(&bytes)?;
        let cleanup = (|| -> Result<()> {
            write_boundary(WriteBoundary::CanonicalSynced)?;
            self.dir.remove_file(Path::new(ROLLBACK))?;
            write_boundary(WriteBoundary::Unlinked)?;
            self.dir.sync()?;
            write_boundary(WriteBoundary::CleanupSynced)
        })();
        cleanup.map_err(|source| CleanupUnconfirmed { source }.into())
    }
}

fn require_no_rollback(dir: &AnchoredDir) -> Result<()> {
    ensure!(
        dir.entry_stat(Path::new(ROLLBACK))?.is_none(),
        "an interrupted first-start approval write retained its previous bytes in {ROLLBACK}"
    );
    Ok(())
}

fn open_journal_file(dir: &AnchoredDir) -> Result<File> {
    let file = dir
        .open_regular(Path::new(FILE), usize::MAX)?
        .context("first-start approval journal is missing or is not a regular file")?;
    require_private(&file)?;
    Ok(file)
}

fn require_private(file: &File) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0,
        "first-start approval evidence must be an owned, owner-only regular file"
    );
    Ok(())
}

/// Bootstrap under the migration transaction and serve exclusion, or in an
/// isolated test directory. Never repairs or overwrites existing data.
pub fn initialize(root: &Path) -> Result<()> {
    (|| -> Result<()> {
        let dir = AnchoredDir::open(root)?;
        ensure!(
            dir.entry_stat(Path::new(LOCK))?.is_none(),
            "Found first-start approval evidence from a preview. Keep the saved files and follow the first-start approval journal recovery steps in docs/upgrading.md."
        );
        require_no_rollback(&dir)?;
        let canonical = Path::new(FILE);
        if dir.entry_stat(canonical)?.is_some() {
            ensure!(
                JournalData::read(&dir)?.admissions.is_empty(),
                "existing first-start approvals are not an empty bootstrap journal"
            );
            return dir.sync();
        }
        let bytes = serde_json::to_vec(&JournalData {
            version: VERSION,
            admissions: BTreeMap::new(),
        })?;
        let staging = format!(".initial-launch-admissions.{}.tmp", uuid::Uuid::new_v4());
        let stage = Path::new(&staging);
        let mut file = dir
            .create_new_regular(stage)?
            .context("first-start approval staging file already exists")?;
        let publish = (|| -> Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            // Publishing by hard link could leave two names after interruption.
            dir.rename_child_exclusive(stage, &dir, canonical)
        })();
        if publish.is_err() {
            _ = dir.remove_file(stage);
        }
        publish?;
        write_boundary(WriteBoundary::InitialPublished)?;
        dir.sync()
    })()
    .map_err(unreadable)
}

pub fn record(id: &str, generation: u64, acceptance: &Acceptance) -> Result<()> {
    let result = (|| -> Result<()> {
        super::validate_instance_id(id)?;
        let journal = Journal::lock(&super::get_app_dir()?)?;
        let (mut data, previous) = journal.read_for_update()?;
        if let Some(existing) = data.admissions.get(id) {
            if existing.generation != generation || existing.acceptance != *acceptance {
                return Err(Refused::ChangedSetup.into());
            }
            // An earlier unlink may have been visible but not durable. An exact
            // retry cannot publish a row until that directory barrier succeeds.
            write_boundary(WriteBoundary::RecordBarrier)?;
            return journal.dir.sync();
        }
        data.admissions.insert(
            id.to_owned(),
            Admission {
                generation,
                acceptance: acceptance.clone(),
            },
        );
        journal.write(&data, &previous)
    })();
    gate_result(result)
}

pub fn pending(id: &str) -> Result<Option<Admission>> {
    (|| -> Result<_> {
        let journal = Journal::lock(&super::get_app_dir()?)?;
        let mut data = journal.read()?;
        Ok(data.admissions.remove(id))
    })()
    .map_err(unreadable)
}

fn validate(
    data: &JournalData,
    id: &str,
    generation: u64,
    epoch: Option<&str>,
    identity: &RegistryIdentity,
) -> Result<()> {
    if let Some(admission) = data.admissions.get(id) {
        if admission.generation != generation {
            return Err(Refused::ChangedSetup.into());
        }
        admission.acceptance.check_identity(epoch, identity)?;
    }
    Ok(())
}

pub fn check(id: &str, generation: u64, epoch: Option<&str>) -> Result<()> {
    // Initialize before taking the journal or registry guard.
    _ = crate::plugin::registry_identity();
    let journal = Journal::lock(&super::get_app_dir().map_err(unreadable)?).map_err(unreadable)?;
    let data = journal.read().map_err(unreadable)?;
    let registry = crate::plugin::hold_registry();
    validate(
        &data,
        id,
        generation,
        epoch,
        &crate::plugin::registry_identity_held(&registry),
    )
}

fn remove(id: &str, generation: u64) -> Result<()> {
    gate_result((|| -> Result<()> {
        let journal = Journal::lock(&super::get_app_dir()?)?;
        let (mut data, previous) = journal.read_for_update()?;
        if data
            .admissions
            .get(id)
            .is_some_and(|entry| entry.generation == generation)
        {
            data.admissions.remove(id);
            journal.write(&data, &previous)?;
        }
        Ok(())
    })())
}

/// Call only after a launch is proven accepted, not at physical process birth.
pub fn complete(id: &str, generation: u64) -> Result<()> {
    remove(id, generation)
}

/// Request-local observation of the full approval (including proven absence).
/// Never persisted or inferred from a Session's status or lifecycle authority.
#[derive(Clone, Debug)]
pub struct ExactApproval {
    id: String,
    expected: Option<Admission>,
}

impl ExactApproval {
    pub fn capture(id: &str) -> Result<Self> {
        Self::capture_at(id, None)
    }

    /// Refuse a future anchor before an approving transition can advance the row
    /// into a generation that would accidentally match retained authority.
    pub fn capture_for(id: &str, generation: u64) -> Result<Self> {
        Self::capture_at(id, Some(generation))
    }

    fn capture_at(id: &str, generation: Option<u64>) -> Result<Self> {
        gate_result((|| -> Result<Self> {
            super::validate_instance_id(id)?;
            let journal = Journal::lock(&super::get_app_dir()?)?;
            let mut data = journal.read()?;
            let expected = data.admissions.remove(id);
            if expected.as_ref().is_some_and(|entry| {
                generation.is_some_and(|generation| entry.generation > generation)
            }) {
                return Err(Refused::ChangedSetup.into());
            }
            Ok(Self {
                id: id.to_owned(),
                expected,
            })
        })())
    }

    pub fn generation(&self) -> Option<u64> {
        self.expected.as_ref().map(|entry| entry.generation)
    }

    pub fn is_bound(&self) -> bool {
        self.expected.is_some()
    }

    fn compare(&self, id: &str, data: &JournalData) -> Result<()> {
        ensure!(
            self.id == id,
            "first-start approval belongs to another Session"
        );
        if data.admissions.get(id) != self.expected.as_ref() {
            return Err(Refused::ChangedSetup.into());
        }
        Ok(())
    }

    pub fn consume(self, id: &str) -> Result<()> {
        self.with_birth(id, |commit| commit())
    }

    /// Hold journal exclusion through controlled synchronous dispatch. The caller
    /// must call `commit` exactly once after its final checks and before spawning;
    /// a predispatch refusal or deferral may return without calling it.
    /// Acquire registry exclusion only inside `f` (journal-before-registry); never
    /// acquire storage locks, await, run hooks or recursively use the journal here.
    pub fn with_birth<T>(
        self,
        id: &str,
        f: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<T>,
    ) -> Result<T> {
        let journal = gate_result((|| Journal::lock(&super::get_app_dir()?))())?;
        self.with_locked_birth(id, journal, f)
    }

    /// For callers already holding other exclusions. `None` means journal lock
    /// contention before reading authority or invoking `f`; all errors are final.
    pub fn try_with_birth<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<T>,
    ) -> Result<Option<T>> {
        let journal = gate_result((|| Journal::try_lock(&super::get_app_dir()?))())?;
        journal
            .map(|journal| self.with_locked_birth(id, journal, f))
            .transpose()
    }

    fn with_locked_birth<T>(
        &self,
        id: &str,
        journal: Journal,
        f: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<T>,
    ) -> Result<T> {
        let (mut data, previous) = gate_result((|| -> Result<_> {
            let (data, previous) = journal.read_for_update()?;
            self.compare(id, &data)?;
            Ok((data, previous))
        })())?;
        let mut attempted = false;
        let mut commit = || -> Result<()> {
            gate_result((|| -> Result<()> {
                ensure!(
                    !attempted,
                    "first-start approval commit was already attempted"
                );
                attempted = true;
                if data.admissions.remove(id).is_some() {
                    journal.write(&data, &previous)?;
                } else {
                    journal.dir.sync()?;
                }
                Ok(())
            })())
        };
        // Registry contention and other predispatch errors belong to the caller,
        // not to journal recovery. Preserve their original typed classification.
        f(&mut commit)
    }
}

/// Carry unchanged approval across an admitted native lifecycle transition.
/// `resume` runs under the journal lock and must not acquire storage locks or
/// call journal or registry APIs. The caller retains native lifecycle exclusion.
/// A failed publication or native commit remains fail-closed.
pub fn with_resume<T>(
    id: &str,
    generation: u64,
    resume: impl FnOnce() -> Result<(T, u64)>,
) -> Result<T> {
    _ = crate::plugin::registry_identity();
    let journal = Journal::lock(&super::get_app_dir().map_err(unreadable)?).map_err(unreadable)?;
    let (mut data, previous) = journal.read_for_update().map_err(unreadable)?;
    let registry = crate::plugin::hold_registry();
    validate(
        &data,
        id,
        generation,
        None,
        &crate::plugin::registry_identity_held(&registry),
    )?;
    drop(registry);
    let (result, resumed_generation) = resume()?;
    if let Some(admission) = data.admissions.get_mut(id) {
        admission.generation = resumed_generation;
        gate_result(journal.write(&data, &previous))?;
    }
    Ok(result)
}

/// Compare-remove after a successful rollback of the corresponding create.
pub fn forget(id: &str, generation: u64) -> Result<()> {
    remove(id, generation)
}

/// Serialize the last gate with physical birth. `f` must be synchronous and must
/// not call registry lookup, journal operations, hooks or an async executor.
/// The approval remains pending until [`complete`] receives proof of acceptance.
pub fn with_birth<T>(id: &str, generation: u64, f: impl FnOnce() -> Result<T>) -> Result<T> {
    with_birth_data(id, generation, |_| f())
}

/// Capture the exact approval at the original gated birth, without recursively
/// opening the journal. `f` has the same restrictions as [`with_birth`].
pub fn with_birth_capture<T>(
    id: &str,
    generation: u64,
    f: impl FnOnce(ExactApproval) -> Result<T>,
) -> Result<T> {
    with_birth_data(id, generation, |data| {
        f(ExactApproval {
            id: id.to_owned(),
            expected: data.admissions.get(id).cloned(),
        })
    })
}

fn with_birth_data<T>(
    id: &str,
    generation: u64,
    f: impl FnOnce(&JournalData) -> Result<T>,
) -> Result<T> {
    _ = crate::plugin::registry_identity();
    let journal = Journal::lock(&super::get_app_dir().map_err(unreadable)?).map_err(unreadable)?;
    let data = journal.read().map_err(unreadable)?;
    let registry = crate::plugin::hold_registry();
    validate(
        &data,
        id,
        generation,
        None,
        &crate::plugin::registry_identity_held(&registry),
    )?;
    f(&data)
}

fn gate_result<T>(result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if error.downcast_ref::<Refused>().is_some()
            || error.downcast_ref::<CleanupUnconfirmed>().is_some()
        {
            error
        } else {
            unreadable(error)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn journal_path() -> std::path::PathBuf {
        super::super::get_app_dir().unwrap().join(FILE)
    }

    fn acceptance() -> Acceptance {
        Acceptance::capture("accepting-daemon")
    }

    fn assert_refused(error: anyhow::Error) {
        assert!(error.downcast_ref::<Refused>().is_some(), "{error:#}");
    }

    #[test]
    fn record_failure_leaves_no_publishable_admission() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let acceptance = acceptance();
        let path = journal_path();
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_refused(record("new-session", 7, &acceptance).unwrap_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(pending("new-session").unwrap(), None);
    }

    #[test]
    fn unreadable_or_missing_journal_blocks_even_unbound_birth() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let path = journal_path();
        for malformed in [b"".as_slice(), b"{}", b"{\"version\":2,\"admissions\":{}}"] {
            std::fs::write(&path, malformed).unwrap();
            assert_refused(check("unbound", 1, None).unwrap_err());
            assert_refused(
                with_birth::<()>("unbound", 1, || panic!("must not launch")).unwrap_err(),
            );
        }
        std::fs::remove_file(path).unwrap();
        assert_refused(check("unbound", 1, None).unwrap_err());
        assert_refused(with_birth::<()>("unbound", 1, || panic!("must not launch")).unwrap_err());
    }

    #[test]
    fn remove_and_explicit_clear_failure_preserve_bytes_and_cannot_authorize_launch() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let mut stale = acceptance();
        stale.registry.incarnation = uuid::Uuid::new_v4();
        record("session", 7, &stale).unwrap();
        let path = journal_path();
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        for result in [
            complete("session", 7),
            ExactApproval::capture("session")
                .unwrap()
                .consume("session"),
            forget("session", 7),
        ] {
            assert_refused(result.unwrap_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_refused(
                with_birth::<()>("session", 7, || panic!("must not launch")).unwrap_err(),
            );
        }
    }

    #[test]
    fn epoch_mismatch_with_colliding_numeric_registry_revision() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let accepted = acceptance();
        record("session", 7, &accepted).unwrap();
        check("session", 7, Some("accepting-daemon")).unwrap();
        assert_refused(check("session", 7, Some("replacement-daemon")).unwrap_err());
        let mut restarted = accepted;
        restarted.registry.incarnation = uuid::Uuid::new_v4();
        assert_eq!(
            restarted.registry.revision,
            crate::plugin::registry_identity().revision
        );
        ExactApproval::capture("session")
            .unwrap()
            .consume("session")
            .unwrap();
        record("session", 7, &restarted).unwrap();
        assert_refused(check("session", 7, None).unwrap_err());
    }

    #[test]
    fn unrelated_lifecycle_generation_does_not_clear_gate() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let accepted = acceptance();
        record("session", 7, &accepted).unwrap();
        let expected = pending("session").unwrap();
        complete("session", 8).unwrap();
        forget("session", 8).unwrap();
        assert_eq!(pending("session").unwrap(), expected);
        assert_refused(check("session", 8, None).unwrap_err());
        with_birth("session", 7, || Ok(())).unwrap();
        assert_eq!(pending("session").unwrap(), expected);
        complete("session", 7).unwrap();
        assert_eq!(pending("session").unwrap(), None);
    }

    #[test]
    fn resume_carries_only_the_same_approval_and_completes_at_the_admitted_generation() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let accepted = acceptance();
        record("session", 7, &accepted).unwrap();
        let before = std::fs::read(journal_path()).unwrap();
        assert_refused(
            with_resume::<()>("session", 8, || panic!("stale native resume")).unwrap_err(),
        );
        assert!(
            with_resume::<()>("session", 7, || anyhow::bail!("native resume refused")).is_err()
        );
        assert_eq!(std::fs::read(journal_path()).unwrap(), before);
        with_resume("session", 7, || Ok(((), 8))).unwrap();
        let pending = pending("session").unwrap().unwrap();
        assert_eq!(pending.acceptance, accepted);
        assert_eq!(pending.generation, 8);
        check("session", 8, None).unwrap();
        complete("session", 7).unwrap();
        assert!(super::pending("session").unwrap().is_some());
        complete("session", 8).unwrap();
        assert!(super::pending("session").unwrap().is_none());
        let mut changed = accepted;
        changed.registry.incarnation = uuid::Uuid::new_v4();
        record("changed", 9, &changed).unwrap();
        assert_refused(
            with_resume::<()>("changed", 9, || panic!("changed setup resume")).unwrap_err(),
        );
        assert_eq!(
            super::pending("changed").unwrap().unwrap().acceptance,
            changed
        );
    }

    #[test]
    fn record_never_replaces_a_different_acceptance_or_generation() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let accepted = acceptance();
        record("session", 7, &accepted).unwrap();
        record("session", 7, &accepted).unwrap();
        let before = std::fs::read(journal_path()).unwrap();
        let mut different = accepted.clone();
        different.daemon_epoch = "other-daemon".to_owned();
        assert_refused(record("session", 7, &different).unwrap_err());
        assert_refused(record("session", 8, &accepted).unwrap_err());
        assert_eq!(std::fs::read(journal_path()).unwrap(), before);
    }

    #[test]
    fn duplicate_saved_approvals_are_unreadable_not_last_writer_wins() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let admission = serde_json::to_string(&Admission {
            generation: 7,
            acceptance: acceptance(),
        })
        .unwrap();
        let bytes = format!(
            "{{\"version\":1,\"admissions\":{{\"session\":{admission},\"session\":{admission}}}}}"
        );
        std::fs::write(journal_path(), bytes).unwrap();
        assert_refused(check("unbound", 1, None).unwrap_err());
        assert_refused(ExactApproval::capture("session").unwrap_err());
    }

    struct FaultReset;

    impl Drop for FaultReset {
        fn drop(&mut self) {
            WRITE_FAULT.with(|fault| fault.set(None));
        }
    }

    fn fail_at(boundary: WriteBoundary) -> FaultReset {
        WRITE_FAULT.with(|fault| fault.set(Some(boundary)));
        FaultReset
    }

    #[test]
    fn interrupted_initial_publication_leaves_a_single_link_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(FILE);
        let fault = fail_at(WriteBoundary::InitialPublished);
        assert_refused(initialize(root.path()).unwrap_err());
        drop(fault);

        let mut entries = std::fs::read_dir(root.path()).unwrap();
        assert_eq!(entries.next().unwrap().unwrap().file_name(), FILE);
        assert!(entries.next().is_none());
        let before = std::fs::metadata(&path).unwrap();
        assert_eq!(before.nlink(), 1);
        initialize(root.path()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), before.ino());
        assert!(!root.path().join(LOCK).exists());
    }

    #[test]
    fn bootstrap_and_runtime_refuse_a_foreign_hard_link_without_repairing_it() {
        let _home = super::super::test_support::isolate_app_dir();
        let root = super::super::get_app_dir().unwrap();
        let canonical = root.join(FILE);
        let alias =
            root.join(".initial-launch-admissions.00000000-0000-0000-0000-000000000001.tmp");
        let bytes = std::fs::read(&canonical).unwrap();
        std::fs::hard_link(&canonical, &alias).unwrap();
        assert_refused(initialize(&root).unwrap_err());
        assert_refused(pending("unbound").unwrap_err());
        assert_eq!(std::fs::read(&canonical).unwrap(), bytes);
        assert_eq!(std::fs::read(&alias).unwrap(), bytes);
        assert_eq!(std::fs::metadata(&canonical).unwrap().nlink(), 2);
    }

    #[test]
    fn bootstrap_preserves_preview_and_rollback_evidence() {
        for marker in [LOCK, ROLLBACK] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join(FILE);
            initialize(root.path()).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let marker = root.path().join(marker);
            std::fs::write(&marker, b"prior evidence").unwrap();
            assert_refused(initialize(root.path()).unwrap_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            std::fs::remove_file(&path).unwrap();
            assert_refused(initialize(root.path()).unwrap_err());
            assert!(!path.exists());
            assert_eq!(std::fs::read(&marker).unwrap(), b"prior evidence");
        }
    }

    #[test]
    fn bootstrap_refuses_a_nonempty_journal_without_overwriting_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(FILE);
        initialize(root.path()).unwrap();
        let bytes = serde_json::to_vec(&JournalData {
            version: VERSION,
            admissions: BTreeMap::from([(
                "session".to_owned(),
                Admission {
                    generation: 1,
                    acceptance: Acceptance {
                        daemon_epoch: "preview".to_owned(),
                        registry: RegistryIdentity {
                            incarnation: uuid::Uuid::nil(),
                            revision: 1,
                        },
                    },
                },
            )]),
        })
        .unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert_refused(initialize(root.path()).unwrap_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!root.path().join(LOCK).exists());
    }

    #[test]
    fn returned_prepare_error_leaves_canonical_usable() {
        for boundary in [
            WriteBoundary::BeforePrepareWrite,
            WriteBoundary::BeforePrepareFileSync,
        ] {
            let _home = super::super::test_support::isolate_app_dir();
            let _registry = crate::plugin::install_test_registry(Vec::new());
            record("session", 7, &acceptance()).unwrap();
            let approval = ExactApproval::capture("session").unwrap();
            let before = std::fs::read(journal_path()).unwrap();
            let fault = fail_at(boundary);
            let error = approval
                .clone()
                .with_birth::<()>("session", |commit| {
                    commit()?;
                    panic!("a failed prepare cannot dispatch")
                })
                .unwrap_err();
            drop(fault);
            assert_refused(error);
            let root = super::super::get_app_dir().unwrap();
            assert_eq!(std::fs::read(journal_path()).unwrap(), before);
            assert!(!root.join(ROLLBACK).exists());
            assert!(!std::fs::read_dir(&root).unwrap().any(|entry| {
                let name = entry.unwrap().file_name();
                let name = name.to_string_lossy();
                name.starts_with(".initial-launch-admissions.") && name.ends_with(".tmp")
            }));
            check("unbound", 1, None).unwrap();
            check("session", 7, None).unwrap();
            approval.consume("session").unwrap();
            assert!(pending("session").unwrap().is_none());
        }
    }

    #[test]
    fn journal_crash_cuts_retain_fence_and_do_not_restore_older_authority() {
        for boundary in [
            WriteBoundary::BeforePrepareDirSync,
            WriteBoundary::Prepared,
            WriteBoundary::Replaced,
            WriteBoundary::CanonicalSynced,
        ] {
            let _home = super::super::test_support::isolate_app_dir();
            let _registry = crate::plugin::install_test_registry(Vec::new());
            record("session", 7, &acceptance()).unwrap();
            let path = journal_path();
            let before = std::fs::read(&path).unwrap();
            let approval = ExactApproval::capture("session").unwrap();
            let fault = fail_at(boundary);
            let dispatched = std::cell::Cell::new(false);
            let error = approval
                .with_birth("session", |commit| {
                    commit()?;
                    dispatched.set(true);
                    Ok(())
                })
                .unwrap_err();
            drop(fault);
            assert!(!dispatched.get());
            assert_eq!(
                error.downcast_ref::<CleanupUnconfirmed>().is_some(),
                boundary == WriteBoundary::CanonicalSynced
            );
            let canonical = std::fs::read(&path).unwrap();
            if matches!(
                boundary,
                WriteBoundary::BeforePrepareDirSync | WriteBoundary::Prepared
            ) {
                assert_eq!(canonical, before);
            } else {
                // Visible post-rename bytes are not a claim of crash durability.
                assert!(JournalData::parse(&canonical)
                    .unwrap()
                    .admissions
                    .is_empty());
            }
            let root = super::super::get_app_dir().unwrap();
            assert_eq!(std::fs::read(root.join(ROLLBACK)).unwrap(), before);
            assert_refused(initialize(&root).unwrap_err());
            for id in ["session", "unbound"] {
                assert_refused(check(id, 7, None).unwrap_err());
                assert_refused(with_birth::<()>(id, 7, || panic!("fenced birth")).unwrap_err());
            }
            assert_eq!(std::fs::read(&path).unwrap(), canonical);
            assert_eq!(std::fs::read(root.join(ROLLBACK)).unwrap(), before);
        }
    }

    #[test]
    fn unsynced_unlink_models_both_recovered_directory_images() {
        for resurrected in [false, true] {
            let _home = super::super::test_support::isolate_app_dir();
            let _registry = crate::plugin::install_test_registry(Vec::new());
            let accepted = acceptance();
            record("session", 7, &accepted).unwrap();
            let path = journal_path();
            let previous = std::fs::read(&path).unwrap();
            let approval = ExactApproval::capture("session").unwrap();
            let fault = fail_at(WriteBoundary::Unlinked);
            let error = approval.consume("session").unwrap_err();
            drop(fault);
            assert!(error.downcast_ref::<CleanupUnconfirmed>().is_some());
            let durable = std::fs::read(&path).unwrap();
            assert!(JournalData::parse(&durable).unwrap().admissions.is_empty());
            let root = super::super::get_app_dir().unwrap();
            // Process exit does not model power loss. Explicitly construct both
            // allowed directory images after unlink but before its sync.
            if resurrected {
                let mut marker = Journal::lock(&root)
                    .unwrap()
                    .dir
                    .create_new_regular(Path::new(ROLLBACK))
                    .unwrap()
                    .unwrap();
                marker.write_all(&previous).unwrap();
                marker.sync_all().unwrap();
                assert_refused(initialize(&root).unwrap_err());
                assert_refused(check("session", 7, None).unwrap_err());
                assert_refused(check("unbound", 7, None).unwrap_err());
                assert_eq!(std::fs::read(root.join(ROLLBACK)).unwrap(), previous);
            } else {
                // No resurrection: only the already durable canonical snapshot
                // can authorize later decisions, never the older preimage.
                assert!(pending("session").unwrap().is_none());
                check("unbound", 7, None).unwrap();
            }
            assert_eq!(std::fs::read(path).unwrap(), durable);
        }
    }

    #[test]
    fn identical_record_retry_requires_a_new_directory_barrier() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let accepted = acceptance();
        let fault = fail_at(WriteBoundary::Unlinked);
        let error = record("session", 7, &accepted).unwrap_err();
        drop(fault);
        assert!(error.downcast_ref::<CleanupUnconfirmed>().is_some());
        let canonical = std::fs::read(journal_path()).unwrap();
        let fault = fail_at(WriteBoundary::RecordBarrier);
        assert_refused(record("session", 7, &accepted).unwrap_err());
        drop(fault);
        assert_eq!(std::fs::read(journal_path()).unwrap(), canonical);
        record("session", 7, &accepted).unwrap();
        assert_eq!(pending("session").unwrap().unwrap().acceptance, accepted);
    }

    #[test]
    fn fully_synced_clear_remains_applied_after_reopen() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        record("session", 7, &acceptance()).unwrap();
        ExactApproval::capture("session")
            .unwrap()
            .consume("session")
            .unwrap();
        let root = super::super::get_app_dir().unwrap();
        assert!(pending("session").unwrap().is_none());
        assert!(!root.join(ROLLBACK).exists());
        with_birth("session", 8, || Ok(())).unwrap();
    }

    #[test]
    fn complete_older_rollback_never_removes_a_published_binding_on_reopen() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let older = std::fs::read(journal_path()).unwrap();
        record("session", 7, &acceptance()).unwrap();
        let canonical = std::fs::read(journal_path()).unwrap();
        let root = super::super::get_app_dir().unwrap();
        let journal = Journal::lock(&root).unwrap();
        let mut marker = journal
            .dir
            .create_new_regular(Path::new(ROLLBACK))
            .unwrap()
            .unwrap();
        marker.write_all(&older).unwrap();
        marker.sync_all().unwrap();
        journal.dir.sync().unwrap();
        drop(marker);
        drop(journal);
        assert_refused(initialize(&root).unwrap_err());
        for id in ["session", "unbound"] {
            assert_refused(check(id, 7, None).unwrap_err());
            assert_refused(with_birth::<()>(id, 7, || panic!("stale rollback birth")).unwrap_err());
            assert_refused(ExactApproval::capture(id).unwrap_err());
        }
        assert_eq!(std::fs::read(journal_path()).unwrap(), canonical);
        assert_eq!(std::fs::read(root.join(ROLLBACK)).unwrap(), older);
    }

    #[test]
    fn every_mutation_preserves_applied_cleanup_uncertainty_without_undo() {
        for operation in ["complete", "forget", "resume"] {
            let _home = super::super::test_support::isolate_app_dir();
            let _registry = crate::plugin::install_test_registry(Vec::new());
            let accepted = acceptance();
            record("session", 7, &accepted).unwrap();
            let fault = fail_at(WriteBoundary::Unlinked);
            let result = match operation {
                "complete" => complete("session", 7),
                "forget" => forget("session", 7),
                "resume" => with_resume("session", 7, || Ok(((), 8))),
                _ => unreachable!(),
            };
            let error = result.unwrap_err();
            drop(fault);
            assert!(error.downcast_ref::<CleanupUnconfirmed>().is_some());
            assert!(error.downcast_ref::<Refused>().is_none());
            let canonical = std::fs::read(journal_path()).unwrap();
            let root = super::super::get_app_dir().unwrap();
            if operation == "resume" {
                assert_eq!(
                    pending("session").unwrap(),
                    Some(Admission {
                        generation: 8,
                        acceptance: accepted,
                    })
                );
                assert_refused(check("session", 7, None).unwrap_err());
            } else {
                assert!(pending("session").unwrap().is_none());
            }
            assert_eq!(std::fs::read(journal_path()).unwrap(), canonical);
            assert!(!root.join(ROLLBACK).exists());
        }
    }

    #[test]
    fn predispatch_contention_keeps_its_type_and_the_exact_approval() {
        #[derive(Debug, thiserror::Error)]
        #[error("predispatch registry contention")]
        struct Busy;

        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        record("session", 7, &acceptance()).unwrap();
        let before = std::fs::read(journal_path()).unwrap();
        let error = ExactApproval::capture("session")
            .unwrap()
            .with_birth::<()>("session", |_| Err(Busy.into()))
            .unwrap_err();
        assert!(error.downcast_ref::<Busy>().is_some());
        assert!(error.downcast_ref::<Refused>().is_none());
        assert_eq!(std::fs::read(journal_path()).unwrap(), before);
    }

    #[test]
    fn future_approval_cannot_match_an_approving_transition_postimage() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        record("session", 8, &acceptance()).unwrap();
        let before = std::fs::read(journal_path()).unwrap();
        assert_refused(ExactApproval::capture_for("session", 7).unwrap_err());
        assert_eq!(std::fs::read(journal_path()).unwrap(), before);
        assert_eq!(
            ExactApproval::capture_for("session", 8)
                .unwrap()
                .generation(),
            Some(8)
        );
        assert_eq!(
            ExactApproval::capture_for("session", 9)
                .unwrap()
                .generation(),
            Some(8)
        );
        assert!(!ExactApproval::capture_for("unbound", 7).unwrap().is_bound());
    }

    #[test]
    fn exact_approval_compares_full_entry_and_absence_before_dispatch() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let accepted = acceptance();
        let absent = ExactApproval::capture("session").unwrap();
        record("session", 7, &accepted).unwrap();
        assert_refused(
            absent
                .with_birth::<()>("session", |_| panic!("changed absence"))
                .unwrap_err(),
        );
        let deferred = ExactApproval::capture("session").unwrap();
        assert!(deferred.is_bound());
        deferred.with_birth("session", |_| Ok(())).unwrap();
        assert_eq!(pending("session").unwrap().unwrap().acceptance, accepted);
        let wrong_id = ExactApproval::capture("session").unwrap();
        assert_refused(
            wrong_id
                .with_birth::<()>("another", |_| panic!("wrong id"))
                .unwrap_err(),
        );
        let captured = with_birth_capture("session", 7, Ok).unwrap();
        complete("session", 7).unwrap();
        let mut changed = accepted;
        changed.daemon_epoch = "successor".to_owned();
        record("session", 7, &changed).unwrap();
        assert_refused(captured.consume("session").unwrap_err());
        assert_eq!(pending("session").unwrap().unwrap().acceptance, changed);
        ExactApproval::capture("session")
            .unwrap()
            .with_birth("session", |commit| {
                commit()?;
                assert!(commit().is_err());
                Ok(())
            })
            .unwrap();
        assert!(pending("session").unwrap().is_none());
    }

    #[test]
    fn contended_try_approval_rechecks_full_authority_before_commit() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let root = super::super::get_app_dir().unwrap();
        for bound in [false, true] {
            let id = if bound { "bound" } else { "unbound" };
            if bound {
                record(id, 7, &acceptance()).unwrap();
            }
            let approval = ExactApproval::capture(id).unwrap();
            let journal = Journal::lock(&root).unwrap();
            assert!(approval
                .try_with_birth::<()>(id, |_| panic!("contended journal was entered"))
                .unwrap()
                .is_none());
            let (mut data, previous) = journal.read_for_update().unwrap();
            let mut changed = acceptance();
            changed.daemon_epoch = "replacement".to_owned();
            data.admissions.insert(
                id.to_owned(),
                Admission {
                    generation: 7,
                    acceptance: changed.clone(),
                },
            );
            journal.write(&data, &previous).unwrap();
            drop(journal);
            assert_refused(
                approval
                    .try_with_birth::<()>(id, |_| panic!("stale authority was consumed"))
                    .unwrap_err(),
            );
            assert_eq!(pending(id).unwrap().unwrap().acceptance, changed);
        }
    }

    #[test]
    fn try_approval_never_reclassifies_callback_errors_as_contention() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        record("session", 7, &acceptance()).unwrap();
        for commit_first in [false, true] {
            let approval = ExactApproval::capture("session").unwrap();
            let error = approval
                .try_with_birth::<()>("session", |commit| {
                    if commit_first {
                        commit()?;
                    }
                    Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into())
                })
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert_eq!(pending("session").unwrap().is_none(), commit_first);
        }
    }

    #[test]
    fn interrupted_mutation_cannot_authorize_even_an_unbound_launch() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let root = super::super::get_app_dir().unwrap();
        std::fs::write(root.join(ROLLBACK), b"previous approval bytes").unwrap();
        assert_refused(check("unbound", 1, None).unwrap_err());
        assert_refused(ExactApproval::capture("unbound").unwrap_err());
        assert_refused(initialize(&root).unwrap_err());
    }
}
