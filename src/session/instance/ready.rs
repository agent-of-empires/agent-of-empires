//! Making a pane ready to receive input before a send.

use super::*;

use crate::session::storage::{NativeInputRevision, NativeInputStore, StorageFlock};
use crate::session::Storage;

/// Outcome of `Instance::ensure_pane_ready`. Callers surface this so the user
/// knows what (if anything) happened on their behalf before a send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureReadyOutcome {
    /// Pane was already alive; no action taken.
    AlreadyAlive,
    /// A confirmed dead pane was conditionally removed and started without Restart intent.
    Respawned,
    /// Tmux session did not exist and was started via the resume-fallback
    /// path. Healthy resume and fresh launch both use this outcome;
    /// ambiguous probe failures use `ResumeFailed` instead.
    Started,
    /// Resume failed ambiguously while trying to start or respawn the pane.
    /// The durable sid remains stored for an explicit retry.
    ResumeFailed { sid: String },
    /// Readiness is unknown. No input may be sent on this outcome.
    Indeterminate { cause: LaunchIndeterminateCause },
}

/// Errors `ensure_pane_ready` can return. Separating transient lifecycle
/// states from real tmux failures lets HTTP callers map them to 409 (retry)
/// vs 500 (real failure) instead of lumping everything as a tmux error.
#[derive(Debug)]
pub enum EnsureReadyError {
    /// Instance is mid-lifecycle (Creating/Deleting). Caller should retry.
    Transient(Status),
    /// Instance is structured view-mode (no backing tmux pane); send is not supported.
    StructuredView,
    /// The pane needed a start, but the session is archived or trashed.
    Blocked(StartBlocked),
    /// Underlying tmux operation failed.
    Tmux(anyhow::Error),
}

impl From<anyhow::Error> for EnsureReadyError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast_ref::<StartBlocked>() {
            Some(blocked) => EnsureReadyError::Blocked(*blocked),
            None => EnsureReadyError::Tmux(error),
        }
    }
}

impl std::fmt::Display for EnsureReadyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnsureReadyError::Transient(status) => {
                write!(
                    f,
                    "Session is mid-lifecycle ({status:?}); cannot send right now"
                )
            }
            EnsureReadyError::StructuredView => write!(
                f,
                "Acp-mode sessions have no tmux pane; send is not supported"
            ),
            EnsureReadyError::Blocked(blocked) => write!(f, "{blocked}"),
            EnsureReadyError::Tmux(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EnsureReadyError {}

/// A peer purged the stored row while a caller still held its cached copy.
#[derive(Debug, thiserror::Error)]
#[error("session no longer exists")]
pub struct SessionGone;

#[derive(Debug, thiserror::Error)]
pub(crate) enum NativeInputError {
    #[error(
        "Native target ownership changed or is unavailable; input delivery stopped without retry"
    )]
    Ownership,
    #[error("Agent is not ready for programmatic input; no message was submitted")]
    AgentNotReady,
}

/// Immutable native admission scope shared by one captured physical input route.
pub(crate) struct NativeInputFence {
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
    pub(crate) fn capture(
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
    pub(crate) fn capture_route(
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
    pub(crate) fn lock(&self) -> Result<StorageFlock> {
        self.lock_scoped(NativeFenceUse::Input)
    }

    /// Runtime observations compare incarnation, not input or recovery permission.
    pub(crate) fn lock_observation(&self) -> Result<StorageFlock> {
        self.lock_scoped(NativeFenceUse::Observation)
    }

    /// Additional controller custody may only restrict an observation fence,
    /// never override its physical profile, creation or generation checks.
    pub(crate) fn lock_observation_matching(
        &self,
        matches: impl FnOnce(&Instance) -> bool,
    ) -> Result<StorageFlock> {
        self.lock_scoped_matching(NativeFenceUse::Observation, matches, false)?
            .context(NativeInputError::Ownership)
    }

    pub(crate) fn try_lock_observation_matching(
        &self,
        matches: impl FnOnce(&Instance) -> bool,
    ) -> Result<Option<StorageFlock>> {
        self.lock_scoped_matching(NativeFenceUse::Observation, matches, true)
    }

    /// Original history or an already-owned resource continuation only. This
    /// does not permit input, current-state folds, model changes, or ACKs.
    pub(crate) fn lock_original_history(&self) -> Result<StorageFlock> {
        self.lock_scoped(NativeFenceUse::OriginalHistory)
    }

    pub(crate) fn try_lock_original_history(&self) -> Result<Option<StorageFlock>> {
        self.lock_scoped_matching(NativeFenceUse::OriginalHistory, |_| true, true)
    }

    pub(crate) fn lock_original_history_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::OriginalHistory, |_| true, project, false)
    }

