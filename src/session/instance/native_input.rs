use super::*;
use crate::session::storage::{NativeInputRevision, NativeInputStore, StorageFlock};
use crate::session::Storage;

#[derive(Debug, thiserror::Error)]
pub enum NativeInputError {
    #[error(
        "Native target ownership changed or is unavailable; input delivery stopped without retry"
    )]
    Ownership,
    #[error("Agent is not ready for programmatic input; no message was submitted")]
    AgentNotReady,
}

/// Immutable native admission scope shared by one captured physical input route.
pub struct NativeInputFence {
    store: NativeInputStore,
    instance_id: String,
    created_at: crate::time::Timestamp,
    lifecycle_generation: u64,
    agent: bool,
    cache: std::sync::Mutex<NativeInputCache>,
}

#[derive(Default)]
struct NativeInputCache {
    witness: Option<NativeInputWitness>,
    invalidated: bool,
    physical_invalidated: bool,
}

struct NativeInputWitness {
    revision: NativeInputRevision,
    row: Instance,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeFenceUse {
    Input,
    Observation,
    PaneObservation,
    OriginalHistory,
}

impl std::fmt::Debug for NativeInputFence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeInputFence")
            .field("profile", &self.store.profile())
            .field("instance_id", &self.instance_id)
            .field("created_at", &self.created_at)
            .field("lifecycle_generation", &self.lifecycle_generation)
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

impl NativeInputFence {
    pub fn capture(
        profile: &str,
        instance_id: &str,
        created_at: crate::time::Timestamp,
        lifecycle_generation: u64,
        agent: bool,
        expected_profile: Option<(u64, u64)>,
    ) -> Result<std::sync::Arc<Self>> {
        let fence = Self::capture_route(
            profile,
            instance_id,
            created_at,
            lifecycle_generation,
            agent,
            expected_profile,
        )?;
        drop(fence.lock()?);
        Ok(fence)
    }

    /// Pin the profile before enqueueing; row admission remains an effect-time check.
    pub fn capture_route(
        profile: &str,
        instance_id: &str,
        created_at: crate::time::Timestamp,
        lifecycle_generation: u64,
        agent: bool,
        expected_profile: Option<(u64, u64)>,
    ) -> Result<std::sync::Arc<Self>> {
        let storage = crate::session::storage::Storage::open_reference(profile)
            .context(NativeInputError::Ownership)?;
        if let Some(expected) = expected_profile {
            anyhow::ensure!(
                storage.bound_profile_identity()? == expected,
                NativeInputError::Ownership
            );
        }
        let store = storage
            .bind_native_input(instance_id)
            .context(NativeInputError::Ownership)?;
        Ok(std::sync::Arc::new(Self {
            store,
            instance_id: instance_id.to_owned(),
            created_at,
            lifecycle_generation,
            agent,
            cache: std::sync::Mutex::new(NativeInputCache::default()),
        }))
    }

    /// Retain the guard through the native effect acknowledgement, not user hooks or waits.
    pub fn lock(&self) -> Result<StorageFlock> {
        self.lock_scoped(NativeFenceUse::Input)
    }

    /// Runtime observations compare incarnation, not input or recovery permission.
    pub fn lock_observation(&self) -> Result<StorageFlock> {
        self.lock_scoped(NativeFenceUse::Observation)
    }

    /// Additional controller custody may only restrict an observation fence,
    /// never override its physical profile, creation or generation checks.
    pub fn lock_observation_matching(
        &self,
        matches: impl FnOnce(&Instance) -> bool,
    ) -> Result<StorageFlock> {
        self.lock_scoped_matching(NativeFenceUse::Observation, matches, false)?
            .context(NativeInputError::Ownership)
    }

    pub fn try_lock_observation_matching(
        &self,
        matches: impl FnOnce(&Instance) -> bool,
    ) -> Result<Option<StorageFlock>> {
        self.lock_scoped_matching(NativeFenceUse::Observation, matches, true)
    }

    /// Original history or an already-owned resource continuation only. This
    /// does not permit input, current-state folds, model changes, or ACKs.
    pub fn lock_original_history(&self) -> Result<StorageFlock> {
        self.lock_scoped(NativeFenceUse::OriginalHistory)
    }

