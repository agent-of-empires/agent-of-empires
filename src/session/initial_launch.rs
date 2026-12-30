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
use super::storage::{acquire_open_storage_flock, replace_anchored_file, StorageFlock};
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
    #[error("The saved first-start approval is unreadable. No agent was started; restore the saved approval before trying again.")]
    Unreadable {
        #[source]
        source: anyhow::Error,
    },
}

fn unreadable(error: anyhow::Error) -> anyhow::Error {
    Refused::Unreadable { source: error }.into()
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
    fn lock(root: &Path) -> Result<Self> {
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
        let flock = acquire_open_storage_flock(file, &root.join(LOCK))?;
        let journal = Self { dir, _flock: flock };
        ensure!(
            journal.dir.entry_stat(Path::new(ROLLBACK))?.is_none(),
            "an interrupted first-start approval write retained its previous bytes in {ROLLBACK}"
        );
        Ok(journal)
    }

    fn read_file(&self) -> Result<File> {
        let file = self
            .dir
            .open_regular(Path::new(FILE), usize::MAX)?
            .context("first-start approval journal is missing or is not a regular file")?;
        require_private(&file)?;
        Ok(file)
    }

    fn read(&self) -> Result<JournalData> {
        let data: JournalData = serde_json::from_reader(std::io::BufReader::new(self.read_file()?))
            .context("reading first-start approvals")?;
        data.validate()
    }

    fn read_for_update(&self) -> Result<(JournalData, Vec<u8>)> {
        let mut file = self.read_file()?;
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
        let mut rollback = self
            .dir
            .create_new_regular(Path::new(ROLLBACK))?
            .context("a first-start approval recovery copy already exists")?;
        let prepare = (|| -> Result<()> {
            rollback.write_all(previous)?;
            rollback.sync_all()?;
            self.dir.sync()
        })();
        if let Err(error) = prepare {
            // No canonical bytes changed. A failed cleanup deliberately blocks reads.
            let _ = self.dir.remove_file(Path::new(ROLLBACK));
            return Err(error);
        }
        drop(rollback);
        let commit = self
            .replace(&bytes)
            .and_then(|()| self.dir.remove_file(Path::new(ROLLBACK)));
        if let Err(error) = commit {
            // A directory-sync error can occur after rename. Restore the old bytes
            // before returning failure. If even that fails, the retained recovery
            // copy makes every later gate fail closed, including unbound Sessions.
            if self.replace(previous).is_ok() {
                let _ = self.dir.remove_file(Path::new(ROLLBACK));
            }
            return Err(error);
        }
        // The journal itself is already synced. Do not make successful removal of
        // the recovery copy followed by a sync error look like a refused clear.
        // A crash that resurrects that name is conservative: recovery is required.
        Ok(())
    }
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

/// Migration/first-install entry point. Never repairs or overwrites existing data.
pub fn initialize(root: &Path) -> Result<()> {
    let journal = Journal::lock(root).map_err(unreadable)?;
    let result = (|| -> Result<()> {
        if journal.dir.entry_stat(Path::new(FILE))?.is_some() {
            journal.read()?;
            return journal.dir.sync();
        }
        let bytes = serde_json::to_vec(&JournalData {
            version: VERSION,
            admissions: BTreeMap::new(),
        })?;
        let staging = format!(".initial-launch-admissions.{}.tmp", uuid::Uuid::new_v4());
        let path = Path::new(&staging);
        let mut file = journal
            .dir
            .create_new_regular(path)?
            .context("first-start approval staging file already exists")?;
        let publish = (|| -> Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            ensure!(
                journal.dir.publish_staged(path, Path::new(FILE), None)?,
                "first-start approval journal appeared during initialization"
            );
            journal.dir.sync()
        })();
        let _ = journal.dir.remove_file(path);
        publish
    })();
    result.map_err(unreadable)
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
            return Ok(());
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
    let _ = crate::plugin::registry_identity();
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

fn remove(id: &str, generation: Option<u64>) -> Result<()> {
    (|| -> Result<()> {
        let journal = Journal::lock(&super::get_app_dir()?)?;
        let (mut data, previous) = journal.read_for_update()?;
        if data
            .admissions
            .get(id)
            .is_some_and(|entry| generation.is_none_or(|generation| entry.generation == generation))
        {
            data.admissions.remove(id);
            journal.write(&data, &previous)?;
        }
        Ok(())
    })()
    .map_err(unreadable)
}

/// Call only after a launch is proven accepted, not at physical process birth.
pub fn complete(id: &str, generation: u64) -> Result<()> {
    remove(id, Some(generation))
}

/// Call only after the explicit request has passed lease, capacity and stop admission.
pub fn explicit_start(id: &str) -> Result<()> {
    remove(id, None)
}

/// Compare-remove after a successful rollback of the corresponding create.
pub fn forget(id: &str, generation: u64) -> Result<()> {
    remove(id, Some(generation))
}

/// Serialize the last gate with physical birth. `f` must be synchronous and must
/// not call registry lookup, journal operations, hooks or an async executor.
/// The approval remains pending until [`complete`] receives proof of acceptance.
pub fn with_birth<T>(id: &str, generation: u64, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let _ = crate::plugin::registry_identity();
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
    f()
}

fn gate_result<T>(result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if error.downcast_ref::<Refused>().is_some() {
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
            explicit_start("session"),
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
        explicit_start("session").unwrap();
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
        assert_refused(explicit_start("session").unwrap_err());
    }

    #[test]
    fn interrupted_mutation_cannot_authorize_even_an_unbound_launch() {
        let _home = super::super::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let root = super::super::get_app_dir().unwrap();
        std::fs::write(root.join(ROLLBACK), b"previous approval bytes").unwrap();
        assert_refused(check("unbound", 1, None).unwrap_err());
        assert_refused(explicit_start("unbound").unwrap_err());
        assert_refused(initialize(&root).unwrap_err());
    }
}