    /// Copy source evidence from the existing witness before any queue wait.
    /// The returned guard retains the physical lifecycle exclusion.
    pub(crate) fn try_lock_original_history_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::OriginalHistory, |_| true, project, true)
    }

    pub(crate) fn lock_observation_project<T>(
        &self,
        project: impl FnOnce(&Instance, &Storage) -> Result<T>,
        nonblocking: bool,
    ) -> Result<Option<(StorageFlock, T)>> {
        self.lock_scoped_project(NativeFenceUse::Observation, |_| true, project, nonblocking)
    }

    pub(crate) fn lock_pane_observation_project<T>(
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
    /// Ensure physical presence without inferring death from Status or a shell.
    /// Implicit launch carries its Missing/Dead proof across hooks. Positive
    /// readiness is still required here; input revalidates its physical fence at effect time.
    pub fn ensure_pane_ready(&mut self) -> Result<EnsureReadyOutcome, EnsureReadyError> {
        self.ensure_pane_ready_with_size(None)
    }

    /// Like [`ensure_pane_ready`](Self::ensure_pane_ready), but seeds a
    /// freshly created or respawned pane at `size` (cols, rows) instead of
    /// letting tmux fall back to its 80x24 default.
    ///
    /// Live-send entry passes the visible preview-pane size here so the agent
    /// boots at the width it will be shown at. Without it the agent boots
    /// narrow (80 cols) and depends on a single post-boot `resize-window`
    /// SIGWINCH to grow into the live area. That SIGWINCH races the agent's
    /// startup: if it lands before the agent installs its resize handler the
    /// reflow is lost, and because the per-frame resize loop is deduped on the
    /// (already-correct) tmux window size, nothing re-issues it. The pane then
    /// stays pinned at ~80 cols until live mode is exited and re-entered.
    ///
    /// `None` keeps tmux's default for callers with no target geometry.
    pub fn ensure_pane_ready_with_size(
        &mut self,
        size: Option<(u16, u16)>,
    ) -> Result<EnsureReadyOutcome, EnsureReadyError> {
        if matches!(self.status, Status::Creating | Status::Deleting) {
            return Err(EnsureReadyError::Transient(self.status));
        }
        if self.is_structured() {
            return Err(EnsureReadyError::StructuredView);
        }
        let (_, _, physical) = match self.observe_native_pane() {
            Ok(observation) => observation,
            Err(error) => {
                if let Some(cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                    return Ok(EnsureReadyOutcome::Indeterminate { cause: *cause });
                }
                return Err(error.into());
            }
        };
        if physical == crate::tmux::utils::PaneProbe::Alive {
            return Ok(match self.positive_pane_readiness() {
                Ok(true) => EnsureReadyOutcome::AlreadyAlive,
                Ok(false) => EnsureReadyOutcome::Indeterminate {
                    cause: LaunchIndeterminateCause::StabilizationExpired,
                },
                Err(error) => EnsureReadyOutcome::Indeterminate {
                    cause: self.probe_failure_cause(error),
                },
            });
        }
        let generation = self.lifecycle_generation;
        // Sends permit resume regardless of the automatic restart setting.
        let outcome = match self.start_with_resume_fallback(size, false, ResumeAttemptPolicy::Allow)
        {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some(cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                    return Ok(EnsureReadyOutcome::Indeterminate { cause: *cause });
                }
                return Err(error.into());
            }
        };
        match outcome {
            StartOutcome::ResumeFailed { sid } => {
                return Ok(EnsureReadyOutcome::ResumeFailed { sid });
            }
            StartOutcome::Indeterminate { cause } => {
                return Ok(EnsureReadyOutcome::Indeterminate { cause });
            }
            StartOutcome::Resumed | StartOutcome::Fresh => {}
        }
        if let Err(cause) = self.wait_for_pane_ready() {
            return Ok(EnsureReadyOutcome::Indeterminate { cause });
        }
        // A peer's unchanged generation does not itself establish readiness.
        Ok(if self.lifecycle_generation == generation {
            EnsureReadyOutcome::AlreadyAlive
        } else if physical == crate::tmux::utils::PaneProbe::Dead {
            EnsureReadyOutcome::Respawned
        } else {
            EnsureReadyOutcome::Started
        })
    }

    pub(super) fn positive_pane_readiness(&self) -> Result<bool> {
        let panes = crate::tmux::batch_pane_metadata()?;
        let Some((_, pane)) = crate::tmux::agent_pane_metadata_in(&panes, &self.id, &self.title)?
        else {
            return Ok(false);
        };
        self.pane_is_ready(pane, true)
    }

    pub(crate) fn pane_is_ready(
        &self,
        pane: &crate::tmux::PaneMetadata,
        trust_hook_status: bool,
    ) -> Result<bool> {
        self.pane_is_ready_before(
            pane,
            trust_hook_status,
            &crate::tmux::TmuxCommandDeadline::new(),
        )
    }

    fn pane_is_ready_before(
        &self,
        pane: &crate::tmux::PaneMetadata,
        trust_hook_status: bool,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<bool> {
        if pane.pane_dead {
            return Ok(false);
        }
        anyhow::ensure!(
            self.unproven_native_birth_generation.is_none(),
            LaunchIndeterminateCause::OwnershipUnproven
        );
        if self.expects_shell() || !self.launches_agent_itself() {
            return Ok(true);
        }
        if pane.pane_current_command.as_deref().is_some_and(|command| {
            !crate::tmux::utils::is_pane_running_shell_command(
                command,
                pane.pane_start_command_is_protected,
            )
        }) {
            return Ok(true);
        }
        if trust_hook_status && self.current_launch_hook_status(pane, deadline).is_some() {
            return Ok(true);
        }
        anyhow::ensure!(
            pane.pane_current_command.is_some(),
            "Agent pane command is unknown"
        );
        Ok(false)
    }

    fn current_launch_hook_status(
        &self,
        pane: &crate::tmux::PaneMetadata,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<crate::session::Status> {
        let active = self.active_execution.as_ref()?;
        let binding = self.agent_session_binding.as_ref()?;
        let session_id = self.agent_session_id.as_deref()?;
        if active.binding.agent != self.tool
            || binding.session_id != session_id
            || !Self::execution_identity_matches(binding.execution.as_ref()?, &active.binding)
        {
            return None;
        }
        let status =
            crate::hooks::read_hook_status_for_launch(&self.id, &active.launch_id, session_id)?;
        let pid = pane.pane_pid?;
        let output = deadline
            .run(crate::tmux::tmux_query_command().args([
                "display-message",
                "-t",
                &pane.pane_id,
                "-p",
                "#{session_id}|#{pane_id}|#{pane_pid}|#{@aoe-hook-launch}",
            ]))
            .ok()?;
        let expected = format!(
            "{}|{}|{pid}|{pid}:{}",
            pane.session_id, pane.pane_id, active.launch_id
        );
        (output.status.success() && str::from_utf8(&output.stdout).ok()?.trim_end() == expected)
            .then_some(status)
    }

    /// Wait up to three seconds for a newly born live pane to leave its boot shell.
    /// Missing, dead, unknown and still-settling panes remain indeterminate.
    pub(crate) fn wait_for_pane_ready(&self) -> Result<(), LaunchIndeterminateCause> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3000);
        let tmux_deadline = crate::tmux::TmuxCommandDeadline::until(deadline);
        loop {
            let panes = crate::tmux::batch_pane_metadata_before(&tmux_deadline)
                .map_err(|error| self.probe_failure_cause(error))?;
            let Some((_, pane)) =
                crate::tmux::agent_pane_metadata_in(&panes, &self.id, &self.title)
                    .map_err(|error| self.probe_failure_cause(error))?
            else {
                return Err(LaunchIndeterminateCause::OwnershipUnproven);
            };
            let ready = self
                .pane_is_ready_before(pane, true, &tmux_deadline)
                .map_err(|error| self.probe_failure_cause(error))?;
            match readiness_retry_delay(
                ready,
                deadline.saturating_duration_since(std::time::Instant::now()),
            )? {
                Some(delay) => std::thread::sleep(delay),
                None => return Ok(()),
            }
        }
    }

    /// Conditional equality for queued native preparation, not permission to launch.
    /// Stream only selected context into a fixed digest; never expose the bindings.
    pub(crate) fn native_preparation_selection(&self) -> serde_json::Result<[u8; 32]> {
        use sha2::{Digest, Sha256};

        struct SelectionDigest(Sha256);
        impl std::io::Write for SelectionDigest {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut digest = SelectionDigest(Sha256::new());
        digest.0.update(b"aoe-native-preparation-selection-v1\0");
        serde_json::to_writer(
            &mut digest,
            &(
                &self.tool,
                &self.command,
                &self.extra_args,
                &self.agent_session_id,
                &self.agent_session_binding,
                &self.resume_intent,
                &self.resume_binding,
                &self.pi_session_path,
            ),
        )?;
        Ok(digest.0.finalize().into())
    }

    /// Capture authority once for a physical input route; never retarget it after invalidation.
    pub(crate) fn native_input_fence(
        &self,
        agent: bool,
    ) -> Result<std::sync::Arc<NativeInputFence>> {
        NativeInputFence::capture(
            &self.effective_profile(),
            &self.id,
            self.created_at,
            self.lifecycle_generation,
            agent,
            None,
        )
    }

    pub(crate) fn agent_input_session(
        &self,
        name: &str,
        physical: std::sync::Arc<LegacyToolObservation>,
        wait: bool,
        captured_fence: Option<std::sync::Arc<NativeInputFence>>,
    ) -> Result<tmux::Session> {
        self.ensure_startable()?;
        anyhow::ensure!(
            !self.is_structured(),
            "Session no longer has a terminal agent"
        );
        let fence = match captured_fence {
            Some(fence) => fence,
            None => self.native_input_fence(true)?,
        };
        let mut session =
            tmux::Session::from_observation(name, physical).with_native_input_fence(fence);
        if wait {
            session.wait_until_ready(
                std::time::Duration::from_secs(5),
                crate::agents::ready_markers(&self.tool),
            );
        }
        session.admit_agent_input(self.expects_shell(), true)?;
        Ok(session)
    }
}