    pub fn try_lock_original_history(&self) -> Result<Option<StorageFlock>> {
        self.lock_scoped_matching(NativeFenceUse::OriginalHistory, |_| true, true)
    }

    pub fn lock_original_history_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::OriginalHistory, |_| true, project, false)
    }

    /// Copy source evidence from the existing witness before any queue wait.
    /// The returned guard retains the physical lifecycle exclusion.
    pub fn try_lock_original_history_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::OriginalHistory, |_| true, project, true)
    }

    pub fn lock_observation_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
        nonblocking: bool,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::Observation, |_| true, project, nonblocking)
    }

    pub fn lock_pane_observation_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::PaneObservation, |_| true, project, true)
    }

    fn lock_scoped(&self, purpose: NativeFenceUse) -> Result<StorageFlock> {
        self.lock_scoped_matching(purpose, |_| true, false)?
            .context(NativeInputError::Ownership)
    }

    fn lock_scoped_matching(
        &self,
        purpose: NativeFenceUse,
        matches: impl FnOnce(&Instance) -> bool,
        nonblocking: bool,
    ) -> Result<Option<StorageFlock>> {
        self.lock_scoped_project(purpose, matches, |_, _| Ok(()), nonblocking)
            .map(|result| result.map(|(lock, ())| lock))
    }

    fn lock_scoped_project<T>(
        &self,
        purpose: NativeFenceUse,
        matches: impl FnOnce(&Instance) -> bool,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
        nonblocking: bool,
    ) -> Result<Option<(StorageFlock, T)>> {
        let input = purpose == NativeFenceUse::Input;
        let mut cache = if nonblocking {
            match self.cache.try_lock() {
                Ok(cache) => cache,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(NativeInputError::Ownership.into())
                }
            }
        } else {
            self.cache.lock().map_err(|_| NativeInputError::Ownership)?
        };
        anyhow::ensure!(
            !cache.physical_invalidated
                && (purpose == NativeFenceUse::OriginalHistory || !cache.invalidated),
            NativeInputError::Ownership
        );
        let result = (|| {
            let lock = if nonblocking {
                let Some(lock) = self
                    .store
                    .try_acquire_lifecycle_lock()
                    .context(NativeInputError::Ownership)?
                else {
                    return Ok(None);
                };
                lock
            } else {
                self.store
                    .acquire_lifecycle_lock()
                    .context(NativeInputError::Ownership)?
            };
            let revision = self.store.revision().context(NativeInputError::Ownership)?;
            if cache
                .witness
                .as_ref()
                .is_none_or(|witness| witness.revision != revision)
            {
                let (revision, rows) = if nonblocking {
                    let Some(snapshot) = self
                        .store
                        .try_load_complete()
                        .context(NativeInputError::Ownership)?
                    else {
                        return Ok(None);
                    };
                    snapshot
                } else {
                    self.store
                        .load_complete()
                        .context(NativeInputError::Ownership)?
                };
                let mut matching = rows.into_iter().filter(|row| row.id == self.instance_id);
                let Some(row) = matching.next() else {
                    cache.physical_invalidated = true;
                    return Err(NativeInputError::Ownership.into());
                };
                anyhow::ensure!(matching.next().is_none(), NativeInputError::Ownership);
                cache.witness = Some(NativeInputWitness { revision, row });
            }
            let row = &cache
                .witness
                .as_ref()
                .ok_or(NativeInputError::Ownership)?
                .row;
            if row.created_at != self.created_at || row.source_profile != self.store.profile() {
                cache.physical_invalidated = true;
                cache.invalidated = true;
                return Err(LifecycleReservationError::Superseded.into());
            }
            if purpose != NativeFenceUse::OriginalHistory
                && row.lifecycle_generation != self.lifecycle_generation
            {
                cache.invalidated = true;
                return Err(LifecycleReservationError::Superseded.into());
            }
            anyhow::ensure!(matches(row), LifecycleReservationError::Superseded);
            if purpose == NativeFenceUse::Observation {
                anyhow::ensure!(row.is_structured(), LifecycleReservationError::Superseded);
            } else if purpose == NativeFenceUse::PaneObservation {
                anyhow::ensure!(
                    !row.is_structured()
                        && !matches!(row.status, Status::Creating | Status::Deleting),
                    LifecycleReservationError::Superseded
                );
            } else if input {
                anyhow::ensure!(
                    !row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()),
                    LifecycleReservationError::Superseded
                );
            }
            if input && self.agent {
                row.ensure_startable()?;
                anyhow::ensure!(
                    row.unproven_native_birth_generation.is_none(),
                    LaunchIndeterminateCause::OwnershipUnproven
                );
                anyhow::ensure!(!row.is_structured(), NativeInputError::AgentNotReady);
            }
            let value = project(row, self.store.storage())?;
            Ok(Some((lock, value)))
        })();
        if result.as_ref().err().is_some_and(|error| {
            error.is::<crate::session::storage::NativeInputBindingChanged>()
                || error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        }) {
            cache.physical_invalidated = true;
        }
        if input && result.is_err() {
            cache.invalidated = true;
        }
        result
    }
}