fn readiness_retry_delay(
    ready: bool,
    remaining: std::time::Duration,
) -> Result<Option<std::time::Duration>, LaunchIndeterminateCause> {
    if ready {
        return Ok(None);
    }
    if remaining.is_zero() {
        return Err(LaunchIndeterminateCause::StabilizationExpired);
    }
    Ok(Some(remaining.min(std::time::Duration::from_millis(50))))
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
        row.advance_auxiliary_generation_in(&storage)?;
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
        row.view = View::Structured;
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

    #[test]
    fn a_completed_readiness_probe_is_accepted_at_the_deadline() {
        let boundary = std::time::Duration::ZERO;
        assert!(matches!(readiness_retry_delay(true, boundary), Ok(None)));
        assert!(matches!(
            readiness_retry_delay(false, boundary),
            Err(LaunchIndeterminateCause::StabilizationExpired)
        ));
    }

    #[test]
    fn test_ensure_pane_ready_bails_on_creating() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Creating;
        match inst.ensure_pane_ready() {
            Err(EnsureReadyError::Transient(Status::Creating)) => {}
            other => panic!("expected Transient(Creating), got {other:?}"),
        }
    }

    #[test]
    fn test_ensure_pane_ready_bails_on_deleting() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Deleting;
        match inst.ensure_pane_ready() {
            Err(EnsureReadyError::Transient(Status::Deleting)) => {}
            other => panic!("expected Transient(Deleting), got {other:?}"),
        }
    }

    #[test]
    fn test_ensure_pane_ready_bails_on_structured() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.view = View::Structured;
        match inst.ensure_pane_ready() {
            Err(EnsureReadyError::StructuredView) => {}
            other => panic!("expected StructuredView, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cached_presence_never_makes_an_unknown_probe_ready() {
        if std::env::var_os("AOE_TEST_READY_UNKNOWN_CHILD").is_none() {
            if !crate::tmux::test_helpers::tmux_available() {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let not_directory = root.path().join("not-directory");
            std::fs::write(&not_directory, b"not a socket directory").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "session::instance::ready::tests::cached_presence_never_makes_an_unknown_probe_ready",
                    "--nocapture",
                ])
                .env("AOE_TEST_READY_UNKNOWN_CHILD", "1")
                .env("AOE_TMUX_SOCKET", not_directory.join("socket"))
                .env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"));
            let output =
                crate::process::run_with_timeout(&mut child, crate::tmux::TMUX_COMMAND_TIMEOUT * 3)
                    .unwrap()
                    .expect("private unknown-probe test must complete");
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut instance = Instance::new("cached-unknown-readiness", root.path().to_str().unwrap());
        instance.status = Status::Running;
        let session = instance.tmux_session().unwrap();
        assert_eq!(
            crate::tmux::utils::probe_pane(session.name()),
            crate::tmux::utils::PaneProbe::Unknown
        );
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[session.name()]);
        assert!(
            session.exists(),
            "the stale positive cache must be established"
        );
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::ObservationFailed,
            }
        );
        assert_eq!(instance.status, Status::Running);
        assert_eq!(instance.last_start_time, None);
    }

    #[test]
    #[serial_test::serial]
    fn alive_boot_shell_requires_positive_readiness_before_reuse() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut instance = Instance::new("unsettled-readiness", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "unsettled-readiness".into();
        instance.status = Status::Starting;
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "/bin/sh",])
            .status()
            .unwrap()
            .success());
        let pane = crate::tmux::test_helpers::only_pane_id(&name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let panes = crate::tmux::batch_pane_metadata().unwrap();
            let (_, observed) =
                crate::tmux::agent_pane_metadata_in(&panes, &instance.id, &instance.title)
                    .expect("unambiguous boot-shell target")
                    .expect("the boot shell must appear in the readiness batch");
            assert_eq!(observed.pane_id, pane);
            if !observed.pane_dead
                && observed.pane_pid.is_some()
                && observed
                    .pane_current_command
                    .as_deref()
                    .is_some_and(|command| {
                        crate::tmux::utils::is_pane_running_shell_command(
                            command,
                            observed.pane_start_command_is_protected,
                        )
                    })
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the controlled unprotected boot shell did not become observable: {:?}",
                observed.pane_current_command
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matches!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::Indeterminate { .. }
        ));
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
        assert!(crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, "exec sleep 60",])
            .status()
            .unwrap()
            .success());
        crate::tmux::test_helpers::wait_for_pane_command(&pane, "sleep");
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::AlreadyAlive
        );
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
    }

    #[test]
    #[serial_test::serial]
    fn missing_pane_with_positive_cache_requires_a_real_launch() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_status_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let mut instance = Instance::new("missing-positive-cache", root.path().to_str().unwrap());
        instance.tool = "bash".into();
        instance.command = "bash".into();
        instance.source_profile = "missing-positive-cache".into();
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let session = instance.tmux_session().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[session.name()]);
        assert_eq!(
            crate::tmux::utils::probe_pane(session.name()),
            crate::tmux::utils::PaneProbe::Missing
        );
        let outcome = instance.ensure_pane_ready().unwrap();
        assert_eq!(
            crate::tmux::utils::probe_pane(session.name()),
            crate::tmux::utils::PaneProbe::Alive,
            "successful ensure must create a physical pane, not trust cached presence: {outcome:?}"
        );
        assert!(matches!(outcome, EnsureReadyOutcome::Started));
    }

    /// Real-tmux integration: an alive pane yields AlreadyAlive with no
    /// status/start_time mutations. Skipped if tmux isn't installed.
    // Serialized: this test creates and kills a real tmux session.
    #[test]
    #[serial_test::serial]
    fn test_ensure_pane_ready_alive_pane_is_noop() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let root = tempfile::TempDir::new().unwrap();
        let cwd = root.path().to_str().unwrap();
        let mut inst = Instance::new("ensure_alive_test", cwd);
        inst.tool = "claude".into();
        inst.command = "sleep 60".into();
        assert_eq!(
            crate::agents::get_agent(&inst.tool).map(|agent| agent.binary),
            Some("claude")
        );
        // An explicit command override accepts its live protected launch shell.
        assert!(inst.has_command_override());
        let session = inst.tmux_session().unwrap();
        let _pane_guard = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
        session
            .create_with_size(
                cwd,
                Some(&inst.command),
                Some((80, 24)),
                &inst.source_profile,
            )
            .expect("managed agent pane");
        crate::tmux::refresh_session_cache();
        let pane = crate::tmux::test_helpers::only_pane_id(session.name());
        let panes = crate::tmux::batch_pane_metadata().unwrap();
        let (_, before) = crate::tmux::agent_pane_metadata_in(&panes, &inst.id, &inst.title)
            .expect("unambiguous managed agent target")
            .expect("managed agent pane appears in the readiness batch");
        assert_eq!(before.pane_id, pane);
        assert!(!before.pane_dead);
        let pid = before.pane_pid.expect("live pane has a PID");

        inst.status = Status::Running;
        let prev_start = inst.last_start_time;
        let prev_status = inst.status;

        let outcome = inst.ensure_pane_ready().expect("ensure_pane_ready ok");
        assert_eq!(outcome, EnsureReadyOutcome::AlreadyAlive);
        assert_eq!(inst.last_start_time, prev_start);
        assert_eq!(inst.status, prev_status);
        let panes = crate::tmux::batch_pane_metadata().unwrap();
        let (_, after) = crate::tmux::agent_pane_metadata_in(&panes, &inst.id, &inst.title)
            .unwrap()
            .expect("same managed agent after ensure");
        assert_eq!(after.pane_id, pane);
        assert_eq!(after.pane_pid, Some(pid));
    }
}