impl Instance {
    /// Capture authority once for a physical input route; never retarget it after invalidation.
    pub fn native_input_fence(&self, agent: bool) -> Result<std::sync::Arc<NativeInputFence>> {
        NativeInputFence::capture(
            &self.effective_profile(),
            &self.id,
            self.created_at,
            self.lifecycle_generation,
            agent,
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_fixture(profile: &str) -> Result<(crate::session::storage::Storage, Instance)> {
        let storage = crate::session::storage::Storage::new_unwatched(profile)?;
        let mut row = Instance::new("input witness", "/tmp/input-witness");
        row.source_profile = profile.into();
        row.lifecycle_generation = 7;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        Ok((storage, row))
    }

    #[test]
    #[serial_test::serial]
    fn native_input_witness_requires_complete_rows_without_recovery() -> Result<()> {
        let _app = crate::session::test_support::isolate_app_dir();
        for refresh in [false, true] {
            let profile = if refresh {
                "input-refresh"
            } else {
                "input-capture"
            };
            let (storage, row) = input_fixture(profile)?;
            let original = std::fs::read(storage.sessions_path())?;
            let fence = refresh.then(|| row.native_input_fence(false)).transpose()?;
            let corrupt = serde_json::to_vec(&serde_json::json!([
                row,
                {"id": "undecodable-peer", "created_at": 17}
            ]))?;
            let quarantine = storage
                .sessions_path()
                .with_file_name("sessions.corrupt.jsonl");
            std::fs::write(&quarantine, b"prior evidence\n")?;
            crate::session::storage::atomic_write(storage.sessions_path(), &corrupt)?;
            let error = match &fence {
                Some(fence) => fence
                    .lock()
                    .err()
                    .expect("refresh must reject incomplete rows"),
                None => row.native_input_fence(false).unwrap_err(),
            };
            assert!(error.downcast_ref::<NativeInputError>().is_some());
            assert_eq!(std::fs::read(storage.sessions_path())?, corrupt);
            assert_eq!(std::fs::read(&quarantine)?, b"prior evidence\n");
            crate::session::storage::atomic_write(storage.sessions_path(), &original)?;
            if let Some(fence) = fence {
                assert!(fence.lock().is_err(), "invalidated scope must not rearm");
            }
            drop(row.native_input_fence(false)?.lock()?);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn native_input_witness_checks_atomic_replacement_not_retained_fd_or_mtime() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let _app = crate::session::test_support::isolate_app_dir();
        let (storage, row) = input_fixture("input-atomic-replacement")?;
        let fence = row.native_input_fence(false)?;
        let old_file = std::fs::File::open(storage.sessions_path())?;
        let old_metadata = old_file.metadata()?;
        let mut replacement = row.clone();
        replacement.lifecycle_generation += 1;
        let replacement = serde_json::to_vec_pretty(&vec![replacement])?;
        crate::session::storage::atomic_write(storage.sessions_path(), &replacement)?;
        let current = std::fs::File::options()
            .write(true)
            .open(storage.sessions_path())?;
        current.set_times(std::fs::FileTimes::new().set_modified(old_metadata.modified()?))?;
        assert_ne!(old_metadata.ino(), current.metadata()?.ino());
        assert_eq!(old_metadata.ino(), old_file.metadata()?.ino());
        assert_eq!(old_metadata.modified()?, current.metadata()?.modified()?);
        let error = fence
            .lock()
            .err()
            .expect("new anchored inode must refresh authority");
        assert_eq!(
            error.downcast_ref::<LifecycleReservationError>(),
            Some(&LifecycleReservationError::Superseded)
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, replacement);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn pane_observation_reads_error_without_input_and_revokes_changed_incarnation() -> Result<()> {
        let _app = crate::session::test_support::isolate_app_dir();
        let (storage, row) = input_fixture("pane-observation")?;
        storage.update(|rows, _| {
            rows[0].status = Status::Error;
            rows[0].archived_at = Some(crate::time::Timestamp::now());
            Ok(())
        })?;
        let fence = NativeInputFence::capture_route(
            &row.source_profile,
            &row.id,
            row.created_at,
            row.lifecycle_generation,
            true,
            None,
        )?;
        assert!(fence.lock().is_err(), "observation does not grant input");
        let observer = NativeInputFence::capture_route(
            &row.source_profile,
            &row.id,
            row.created_at,
            row.lifecycle_generation,
            true,
            None,
        )?;
        assert!(
            observer.lock_observation().is_err(),
            "ACP observation stays structured-only"
        );
        let exclusion = observer.store.acquire_lifecycle_lock()?;
        assert!(
            observer
                .lock_pane_observation_project::<()>(|_, _| {
                    anyhow::bail!("contended observation must not sample the pane")
                })?
                .is_none(),
            "passive observation must not wait for lifecycle exclusion"
        );
        drop(exclusion);
        drop(
            observer
                .lock_pane_observation_project(|row, _| Ok(row.status))?
                .expect("terminal Error remains readable"),
        );
        storage.update(|rows, _| {
            rows[0].lifecycle_generation += 1;
            Ok(())
        })?;
        assert!(observer
            .lock_pane_observation_project(|_, _| Ok(()))
            .is_err());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn native_input_generation_change_rejects_stale_scope_but_allows_fresh_capture() -> Result<()> {
        let root = tempfile::tempdir()?;
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let storage = crate::session::storage::Storage::new_unwatched("input-generation")?;
        let mut row = super::super::test_helpers::reserved_claude_instance(
            root.path(),
            "11111111-2222-4333-8444-555555555555",
        );
        row.source_profile = storage.profile().into();
        row.lifecycle_generation = 7;
        row.status = Status::Error;
        row.capture_started_at = Some(std::time::SystemTime::now());
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        let stale = row.native_input_fence(true)?;
        let execution = row.active_execution.clone();
        let sid = row.agent_session_id.clone();
        let capture_started_at = row.capture_started_at;
        row.acquire_lifecycle_reservation(
            &storage,
            crate::session::LifecycleOperation::Stop,
            None,
        )?;
        row.release_lifecycle_reservation(&storage, crate::session::LifecycleOperation::Stop)?;
        assert_eq!(row.active_execution, execution);
        assert_eq!(row.agent_session_id, sid);
        assert_eq!(row.capture_started_at, capture_started_at);
        let error = stale
            .lock()
            .err()
            .expect("same execution cannot revive stale generation");
        assert_eq!(
            error.downcast_ref::<LifecycleReservationError>(),
            Some(&LifecycleReservationError::Superseded)
        );
        assert!(stale.lock_observation().is_err());
        drop(stale.lock_original_history()?);
        drop(
            stale
                .try_lock_original_history()?
                .expect("same physical row remains available for original history"),
        );
        assert!(stale.lock().is_err(), "history cannot rearm input");
        drop(row.native_input_fence(true)?.lock()?);
        assert_eq!(storage.load_instances_complete()?[0].status, Status::Error);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn native_input_same_generation_rename_and_peer_write_allow_raw_inactive_agent() -> Result<()> {
        let _app = crate::session::test_support::isolate_app_dir();
        let (storage, mut row) = input_fixture("input-display-refresh")?;
        row.runtime = View::Structured;
        row.status = Status::Stopped;
        row.archived_at = Some(crate::time::Timestamp::now());
        row.terminal_info = Some(TerminalInfo { created: true });
        storage.update(|rows, _| {
            rows[0] = row.clone();
            Ok(())
        })?;
        let fence = row.native_input_fence(false)?;
        assert_eq!(
            row.native_input_fence(true)
                .unwrap_err()
                .downcast_ref::<StartBlocked>(),
            Some(&StartBlocked::Archived)
        );
        storage.update(|rows, _| {
            rows[0].title = "display rename".into();
            rows.push(Instance::new("unrelated peer", "/tmp/unrelated-peer"));
            Ok(())
        })?;
        drop(fence.lock()?);
        drop(fence.lock()?);
        assert_eq!(
            fence
                .cache
                .lock()
                .unwrap()
                .witness
                .as_ref()
                .unwrap()
                .row
                .title,
            "display rename"
        );
        storage.update(|rows, _| {
            rows[0].archived_at = None;
            Ok(())
        })?;
        assert!(matches!(
            row.native_input_fence(true)
                .unwrap_err()
                .downcast_ref::<NativeInputError>(),
            Some(NativeInputError::AgentNotReady)
        ));
        drop(fence.lock()?);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn native_input_reservation_or_creation_change_permanently_invalidates_scope() -> Result<()> {
        let _app = crate::session::test_support::isolate_app_dir();
        for reservation in [false, true] {
            let profile = if reservation {
                "input-reservation"
            } else {
                "input-creation"
            };
            let (storage, row) = input_fixture(profile)?;
            let fence = row.native_input_fence(false)?;
            storage.update(|rows, _| {
                if reservation {
                    rows[0].lifecycle_reservation = Some(LifecycleReservation {
                        op: LifecycleOperation::Capture,
                        generation: row.lifecycle_generation,
                        at: crate::time::Timestamp::now(),
                        owner: None,
                    });
                } else {
                    rows[0].created_at += crate::time::Duration::seconds(1);
                }
                Ok(())
            })?;
            let error = fence
                .lock()
                .err()
                .expect("changed authority must reject input");
            assert_eq!(
                error.downcast_ref::<LifecycleReservationError>(),
                Some(&LifecycleReservationError::Superseded)
            );
            if reservation {
                drop(fence.lock_original_history()?);
            } else {
                assert!(fence.lock_original_history().is_err());
            }
            storage.update(|rows, _| {
                rows[0] = row.clone();
                Ok(())
            })?;
            assert!(
                fence.lock().is_err(),
                "restored data must not rearm old scope"
            );
            if reservation {
                drop(fence.lock_original_history()?);
            } else {
                assert!(
                    fence.lock_original_history().is_err(),
                    "restoring a replaced row cannot rearm original history"
                );
            }
            drop(row.native_input_fence(false)?.lock()?);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn original_history_refuses_removed_rows_and_replaced_physical_profiles() -> Result<()> {
        let _app = crate::session::test_support::isolate_app_dir();
        for replace_profile in [false, true] {
            let profile = if replace_profile {
                "history-profile-replaced"
            } else {
                "history-row-removed"
            };
            let (storage, row) = input_fixture(profile)?;
            let original = std::fs::read(storage.sessions_path())?;
            let fence = row.native_input_fence(false)?;
            drop(fence.lock_original_history()?);
            let profile_path = storage.sessions_path().parent().unwrap();
            let retained = profile_path.with_file_name(format!("{profile}-original"));
            if replace_profile {
                std::fs::rename(profile_path, &retained)?;
                std::fs::create_dir(profile_path)?;
                std::fs::write(storage.sessions_path(), &original)?;
            } else {
                storage.update(|rows, _| {
                    rows.clear();
                    Ok(())
                })?;
            }
            assert!(fence.lock().is_err());
            assert!(fence.lock_original_history().is_err());
            if replace_profile {
                std::fs::remove_dir_all(profile_path)?;
                std::fs::rename(&retained, profile_path)?;
            } else {
                crate::session::storage::atomic_write(storage.sessions_path(), &original)?;
            }
            assert!(
                fence.try_lock_original_history().is_err(),
                "restored bytes cannot erase observed physical loss"
            );
            assert!(fence.lock().is_err());
            drop(row.native_input_fence(false)?.lock()?);
        }
        Ok(())
    }
}
