//! Attest terminal recovery before teardown and retain failed targets for explicit recovery.

use super::*;

pub use aoe_daemon_client::ManagedResumeCause;

pub(super) fn managed_resume_cause(error: &anyhow::Error) -> ManagedResumeCause {
    if let Some(refusal) = error.downcast_ref::<ManagedResumeRefused>() {
        refusal.0
    } else if let Some(cause) = error.downcast_ref::<ManagedResumeCause>() {
        *cause
    } else if error.is::<super::execution::UnattestedOpenCodeSchema>() {
        ManagedResumeCause::OpenCodeSchemaUnattested
    } else if error.is::<super::execution::UnattestedCodexPolicy>() {
        ManagedResumeCause::CodexConversationUnverified
    } else {
        ManagedResumeCause::ExecutionContextUnattested
    }
}

/// The saved row resumes by default, so a refusal of its restored fork keeps the managed recovery
/// message.
pub(super) fn refuse_restored_fork(restored: bool, error: anyhow::Error) -> anyhow::Error {
    if !restored {
        return error;
    }
    let cause = managed_resume_cause(&error);
    error.context(ManagedResumeRefused(cause))
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message())]
pub struct ManagedResumeRefused(pub ManagedResumeCause);

#[derive(Debug, thiserror::Error)]
#[error("agent exited immediately when pinned to session id {sid}{detail}")]
pub struct PinnedLaunchExited {
    sid: String,
    detail: String,
}

/// Who requested the launch and whether they authorized a conversation change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeAttemptPolicy {
    /// Recover the same conversation only when automatic resume is enabled.
    Automatic,
    /// Manual restart: honor configured Fresh and an explicitly retried persistent pin.
    HonorAutoResumeSetting,
    /// Manual terminal Start, after the caller has checked for an attachable pane.
    ExplicitTerminalStart,
    /// Explicit view switch: a kept target never becomes configured Fresh.
    ExplicitTerminalHandoff,
    /// Resume for input delivery regardless of the restart setting, without retrying a failed ID.
    Allow,
}

pub struct LaunchReservation {
    pub initial_approval: Option<crate::session::initial_launch::ExactApproval>,
    pub generation: u64,
    pub revival: Option<RevivalTarget>,
    pub title_lock: crate::session::storage::StorageFlock,
    pub lifecycle_lock: crate::session::storage::StorageFlock,
}

pub struct RevivalTarget {
    pub(super) pane: std::sync::Arc<LegacyToolObservation>,
    pub state: crate::tmux::utils::PaneProbe,
}

impl RevivalTarget {
    pub fn observation(&self) -> &LegacyToolObservation {
        &self.pane
    }
}

pub struct PreparedLaunchReservation {
    initial_approval: Option<crate::session::initial_launch::ExactApproval>,
    pub generation: u64,
    pub(super) revival: Option<RevivalTarget>,
    retired: Option<Option<PrimeRootPublication>>,
}

impl PreparedLaunchReservation {
    pub fn take_initial_approval(
        &mut self,
    ) -> Option<crate::session::initial_launch::ExactApproval> {
        self.initial_approval.take()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("Indeterminate launch is pending durable finalization: {cause}")]
pub struct LaunchFinalizationPending {
    pub generation: u64,
    pub cause: LaunchIndeterminateCause,
    evidence: std::sync::Arc<(Instance, LaunchProbe, Option<LaunchSandboxSnapshot>)>,
    restart_rollback: Option<std::sync::Arc<(Instance, Instance)>>,
}

impl LaunchFinalizationPending {
    pub fn with_restart_rollback(mut self, before: Instance, admitted: Instance) -> Self {
        self.restart_rollback = Some(std::sync::Arc::new((before, admitted)));
        self
    }

    pub(crate) fn probe_birth(&self) -> Result<bool> {
        self.evidence.1.probe_birth()
    }

    pub(crate) fn apply(&self, row: &mut Instance, birth_proven: bool) {
        if !row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, self.generation) {
            return;
        }
        let (source, probe, sandbox_prior) = self.evidence.as_ref();
        source.apply_indeterminate_launch(
            row,
            self.generation,
            &probe.expected,
            sandbox_prior.as_ref(),
            birth_proven,
        );
        if let Some((before, admitted)) = self.restart_rollback.as_deref() {
            row.restore_refused_restart_fields(before, admitted, Status::Starting);
        }
    }
}
/// Finite launch observations safe to expose without tmux diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchIndeterminateCause {
    CommandTimedOut,
    ObservationFailed,
    StabilizationExpired,
    OwnershipUnproven,
    NonExclusivePane,
}

impl LaunchIndeterminateCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CommandTimedOut => "command_timed_out",
            Self::ObservationFailed => "observation_failed",
            Self::StabilizationExpired => "stabilization_expired",
            Self::OwnershipUnproven => "ownership_unproven",
            Self::NonExclusivePane => "non_exclusive_pane",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::CommandTimedOut => "Agent readiness is unknown because a tmux command timed out. Runtime and conversation preserved. Inspect the existing pane and restore tmux access before retrying; no input was sent.",
            Self::ObservationFailed => "Agent readiness is unknown because tmux observation failed. Runtime and conversation preserved. Inspect the existing pane and restore tmux access before retrying; no input was sent.",
            Self::StabilizationExpired => "Agent readiness was not established within the observation window. Runtime and conversation preserved. Inspect the existing pane before retrying; no input was sent.",
            Self::OwnershipUnproven => "Agent readiness is unknown because launch ownership changed or could not be proved. Runtime and conversation preserved. Inspect the current pane. Use Restart only if you intend to replace it; no input was sent.",
            Self::NonExclusivePane => "This tmux session has extra windows or panes, or shares a linked window. Revival left it untouched. Inspect the session; use Stop, then Start if you intend to stop it.",
        }
    }
}

impl std::fmt::Display for LaunchIndeterminateCause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for LaunchIndeterminateCause {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeResult {
    Alive,
    Dead,
    Indeterminate(LaunchIndeterminateCause),
}

/// Transient proof captured at physical launch, before publication can adopt peer state.
#[derive(Debug, Clone)]
pub(super) struct LaunchProbe {
    pub(super) tmux_session: String,
    pub(super) pane: Option<std::sync::Arc<LegacyToolObservation>>,
    pub(super) expected: ConversationState,
}

impl LaunchProbe {
    pub(super) fn probe_birth(&self) -> Result<bool> {
        let Some(pane) = self.pane.as_ref() else {
            return Ok(false);
        };
        Ok(crate::tmux::utils::probe_owned_pane(
            &self.tmux_session,
            pane,
            &crate::tmux::TmuxCommandDeadline::new(),
        )?
        .is_some_and(|observed| observed.state == crate::tmux::utils::PaneProbe::Alive))
    }
}

pub(super) struct LaunchFailure {
    pub(super) error: anyhow::Error,
    pub(super) born: Option<(LaunchProbe, ConversationState)>,
}

#[derive(Debug, Clone)]
pub(super) struct LaunchSandboxSnapshot {
    pub(super) container_name: String,
    pub(super) container_id: Option<String>,
    pub(super) workdir: Option<String>,
}

pub struct ResumeLaunchOptions {
    pub resume_policy: ResumeAttemptPolicy,
    pub restart: bool,
    pub discard_sandbox_container: bool,
    pub conversation_carry: Option<ConversationCarry>,
}

const RESUME_PROBE_MAX: std::time::Duration = std::time::Duration::from_millis(3000);

const RESUME_PROBE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Grace window we keep observing after the pane stops running its boot
/// shell, before declaring `Alive`. Sized to cover the longest in-pane
/// boot before a native session rejection can exit:
/// opencode (bun-compiled native binary that loads JS, parses argv, and
/// hits the session-not-found path) reaches `pane_dead = true` between
/// ~900ms and ~1100ms after spawn on a warm cache, longer on cold or
/// heavy projects. Healthy resumes pay this entire window once; the pane is
/// fully attachable for the duration so the cost is purely in the synchronous
/// restart path's latency, not in agent responsiveness afterward.
const RESUME_PROBE_POST_SHELL_GRACE: std::time::Duration = std::time::Duration::from_millis(2000);

/// How long a sandboxed resume is watched for its agent dying, when its screen can read idle. Its
/// pane runs `docker exec`, never a shell, so the post-shell grace would start with the pane,
/// before the agent in the container has read its session id.
const RESUME_PROBE_CONTAINER_MAX: std::time::Duration = std::time::Duration::from_secs(10);

impl Instance {
    pub fn restart_with_size(&mut self, size: Option<(u16, u16)>) -> Result<StartOutcome> {
        self.restart_with_size_opts(size, false)
    }

    /// Restart the session, optionally skipping on_launch hooks (e.g. when they
    /// already ran in the background creation poller).
    pub fn restart_with_size_opts(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
    ) -> Result<StartOutcome> {
        self.restart_with_resume_policy(
            size,
            skip_on_launch,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
        )
    }

    pub(crate) fn restart_with_resume_policy(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        resume_policy: ResumeAttemptPolicy,
    ) -> Result<StartOutcome> {
        self.restart_with_retry_notice(size, skip_on_launch, resume_policy, || {})
    }

    pub fn restart_with_retry_notice(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        resume_policy: ResumeAttemptPolicy,
        on_retry: impl FnOnce(),
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            ResumeLaunchOptions {
                resume_policy,
                restart: true,
                discard_sandbox_container: false,
                conversation_carry: None,
            },
            matches!(
                resume_policy,
                ResumeAttemptPolicy::HonorAutoResumeSetting
                    | ResumeAttemptPolicy::ExplicitTerminalStart
            ),
            on_retry,
        )
    }

    /// Restart, first removing the sandbox container when `discard_sandbox_container`
    /// is set so the launch recreates it with the current tool's mounts (#3959),
    /// and carrying the conversation into the incoming account's config root
    /// when the swap changed only the account (#4030).
    /// Removal happens only once this restart owns the Launch reservation.
    pub fn restart_discarding_sandbox_container(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        discard_sandbox_container: bool,
        conversation_carry: Option<ConversationCarry>,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            ResumeLaunchOptions {
                resume_policy: ResumeAttemptPolicy::HonorAutoResumeSetting,
                restart: true,
                discard_sandbox_container,
                conversation_carry,
            },
            true,
            || {},
        )
    }

    /// Require fresh evidence from the exact pane born in this launch.
    /// Observation failure and stabilization expiry never authorize teardown.
    fn probe_settle(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
        max: std::time::Duration,
        poll: std::time::Duration,
    ) -> ProbeResult {
        use crate::tmux::utils::PaneProbe;
        let Some(pane) = probe.pane.as_ref() else {
            return ProbeResult::Indeterminate(LaunchIndeterminateCause::OwnershipUnproven);
        };
        let session = crate::tmux::Session::from_name(&probe.tmux_session);
        #[cfg(test)]
        let max = tests::probe_max(max);
        let started_at = std::time::Instant::now();
        let mut deadline = started_at + max;
        let mut watch_screen = self.is_sandboxed();
        #[cfg(test)]
        let mut past_host_grace = false;
        let mut first_post_shell = None;
        if let Err(cause) = self.fence_launch_probe(storage, generation, probe) {
            return ProbeResult::Indeterminate(cause);
        }
        let command_deadline = crate::tmux::TmuxCommandDeadline::new();
        #[cfg(test)]
        let command_deadline = tests::probe_deadline(command_deadline);
        loop {
            let observation =
                crate::tmux::utils::probe_owned_pane(session.name(), pane, &command_deadline);
            let crate::tmux::utils::OwnedPaneProbe { state, shell, .. } = match observation {
                Ok(Some(observation)) => observation,
                Ok(None) => {
                    return ProbeResult::Indeterminate(LaunchIndeterminateCause::OwnershipUnproven)
                }
                Err(error) => return self.indeterminate_probe(error),
            };
            match state {
                PaneProbe::Dead | PaneProbe::Missing => {
                    return match self.fence_launch_probe(storage, generation, probe) {
                        Ok(()) => ProbeResult::Dead,
                        Err(cause) => ProbeResult::Indeterminate(cause),
                    };
                }
                PaneProbe::Unknown => {
                    return ProbeResult::Indeterminate(LaunchIndeterminateCause::ObservationFailed)
                }
                PaneProbe::Alive => {}
            }
            let now = std::time::Instant::now();
            if watch_screen {
                match self.screen_reads_idle(&session, &pane.identity.pane_id) {
                    Some(idle) => {
                        deadline = started_at + RESUME_PROBE_CONTAINER_MAX;
                        #[cfg(test)]
                        if !past_host_grace
                            && now.duration_since(started_at) >= RESUME_PROBE_POST_SHELL_GRACE
                        {
                            past_host_grace = true;
                            tests::container_probe_past_host_grace(&session);
                        }
                        if idle && !shell {
                            match crate::tmux::utils::probe_owned_pane(
                                session.name(),
                                pane,
                                &command_deadline,
                            ) {
                                Ok(Some(observation))
                                    if observation.state == PaneProbe::Alive
                                        && !observation.shell =>
                                {
                                    #[cfg(test)]
                                    tests::container_probe_read_idle();
                                    return match self.fence_launch_probe(storage, generation, probe)
                                    {
                                        Ok(()) => ProbeResult::Alive,
                                        Err(cause) => ProbeResult::Indeterminate(cause),
                                    };
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => {
                                    return ProbeResult::Indeterminate(
                                        LaunchIndeterminateCause::OwnershipUnproven,
                                    )
                                }
                                Err(error) => return self.indeterminate_probe(error),
                            }
                        }
                    }
                    None => watch_screen = false,
                }
            }
            if !watch_screen && !shell {
                #[cfg(test)]
                let entered_post_shell = first_post_shell.is_none();
                let started = *first_post_shell.get_or_insert(now);
                #[cfg(test)]
                if entered_post_shell {
                    tests::post_shell_observed(&session);
                }
                if now.duration_since(started) >= RESUME_PROBE_POST_SHELL_GRACE {
                    return match self.fence_launch_probe(storage, generation, probe) {
                        Ok(()) => ProbeResult::Alive,
                        Err(cause) => ProbeResult::Indeterminate(cause),
                    };
                }
            } else {
                first_post_shell = None;
            }
            if now >= deadline {
                return ProbeResult::Indeterminate(LaunchIndeterminateCause::StabilizationExpired);
            }
            std::thread::sleep(poll);
        }
    }

    fn fence_launch_probe(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
    ) -> std::result::Result<(), LaunchIndeterminateCause> {
        let rows = storage
            .load()
            .map_err(|error| self.probe_failure_cause(error))?;
        if let Some(row) = rows.iter().find(|row| {
            row.id == self.id
                && row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
                && probe.expected.matches_launch_observation(row)
        }) {
            if probe.expected.intent != row.resume_intent {
                // OMP deliberately clears the local anchor while awaiting confirmation.
                // Restore the exact fenced anchor too, or the first different capture loses its CAS.
                self.set_agent_conversation(
                    row.agent_session_id.clone(),
                    row.agent_session_binding.clone(),
                    row.pi_session_path.clone(),
                );
                self.resume_intent.clone_from(&row.resume_intent);
                self.resume_binding.clone_from(&row.resume_binding);
            }
            Ok(())
        } else {
            Err(LaunchIndeterminateCause::OwnershipUnproven)
        }
    }

    fn indeterminate_probe(&self, error: anyhow::Error) -> ProbeResult {
        ProbeResult::Indeterminate(self.probe_failure_cause(error))
    }

    pub(super) fn probe_failure_cause(&self, error: anyhow::Error) -> LaunchIndeterminateCause {
        if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
            return cause;
        }
        let cause = if error.chain().any(|source| {
            source
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
        }) {
            LaunchIndeterminateCause::CommandTimedOut
        } else {
            LaunchIndeterminateCause::ObservationFailed
        };
        tracing::warn!(target: "session.store", session = %self.id, cause = cause.as_str(), error = %format_args!("{error:#}"), "launch observation is indeterminate");
        cause
    }

    /// Start the selected conversation or an intentional Fresh launch.
    ///
    /// A failed resume probe preserves the target and blocks automatic retries.
    /// A pinned fresh launch gets the same liveness probe, but cannot mark a
    /// resume failure because it did not resume. Unknown readiness leaves the
    /// runtime intact. Structured sessions defer to the ACP supervisor.
    pub(crate) fn start_with_resume_fallback(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        resume_policy: ResumeAttemptPolicy,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            ResumeLaunchOptions {
                resume_policy,
                restart: false,
                discard_sandbox_container: false,
                conversation_carry: None,
            },
            resume_policy == ResumeAttemptPolicy::ExplicitTerminalStart,
            || {},
        )
    }

    fn orchestrate_resume_launch(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        options: ResumeLaunchOptions,
        approve_initial_launch: bool,
        on_retry: impl FnOnce(),
    ) -> Result<StartOutcome> {
        let profile = self.effective_profile();
        let storage = crate::session::storage::Storage::new(&profile, self.resolve_file_watch())
            .context("failed to open lifecycle lock storage")?;
        let outcome = self.orchestrate_resume_launch_with_approval_in(
            &storage,
            size,
            skip_on_launch,
            options,
            approve_initial_launch,
        );
        if let Some(pending) = outcome
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<crate::session::storage::RefusedLaunchRelease>())
        {
            crate::session::storage::retry_deferred_lifecycle_release(
                true,
                || {
                    crate::session::SessionStore::release_lifecycle_reservation(
                        &storage,
                        &self.id,
                        crate::session::LifecycleRelease::RefusedLaunch(pending.status),
                        pending.generation,
                        None,
                    )
                },
                std::thread::sleep,
            )?;
            return outcome;
        }
        let Some(pending) = outcome
            .as_ref()
            .err()
            .filter(|error| !error.is::<LifecycleReservationError>())
            .and_then(|error| error.downcast_ref::<LaunchFinalizationPending>())
        else {
            return outcome;
        };
        // One-shot callers must not exit while a detached thread owns settlement.
        let release = crate::session::LifecycleRelease::IndeterminateLaunch(pending.clone());
        let mut on_retry = Some(on_retry);
        crate::session::storage::retry_deferred_lifecycle_release(
            true,
            || {
                crate::session::SessionStore::release_lifecycle_reservation(
                    &storage,
                    &self.id,
                    release.clone(),
                    pending.generation,
                    None,
                )
            },
            |delay| {
                if let Some(notice) = on_retry.take() {
                    notice();
                }
                std::thread::sleep(delay);
            },
        )
        .with_context(|| pending.clone())?;
        Ok(StartOutcome::Indeterminate {
            cause: pending.cause,
        })
    }

    pub(crate) fn orchestrate_resume_launch_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        options: ResumeLaunchOptions,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch_with_approval_in(
            storage,
            size,
            skip_on_launch,
            options,
            false,
        )
    }

    fn orchestrate_resume_launch_with_approval_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        mut options: ResumeLaunchOptions,
        approve_initial_launch: bool,
    ) -> Result<StartOutcome> {
        crate::session::validate_instance_id(&self.id)
            .context("refusing to start: AOE_INSTANCE_ID failed validation")?;
        if self.is_structured() {
            return Ok(StartOutcome::Fresh);
        }
        storage.check_available()?;
        if options.restart && self.is_sandboxed() {
            // A `before_start` hook the sandbox login admission needs runs here, before the
            // title lock and lifecycle flock are taken (hooks may call `aoe` on this session)
            // and before anything is stopped or discarded: the checks below then decide on
            // its real environment, and a hook failure is its own error with nothing touched.
            self.resolve_before_start_for_restart(storage, true)?;
        }

        let title_lock = crate::session::storage::acquire_session_title_lock(&self.id)
            .context("failed to acquire instance start title lock")?;
        let lifecycle_lock = storage
            .storage()
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to acquire instance start lock")?;
        self.reconcile_from_store(storage)?;
        if self.is_structured() {
            return Ok(StartOutcome::Fresh);
        }
        self.ensure_startable()?;
        let revival = match self.capture_revival_target() {
            Ok(revival) => revival,
            Err(error) => {
                return match error.downcast_ref::<LaunchIndeterminateCause>() {
                    Some(&cause) => Ok(StartOutcome::Indeterminate { cause }),
                    None => Err(error),
                };
            }
        };
        let mut promoted_restart = false;
        if !options.restart {
            use crate::tmux::utils::PaneProbe;
            match revival.as_ref().map(|target| target.state) {
                Some(PaneProbe::Unknown) => {
                    return Ok(StartOutcome::Indeterminate {
                        cause: LaunchIndeterminateCause::ObservationFailed,
                    });
                }
                Some(PaneProbe::Alive) => {
                    return Ok(match self.positive_pane_readiness() {
                        Ok(true) => StartOutcome::Fresh,
                        Ok(false) => StartOutcome::Indeterminate {
                            cause: LaunchIndeterminateCause::StabilizationExpired,
                        },
                        Err(error) => StartOutcome::Indeterminate {
                            cause: self.probe_failure_cause(error),
                        },
                    });
                }
                Some(PaneProbe::Dead) => {
                    options.restart = true;
                    promoted_restart = true;
                }
                Some(PaneProbe::Missing) | None => {}
            }
        }
        // A pane that is still running was returned above; only a launch is refused.
        crate::session::config::enforce_sandbox(self.is_sandboxed())?;
        self.check_resume_attempt(options.resume_policy)?;
        if self.status == Status::Error {
            self.status = Status::Idle;
            self.last_error.clear();
            self.last_error_evidence = None;
            self.last_error_check = None;
        }
        let initial_approval = if approve_initial_launch {
            Some(crate::session::initial_launch::ExactApproval::capture_for(
                &self.id,
                self.lifecycle_generation,
            )?)
        } else {
            None
        };
        let previous_generation = self.lifecycle_generation;
        if !approve_initial_launch {
            crate::session::initial_launch::check(&self.id, previous_generation, None)?;
        }
        let generation = self.acquire_lifecycle_reservation(
            storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )?;
        if !approve_initial_launch {
            if let Err(error) =
                crate::session::initial_launch::with_resume(&self.id, previous_generation, || {
                    Ok(((), generation))
                })
            {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        }
        let (title_lock, lifecycle_lock) = if promoted_restart && self.is_sandboxed() {
            // Refresh admission without replacing the captured physical restart target.
            drop(lifecycle_lock);
            drop(title_lock);
            let preparation = self.resolve_before_start_for_restart(storage, false);
            self.reacquire_launch_locks_after_hooks(storage, generation, preparation)?
        } else {
            (title_lock, lifecycle_lock)
        };
        if options.restart && self.is_sandboxed() {
            // Strict admission runs after hook preparation, before poller or container teardown.
            if let Err(error) = self.ensure_sandbox_launchable_strict(storage) {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        }
        // Mechanical restarts (including dead-pane promotion and directory moves)
        // are not consent. Only the Start/Restart entry points pass approval intent.
        if approve_initial_launch {
            self.clear_initial_plugins();
        }
        self.resume_reserved_launch(
            storage,
            size,
            skip_on_launch,
            LaunchReservation {
                initial_approval,
                generation,
                revival,
                title_lock,
                lifecycle_lock,
            },
            options,
        )
    }

    pub(crate) fn resume_reserved_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        reservation: LaunchReservation,
        options: ResumeLaunchOptions,
    ) -> Result<StartOutcome> {
        let generation = reservation.generation;
        let reservation = match self.prepare_reserved_launch_hooks(
            storage,
            options.restart,
            options.discard_sandbox_container,
            reservation,
        ) {
            Ok(reservation) => reservation,
            Err(error) => {
                if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                    let probe = LaunchProbe {
                        tmux_session: self.tmux_session()?.name().to_owned(),
                        pane: None,
                        expected: self.conversation_state(),
                    };
                    return self
                        .preserve_indeterminate_launch(storage, generation, &probe, None, cause);
                }
                return Err(error);
            }
        };
        let hook_result =
            self.run_agent_launch_hooks(skip_on_launch, storage, None, Some(generation));
        self.finish_reserved_launch(storage, size, options, reservation, hook_result)
    }

    pub fn capture_revival_target(&self) -> Result<Option<RevivalTarget>> {
        self.capture_revival_target_in(false)
    }

    pub fn capture_exclusive_revival_target(&self) -> Result<Option<RevivalTarget>> {
        self.capture_revival_target_in(true)
    }

    fn capture_revival_target_in(&self, require_exclusive: bool) -> Result<Option<RevivalTarget>> {
        let Some(name) = crate::tmux::unique_agent_session_name(&self.id)? else {
            return Ok(None);
        };
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let (pane, state, _) = crate::tmux::utils::observe_pane(&name, &deadline)
            .map_err(|error| anyhow::Error::from(self.probe_failure_cause(error)))?
            .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
        if require_exclusive {
            let observed = crate::tmux::utils::probe_owned_pane(&name, &pane, &deadline)
                .map_err(|error| anyhow::Error::from(self.probe_failure_cause(error)))?
                .filter(|observed| observed.state == state)
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
            anyhow::ensure!(
                observed.exclusive,
                LaunchIndeterminateCause::NonExclusivePane
            );
        }
        Ok(Some(RevivalTarget {
            pane: std::sync::Arc::new(pane),
            state,
        }))
    }

    /// The boolean marks a ready pane that needs no launch.
    pub fn capture_terminal_start_target(&self) -> Result<(Option<RevivalTarget>, bool)> {
        use crate::tmux::utils::PaneProbe;

        anyhow::ensure!(
            self.terminal_handoff.is_none(),
            LifecycleReservationError::Busy(LifecycleOperation::Launch)
        );
        let Some(name) = crate::tmux::unique_agent_session_name(&self.id)? else {
            return Ok((None, false));
        };
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let metadata = crate::tmux::agent_pane_metadata_by_name(&name, &deadline)
            .map_err(|error| self.probe_failure_cause(error))?;
        if let Some(metadata) = metadata.as_ref().filter(|pane| !pane.pane_dead) {
            anyhow::ensure!(
                metadata.pane_pid.is_some() && metadata.pane_current_command.is_some(),
                LaunchIndeterminateCause::StabilizationExpired
            );
            if self.pane_is_ready(metadata, false)? {
                return Ok((None, true));
            }
        }

        // Moving a shell or retiring a corpse needs physical identity, not just metadata.
        let (pane, state, _) = crate::tmux::utils::observe_pane(&name, &deadline)
            .map_err(|error| self.probe_failure_cause(error))?
            .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
        anyhow::ensure!(
            // A restore may have no pane zero. Only inspect a live candidate in that case.
            metadata
                .as_ref()
                .map_or(state == PaneProbe::Alive, |metadata| {
                    (state == PaneProbe::Dead) == metadata.pane_dead
                        && pane.identity.session_id == metadata.session_id
                        && pane.identity.pane_id == metadata.pane_id
                        && pane.identity.pane_pid == metadata.pane_pid
                }),
            LaunchIndeterminateCause::OwnershipUnproven
        );
        Ok((
            Some(RevivalTarget {
                pane: std::sync::Arc::new(pane),
                state,
            }),
            false,
        ))
    }

    fn preserve_indeterminate_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
        sandbox_prior: Option<&LaunchSandboxSnapshot>,
        cause: LaunchIndeterminateCause,
    ) -> Result<StartOutcome> {
        self.last_error.set(cause.message().to_owned());
        if self.lifecycle_generation == generation {
            self.record_terminal_error(
                ErrorEvidenceSource::TmuxObservation,
                RuntimeEvidence::Unknown,
            );
        } else {
            self.last_error_evidence = None;
        }
        self.last_error_check = Some(std::time::Instant::now());
        self.release_indeterminate_launch(storage, generation, probe, sandbox_prior)
            .map_err(|error| {
                error.context(LaunchFinalizationPending {
                    generation,
                    cause,
                    evidence: std::sync::Arc::new((
                        self.clone(),
                        probe.clone(),
                        sandbox_prior.cloned(),
                    )),
                    restart_rollback: None,
                })
            })?;
        Ok(StartOutcome::Indeterminate { cause })
    }
    pub fn capture_before_restart_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        self.recovered_fork_child = None;
        let awaited = self.conversation_state().awaits_fork_child();
        let captured = self.stop_and_flush_poller_lifecycle_locked(storage);
        self.note_recovered_fork_child(awaited);
        captured
    }

    /// Remember the child that settled a pending fork, so the resume policy keeps it.
    /// `awaited` is whether the fork lacked a child before the capture; the
    /// in-memory intent may still read Fork after a persisted settle.
    fn note_recovered_fork_child(&mut self, awaited: bool) {
        if awaited && self.agent_session_id.is_some() {
            self.recovered_fork_child.clone_from(&self.agent_session_id);
        }
    }

    pub fn discard_reserved_restart_container(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<()> {
        let planned = if self.is_structured() && self.sandbox_info.is_some() {
            self.ensure_workspace_mount_is_project(storage, true)
        } else {
            Ok(())
        };
        if let Err(error) = planned.and_then(|()| self.discard_stale_sandbox_container()) {
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        Ok(())
    }

    pub fn prepare_reserved_launch_hooks(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        restart: bool,
        discard_sandbox_container: bool,
        reservation: LaunchReservation,
    ) -> Result<PreparedLaunchReservation> {
        let LaunchReservation {
            initial_approval,
            generation,
            revival,
            title_lock,
            lifecycle_lock,
        } = reservation;
        if let Err(error) = self.check_initial_plugins(generation) {
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        if restart {
            if let Err(error) = self.capture_before_restart_in(storage) {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        }

        let retired = if discard_sandbox_container && self.is_sandboxed() && !self.is_structured() {
            let result = self.retire_and_discard_terminal_sandbox(revival.as_ref());
            match result {
                Ok(publication) => Some(publication),
                Err(error) => {
                    if error.is::<LaunchIndeterminateCause>() {
                        let expected = self.conversation_state();
                        self.restore_capture_after_refused_revival(storage, generation, expected);
                    }
                    self.fail_reserved_launch(storage, generation, &error, None, None);
                    return Err(error);
                }
            }
        } else {
            None
        };

        drop(lifecycle_lock);
        drop(title_lock);
        Ok(PreparedLaunchReservation {
            initial_approval,
            generation,
            revival,
            retired,
        })
    }

    pub(super) fn capture_resume_launch_target_in(&mut self, stores: CaptureStorage<'_>) {
        if !self.can_recover_launch_child() {
            return;
        }
        if let Some(observation) = self.capture_freshest_conversation_in(stores) {
            if self.recovers_launch_child(Some(&observation.sid)) {
                self.apply_conversation_observation(&observation);
                self.settle_recovered_fork();
            }
        }
    }

    pub(super) fn apply_fresh_launch_intent(&mut self) -> bool {
        if std::mem::take(&mut self.force_fresh_next_launch) && self.resume_intent.is_default() {
            self.resume_intent = ResumeIntent::Cleared;
            true
        } else {
            false
        }
    }

    /// That plugin says with `session.capture.exists` whether a conversation was written.
    pub(super) fn plugin_captures_last_launch(&self) -> bool {
        self.plugin_captures(self.active_execution.as_ref())
    }

    pub(super) fn plugin_captures(&self, launch: Option<&ActiveExecution>) -> bool {
        launch
            .and_then(|active| active.capture_plugin.as_deref())
            .is_some_and(|plugin| crate::plugin::agent_integration::owns_capture(self, plugin))
    }

    fn transcript_on_disk(
        &self,
        execution: &crate::session::ExecutionBinding,
        sid: &str,
    ) -> Option<bool> {
        if self.plugin_captures_last_launch() {
            return None;
        }
        crate::session::capture::claude_transcript_lookup_in_store(
            execution.stores.first()?,
            &execution.cwd.to_string_lossy(),
            sid,
        )
    }

    fn fork_child_on_disk(&self) -> Option<bool> {
        self.transcript_on_disk(
            self.agent_session_binding.as_ref()?.execution.as_ref()?,
            self.agent_session_id.as_deref()?,
        )
    }

    /// The last launch, when its plugin reported that `sid` was never written.
    pub(crate) fn launch_reported_unwritten(&self, sid: &str) -> Option<&ActiveExecution> {
        let pin = self.unwritten_pin.as_ref()?;
        self.active_execution
            .as_ref()
            .filter(|active| pin.session_id == sid && active.launch_id == pin.launch_id)
    }

    /// Drops a spent fork parent, and returns a pending one whose child is absent.
    pub(crate) fn unwritten_fork_parent(&mut self) -> Option<ConversationBinding> {
        if !self.resume_intent.is_default() || self.resume_binding.is_none() {
            return None;
        }
        let on_disk = self.fork_child_on_disk();
        let spent = self.acp_session_id.is_some()
            || self
                .conversation_state()
                .pending_fork_parent(self.plugin_captures_last_launch())
                .is_none()
            || self
                .minted_launch
                .as_ref()
                .is_some_and(|minted| minted.confirmed)
            || on_disk == Some(true);
        if spent {
            self.resume_binding = None;
        }
        let absent = on_disk == Some(false)
            || self
                .agent_session_id
                .as_deref()
                .is_some_and(|child| self.launch_reported_unwritten(child).is_some());
        self.resume_binding.clone().filter(|_| absent)
    }

    pub(super) fn restore_unwritten_fork(&mut self) -> Result<bool> {
        let Some(parent) = self.unwritten_fork_parent() else {
            let pending = self.resume_intent.is_default()
                && self.resume_binding.is_some()
                && !self.plugin_captures_last_launch();
            let store = self
                .agent_session_binding
                .as_ref()
                .and_then(|binding| binding.execution.as_ref()?.stores.first())
                .filter(|_| pending);
            if let Some(store) = store {
                return Err(anyhow::anyhow!(
                    "can't tell whether this fork's conversation {} exists under {}/projects; launch refused so its parent isn't lost; restore access to that folder",
                    self.agent_session_id.as_deref().unwrap_or_default(),
                    store.display()
                )
                .context(ManagedResumeRefused(
                    ManagedResumeCause::ExecutionContextUnattested,
                )));
            }
            return Ok(false);
        };
        let from = parent.session_id;
        if let Some(execution) = parent.execution.as_ref().filter(|execution| {
            execution.filesystem == "host"
                && self.transcript_on_disk(execution, &from) == Some(false)
        }) {
            return Err(anyhow::anyhow!(
                "this fork has no conversation of its own and its parent conversation {from} is missing from {}; launch refused without replacing it; restore the parent, or start fresh with aoe session set-session-id {} \"\"",
                execution.stores[0].display(),
                self.id
            )
            .context(ManagedResumeRefused(ManagedResumeCause::ForkParentMissing)));
        }
        self.resume_intent = ResumeIntent::Fork { from };
        Ok(true)
    }

    /// Validate a requested resume independently of the cascade's retry policy.
    pub(super) fn preflight_resume_launch(&self) -> Result<()> {
        if self.resume_binding.is_none() || !self.resume_intent.is_default() {
            return self.preflight_conversation_target();
        }
        let mut row = self.clone();
        let restored = row.restore_unwritten_fork()?;
        row.preflight_conversation_target()
            .map_err(|error| refuse_restored_fork(restored, error))
    }

    fn preflight_conversation_target(&self) -> Result<()> {
        if self.conversation_target().is_some() {
            if let Some(execution) = self.resolve_launch_execution()? {
                let validate_target = !matches!(self.resume_intent, ResumeIntent::Default)
                    || self
                        .conversation_target()
                        .and_then(|(_, binding, _)| binding)
                        .is_some_and(ConversationBinding::is_known);
                if validate_target && !self.validate_fork_handoff(&execution)? {
                    self.validate_conversation_target(
                        &execution.binding,
                        execution.target_session_id.as_deref(),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// A recovered fork child skips the policy, as the pending fork did.
    pub(super) fn capture_then_apply_resume_policy(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        resume_policy: ResumeAttemptPolicy,
    ) -> Result<()> {
        let awaited = self.conversation_state().awaits_fork_child();
        self.capture_resume_launch_target_in(CaptureStorage::Scoped(storage));
        self.note_recovered_fork_child(awaited);
        let recovered_fork = self
            .recovered_fork_child
            .take()
            .is_some_and(|sid| self.agent_session_id.as_deref() == Some(sid.as_str()));
        if !recovered_fork {
            self.apply_resume_policy(resume_policy)?;
        }
        Ok(())
    }

    pub fn finish_reserved_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        options: ResumeLaunchOptions,
        reservation: PreparedLaunchReservation,
        hook_result: Result<()>,
    ) -> Result<StartOutcome> {
        self.finish_reserved_launch_with_receipt(
            storage,
            size,
            options,
            reservation,
            hook_result,
            |_| Ok(()),
        )
        .map(|(outcome, _)| outcome)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Reserved Terminal starts must pass through the hook result, admission check, and prior conversation slot"
    )]
    pub fn finish_reserved_terminal_start(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        options: ResumeLaunchOptions,
        reservation: PreparedLaunchReservation,
        hook_result: Result<()>,
        prior_session_id: &mut Option<String>,
        check_admission: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<StartOutcome> {
        self.finish_reserved_launch_inner(
            storage,
            size,
            options,
            reservation,
            hook_result,
            Some(prior_session_id),
            check_admission,
        )
        .map(|(outcome, _)| outcome)
    }

    pub fn finish_reserved_launch_with_receipt(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        options: ResumeLaunchOptions,
        reservation: PreparedLaunchReservation,
        hook_result: Result<()>,
        check_admission: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<(StartOutcome, Option<std::sync::Arc<LegacyToolObservation>>)> {
        self.finish_reserved_launch_inner(
            storage,
            size,
            options,
            reservation,
            hook_result,
            None,
            check_admission,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Shared launch finalization needs the frozen reservation, hook result, and optional prior conversation slot"
    )]
    fn finish_reserved_launch_inner(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        options: ResumeLaunchOptions,
        reservation: PreparedLaunchReservation,
        hook_result: Result<()>,
        prior_session_id: Option<&mut Option<String>>,
        check_admission: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<(StartOutcome, Option<std::sync::Arc<LegacyToolObservation>>)> {
        let PreparedLaunchReservation {
            initial_approval,
            generation,
            revival,
            retired,
        } = reservation;
        self.launch_created_pane = false;
        let (_title_lock, _lifecycle_lock) =
            self.reacquire_launch_locks_after_hooks(storage, generation, hook_result)?;
        if let Err(error) = check_admission(self) {
            return Err(self.release_blocked_launch(storage, generation, error));
        }
        let ResumeLaunchOptions {
            resume_policy,
            restart,
            discard_sandbox_container: _,
            conversation_carry,
        } = options;
        // Capture may refresh memory, but publication must compare against durable prior state.
        let prior = self.conversation_state();
        if let Err(error) = self.capture_then_apply_resume_policy(storage, resume_policy) {
            if restart && retired.is_none() && revival.is_some() {
                self.restore_capture_after_refused_revival(storage, generation, prior);
            } else {
                self.adopt_conversation_state(prior);
            }
            return Err(self.release_blocked_launch(storage, generation, error));
        }
        let configured_fresh = self.apply_fresh_launch_intent();
        let abandoned = if configured_fresh && prior_session_id.is_some() {
            self.agent_session_id.clone()
        } else {
            None
        };
        let preflight_owned_fresh = restart
            && revival.is_some()
            && self.conversation_target().is_none()
            && self
                .host_terminal_takeover_owner
                .as_deref()
                .is_some_and(|owner| {
                    crate::plugin::bundled_agents::host_terminal_provider(&self.tool) == Some(owner)
                });
        let preflight = if preflight_owned_fresh {
            // An owned takeover can fail even without a conversation to attest.
            self.resolve_launch_execution().map(|_| ())
        } else {
            self.preflight_resume_launch()
        };
        if let Err(error) = preflight {
            if preflight_owned_fresh && retired.is_none() {
                self.restore_capture_after_refused_revival(storage, generation, prior);
            } else {
                self.adopt_conversation_state(prior);
            }
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        let saved_default = self.resume_intent.is_default();
        let sandbox_prior = self
            .sandbox_info
            .as_ref()
            .filter(|sandbox| sandbox.enabled)
            .map(|sandbox| LaunchSandboxSnapshot {
                container_name: sandbox.container_name.clone(),
                container_id: sandbox.container_id.clone(),
                workdir: sandbox.container_workdir.clone(),
            });
        let spawned = self
            .stop_carry_and_prepare_in(
                storage,
                restart,
                conversation_carry,
                prior,
                revival.as_ref(),
                retired,
            )
            .map_err(|error| Box::new(LaunchFailure { error, born: None }))
            .and_then(|prepared| {
                self.spawn_prepared_launch(size, storage, prepared, initial_approval)
            });
        let (launch_outcome, probe) = match spawned {
            Ok(spawned) => spawned,
            Err(failure) => {
                let LaunchFailure { error, born } = *failure;
                if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                    let mut expected = self.conversation_state();
                    if saved_default {
                        expected.intent = ResumeIntent::Default;
                    }
                    let probe = LaunchProbe {
                        tmux_session: self.tmux_session()?.name().to_owned(),
                        pane: None,
                        expected,
                    };
                    let outcome = self.preserve_indeterminate_launch(
                        storage,
                        generation,
                        &probe,
                        sandbox_prior.as_ref(),
                        cause,
                    );
                    if error.is::<super::kill::RevivalStateChangedBeforeRemoval>() {
                        return match outcome {
                            Ok(_) => Err(error),
                            Err(pending) => {
                                Err(pending.context(super::kill::RevivalStateChangedBeforeRemoval))
                            }
                        };
                    }
                    return outcome.map(|outcome| (outcome, None));
                }
                let (probe, prior) = born
                    .as_ref()
                    .map(|(probe, prior)| (Some(probe), Some(prior)))
                    .unwrap_or((None, None));
                self.fail_reserved_launch(storage, generation, &error, probe, prior);
                return Err(error);
            }
        };
        let result = self.finish_resume_launch(launch_outcome, storage, generation, &probe);
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                // Probe cleanup addresses only the captured pane, never a new name owner.
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        };
        if let StartOutcome::Indeterminate { cause } = outcome {
            return self
                .preserve_indeterminate_launch(
                    storage,
                    generation,
                    &probe,
                    sandbox_prior.as_ref(),
                    cause,
                )
                .map(|outcome| (outcome, None));
        }
        let expected = (outcome == StartOutcome::Fresh).then_some(&probe.expected);
        if let Err(error) = self.commit_lifecycle_launch(storage, generation, restart, expected) {
            if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                return self
                    .preserve_indeterminate_launch(
                        storage,
                        generation,
                        &probe,
                        sandbox_prior.as_ref(),
                        cause,
                    )
                    .map(|outcome| (outcome, None));
            }
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        if let Some(prior_session_id) = prior_session_id {
            *prior_session_id = abandoned.filter(|sid| self.agent_session_id.as_ref() != Some(sid));
        }
        Ok((outcome, probe.pane))
    }

    /// Tear down the outgoing pane, carry the conversation, then build the
    /// launch command, in that order.
    ///
    /// The order is load-bearing at both ends, which is why all three steps
    /// live here rather than spread through the cascade. The outgoing agent
    /// appends to its transcript for as long as it runs, so a carry before the
    /// teardown copies a file that is still growing, and the incoming
    /// account's copy is never repaired once published. And
    /// `build_launch_command` chooses `--resume <sid>` or `--session-id <sid>`
    /// from whether the incoming account's transcript exists, so a carry after
    /// it pins an id the agent then rejects as already in use, killing the pane
    /// (#3399).
    fn stop_carry_and_prepare_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        restart: bool,
        conversation_carry: Option<ConversationCarry>,
        expected: ConversationState,
        revival: Option<&RevivalTarget>,
        retired: Option<Option<PrimeRootPublication>>,
    ) -> Result<PreparedLaunch> {
        let needs_teardown = retired.is_none() && restart;
        let publication = retired.unwrap_or_else(|| {
            if restart {
                self.prime_root_publication(true)
            } else {
                None
            }
        });
        if needs_teardown {
            let generation = self.lifecycle_generation;
            if let Err(error) = self.kill_for_revival_locked(revival) {
                if error.is::<LaunchIndeterminateCause>() {
                    self.restore_capture_after_refused_revival(storage, generation, expected);
                }
                return Err(error);
            }
        } else {
            anyhow::ensure!(
                crate::tmux::unique_agent_session_presence(&self.id)?
                    == crate::tmux::SessionExistence::Absent,
                LaunchIndeterminateCause::OwnershipUnproven
            );
        }
        if let Some(carry) = conversation_carry {
            self.absorb_published_prime_session(publication);
            // Only the default conversation may be refreshed from a final
            // observation: under Use/Fork/Cleared the launch names a specific
            // conversation, and an outgoing sidecar must not rebind it
            // (launch_command's preparation applies the same gate).
            if matches!(self.resume_intent, ResumeIntent::Default) {
                if let Some(observation) =
                    self.capture_freshest_conversation_in(CaptureStorage::Scoped(storage))
                {
                    self.apply_conversation_observation(&observation);
                }
            }
            let original = self.agent_session_binding.clone();
            let relocated = match carry.run_for(self) {
                Ok(relocated) => relocated,
                Err(error) => {
                    self.adopt_conversation_state(expected);
                    return Err(error);
                }
            };
            let excluded = original
                .filter(|binding| self.retroactive_capture_excludes.insert(binding.clone()));
            let mut prepared =
                self.prepare_launch_command_in(CaptureStorage::Scoped(storage), expected)?;
            if let Some(binding) = excluded {
                self.retroactive_capture_excludes.remove(&binding);
            }
            prepared.require_conversation_publication |= relocated;
            return Ok(prepared);
        }
        let stores = CaptureStorage::Scoped(storage);
        let prepared = self.prepare_launch_command_in(stores, expected)?;
        if restart {
            return self.refresh_prepared_prime_launch_after_pane_stop_in(
                stores,
                prepared,
                publication,
            );
        }
        Ok(prepared)
    }

    fn restore_capture_after_refused_revival(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        expected: ConversationState,
    ) {
        match self.try_restore_capture_after_refused_revival(storage, generation, expected) {
            Ok(PollerStart::Started) => {}
            Ok(outcome) => tracing::warn!(target: "session.store", session = %self.id,
                ?outcome, "retained runtime capture is not yet running after revival refusal"),
            Err(error) => tracing::warn!(target: "session.store", session = %self.id,
                error = %format_args!("{error:#}"), "retained runtime capture could not be restored"),
        }
    }

    /// A pre-removal refusal may restore only its still-current captured producer.
    fn try_restore_capture_after_refused_revival(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        expected: ConversationState,
    ) -> Result<PollerStart> {
        let rows = storage.load()?;
        anyhow::ensure!(
            self.lifecycle_generation == generation
                && rows.iter().any(|row| {
                    row.id == self.id
                        && row
                            .lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
                        && expected.matches(row)
                        && row.omp_capture_generation == self.omp_capture_generation
                }),
            LaunchIndeterminateCause::OwnershipUnproven
        );
        self.adopt_conversation_state(expected);
        self.maybe_start_poller_since_in(CaptureStorage::Scoped(storage))
    }

    fn retire_and_discard_terminal_sandbox(
        &self,
        revival: Option<&RevivalTarget>,
    ) -> Result<Option<PrimeRootPublication>> {
        let publication = self.prime_root_publication(true);
        self.kill_for_revival_locked(revival)?;
        self.discard_stale_sandbox_container()?;
        Ok(publication)
    }

    /// A failure fails the restart: relaunching into the old container would run the new tool
    /// against the previous tool's config store.
    fn discard_stale_sandbox_container(&self) -> Result<()> {
        if !self.is_sandboxed() {
            return Ok(());
        }
        let container = DockerContainer::from_session_id(&self.id);
        match container.discard() {
            crate::containers::Teardown::Removed => {
                tracing::info!(
                    target: "containers.runtime",
                    session = %self.id,
                    "removed sandbox container; it will be recreated on start"
                );
                Ok(())
            }
            crate::containers::Teardown::AlreadyGone => Ok(()),
            crate::containers::Teardown::Failed(e) => anyhow::bail!(
                "failed to remove sandbox container {}; remove it before restarting, or the \
                 restart reuses it: {e}",
                container.name
            ),
        }
    }

    /// Refuse a new launch before reserving it or altering the outgoing runtime.
    pub fn check_resume_attempt(&self, policy: ResumeAttemptPolicy) -> Result<()> {
        self.current_target_selects_fresh(policy).map(|_| ())
    }

    /// Check the kept conversation before the daemon retires its Structured worker.
    pub fn check_kept_terminal_resume(
        &self,
        native_store: &ExecutionBinding,
        policy: ResumeAttemptPolicy,
    ) -> Result<()> {
        let Some(sid) = self
            .acp_session_id
            .as_deref()
            .filter(|sid| self.resume_probe_failed_sid.as_deref() == Some(*sid))
        else {
            return Ok(());
        };
        let target = self.terminal_keep_context_state(Some(native_store))?;
        self.resume_policy_selects_fresh(
            sid,
            target.resume_binding.as_ref(),
            &target.intent,
            policy,
        )
        .map(|_| ())
    }

    pub(super) fn apply_resume_policy(&mut self, policy: ResumeAttemptPolicy) -> Result<()> {
        if self.current_target_selects_fresh(policy)? {
            self.force_fresh_next_launch = true;
        }
        Ok(())
    }

    fn current_target_selects_fresh(&self, policy: ResumeAttemptPolicy) -> Result<bool> {
        let Some((sid, binding, _)) = self.conversation_target() else {
            return Ok(false);
        };
        self.resume_policy_selects_fresh(sid, binding, &self.resume_intent, policy)
    }

    fn resume_policy_selects_fresh(
        &self,
        sid: &str,
        binding: Option<&ConversationBinding>,
        intent: &ResumeIntent,
        policy: ResumeAttemptPolicy,
    ) -> Result<bool> {
        let default = intent.is_default();
        let manual_terminal_start = matches!(
            policy,
            ResumeAttemptPolicy::HonorAutoResumeSetting
                | ResumeAttemptPolicy::ExplicitTerminalStart
        );
        let auto_resume_disabled = || {
            !crate::session::config::profile_config::resolve_config_or_warn(
                &self.effective_profile(),
            )
            .session
            .auto_resume_on_restart
        };
        if default
            && manual_terminal_start
            && (self.status_agent().is_some()
                || self.default_selector_agent().is_some()
                || self.supports_native_resume())
            && auto_resume_disabled()
        {
            return Ok(true);
        }

        // A pin reconstructed from capture is not a new assertion. The normal
        // launch preflight still has to attest any exact target that we admit.
        if self.resume_probe_failed_sid.as_deref() == Some(sid)
            && !((manual_terminal_start || policy == ResumeAttemptPolicy::ExplicitTerminalHandoff)
                && matches!(intent, ResumeIntent::Use(_))
                && binding.is_some_and(|binding| {
                    binding.session_id == sid
                        && binding.provenance == ConversationProvenance::Asserted
                        && binding.is_known()
                }))
        {
            let cause = if self.is_sandboxed() && self.resume_requires_transcript(binding) {
                ManagedResumeCause::PreviousProbeFailedInSandboxTranscript
            } else {
                ManagedResumeCause::PreviousProbeFailed
            };
            return Err(ManagedResumeRefused(cause).into());
        }
        if default && policy == ResumeAttemptPolicy::Automatic && auto_resume_disabled() {
            return Err(ManagedResumeRefused(ManagedResumeCause::AutomaticResumeDisabled).into());
        }
        Ok(false)
    }

    /// A confirmed fresh-pinned death permits cleanup, but never a resume-failure marker.
    fn probe_pinned_fresh_launch(
        &mut self,
        sid: &str,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
    ) -> Result<ProbeResult> {
        let result = self.probe_settle(
            storage,
            generation,
            probe,
            RESUME_PROBE_MAX,
            RESUME_PROBE_POLL,
        );
        if result != ProbeResult::Dead {
            return Ok(result);
        }
        let detail =
            Self::dead_pane_detail(probe.pane.as_ref().expect("confirmed probe has a pane"));
        let cleanup = self.remove_probed_pane(storage, generation, probe, None)?;
        if cleanup != ProbeResult::Dead {
            return Ok(cleanup);
        }
        self.capture_poller.clear();
        Err(PinnedLaunchExited {
            sid: sid.to_owned(),
            detail,
        }
        .into())
    }

    fn remove_probed_pane(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
        failed_sid: Option<&str>,
    ) -> Result<ProbeResult> {
        let pane = probe.pane.as_ref().expect("confirmed probe has a pane");
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        #[cfg(test)]
        let deadline = tests::probe_deadline(deadline);
        let state = match crate::tmux::utils::probe_owned_pane(&probe.tmux_session, pane, &deadline)
        {
            Ok(Some(crate::tmux::utils::OwnedPaneProbe {
                state:
                    state @ (crate::tmux::utils::PaneProbe::Dead
                    | crate::tmux::utils::PaneProbe::Missing),
                exclusive: true,
                ..
            })) => state,
            Ok(_) => {
                return Ok(ProbeResult::Indeterminate(
                    LaunchIndeterminateCause::OwnershipUnproven,
                ))
            }
            Err(error) => return Ok(self.indeterminate_probe(error)),
        };
        if let Err(cause) = self.fence_launch_probe(storage, generation, probe) {
            return Ok(ProbeResult::Indeterminate(cause));
        }
        if let Some(sid) = failed_sid {
            if let Err(error) =
                self.mark_resume_probe_failed(storage, sid, generation, &probe.expected)
            {
                return Ok(if error.is::<LifecycleReservationError>() {
                    ProbeResult::Indeterminate(LaunchIndeterminateCause::OwnershipUnproven)
                } else {
                    self.indeterminate_probe(error)
                });
            }
            if let Err(cause) = self.fence_launch_probe(storage, generation, probe) {
                return Ok(ProbeResult::Indeterminate(cause));
            }
        }
        if state == crate::tmux::utils::PaneProbe::Dead {
            if let Err(error) = crate::tmux::utils::remove_owned_dead_pane(pane) {
                return Ok(self.indeterminate_probe(error));
            }
        }
        self.release_scope()?;
        Ok(ProbeResult::Dead)
    }

    /// Last useful line from the exact dead pane, without terminal escapes.
    fn dead_pane_detail(pane: &LegacyToolObservation) -> String {
        let mut command = crate::tmux::tmux_query_command_for_socket(&pane.server.socket);
        command.args([
            "capture-pane",
            "-p",
            "-t",
            &pane.identity.pane_id,
            "-S",
            "-20",
        ]);
        crate::tmux::TmuxCommandDeadline::new()
            .run(&mut command)
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|output| {
                crate::tmux::utils::strip_ansi(&output)
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with("Pane is dead"))
                    .map(|line| format!(": {line}"))
            })
            .unwrap_or_default()
    }

    fn should_probe_pinned_fresh_launch(&self, sid: Option<&str>) -> bool {
        sid.is_some_and(is_valid_session_id) && self.supports_native_resume()
    }

    fn finish_resume_launch(
        &mut self,
        launch_outcome: LaunchSidOutcome,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
    ) -> Result<StartOutcome> {
        if probe.pane.is_none() {
            return Ok(StartOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::OwnershipUnproven,
            });
        }
        if let Err(cause) = self.fence_launch_probe(storage, generation, probe) {
            return Ok(StartOutcome::Indeterminate { cause });
        }
        let (attempted_sid, pinned_prior_sid) = match launch_outcome {
            LaunchSidOutcome::Existing { sid }
                if is_valid_session_id(&sid) && self.supports_native_resume() =>
            {
                (Some(sid), None)
            }
            LaunchSidOutcome::Fresh { pinned_prior_sid }
                if self.should_probe_pinned_fresh_launch(pinned_prior_sid.as_deref()) =>
            {
                (None, pinned_prior_sid)
            }
            _ => (None, None),
        };
        let Some(stale_sid) = attempted_sid else {
            if let Some(sid) = pinned_prior_sid {
                if let ProbeResult::Indeterminate(cause) =
                    self.probe_pinned_fresh_launch(&sid, storage, generation, probe)?
                {
                    return Ok(StartOutcome::Indeterminate { cause });
                }
            }
            return Ok(StartOutcome::Fresh);
        };

        match self.probe_settle(
            storage,
            generation,
            probe,
            RESUME_PROBE_MAX,
            RESUME_PROBE_POLL,
        ) {
            ProbeResult::Alive => {
                if self.resume_probe_failed_sid.as_deref() == Some(stale_sid.as_str()) {
                    if let Err(error) =
                        self.clear_recovered_resume_failure(storage, generation, probe, &stale_sid)
                    {
                        return Ok(StartOutcome::Indeterminate {
                            cause: self.probe_failure_cause(error),
                        });
                    }
                }
                return Ok(StartOutcome::Resumed);
            }
            ProbeResult::Indeterminate(cause) => return Ok(StartOutcome::Indeterminate { cause }),
            ProbeResult::Dead => {}
        }

        tracing::warn!(
            target: "session.store",
            "start: resume with sid {} for session {} observed dead pane; \
             revalidating ownership and death before failure settlement",
            stale_sid,
            self.id,
        );
        let cleanup = self.remove_probed_pane(storage, generation, probe, Some(&stale_sid))?;
        if let ProbeResult::Indeterminate(cause) = cleanup {
            return Ok(StartOutcome::Indeterminate { cause });
        }
        self.capture_poller.clear();
        self.status = Status::Error;
        self.record_terminal_error(
            ErrorEvidenceSource::TmuxObservation,
            RuntimeEvidence::PaneExited { exit_code: None },
        );
        self.last_error.set(format!(
            "resume failed for sid {}; preserved for explicit retry",
            stale_sid
        ));
        self.last_error_check = Some(std::time::Instant::now());
        Ok(StartOutcome::ResumeFailed { sid: stale_sid })
    }

    fn clear_recovered_resume_failure(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &LaunchProbe,
        sid: &str,
    ) -> Result<()> {
        self.resume_probe_failed_sid = storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.id)
                .filter(|row| {
                    row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
                        && probe.expected.matches_launch_observation(row)
                        && row.agent_session_id.as_deref() == Some(sid)
                })
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
            if row.resume_probe_failed_sid.as_deref() == Some(sid) {
                row.resume_probe_failed_sid = None;
            }
            Ok(row.resume_probe_failed_sid.clone())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::session::instance::launch_command::build_resume_flags;
    use crate::session::instance::test_helpers::seed_claude_transcript;
    use serial_test::serial;
    use tempfile::tempdir;
    #[test]
    #[serial]
    fn unpinned_fresh_refuses_a_lost_conversation_cas() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        let mut instance = Instance::new("fresh-cas-diverged", root.path().to_str().unwrap());
        instance.source_profile = "fresh-cas-diverged".into();
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let generation = instance
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
        let (_pane, observation) = observed_dead_resume_fixture(&instance);
        let probe = LaunchProbe {
            tmux_session: instance.tmux_session().unwrap().name().to_owned(),
            pane: Some(observation.into()),
            expected: instance.conversation_state(),
        };
        storage
            .update(|rows, _| {
                rows[0].agent_session_id = Some("11111111-2222-4333-8444-555555555555".into());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            instance
                .finish_resume_launch(
                    LaunchSidOutcome::Fresh {
                        pinned_prior_sid: None
                    },
                    &storage,
                    generation,
                    &probe,
                )
                .unwrap(),
            StartOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::OwnershipUnproven,
            }
        );
        let error = instance
            .commit_lifecycle_launch(&storage, generation, false, Some(&probe.expected))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<LaunchIndeterminateCause>(),
            Some(&LaunchIndeterminateCause::OwnershipUnproven)
        );
        assert_eq!(
            crate::tmux::test_helpers::pane_field(
                &probe.pane.as_ref().unwrap().identity.pane_id,
                "#{pane_dead}"
            ),
            "1"
        );
        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );
    }

    #[test]
    #[serial]
    fn managed_resume_refusal_preserves_the_live_pane_and_capture_generation() {
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, tmux_available, wait_for_pane_command, TmuxTestSession,
        };
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let _omp = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "omp",
            "#!/bin/sh\nexec sleep 60\n",
        );
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sid = "11111111-2222-4333-8444-555555555555";
        let mut inst = Instance::new("managed-resume-refusal", project.to_str().unwrap());
        inst.tool = "omp".into();
        inst.command = "omp".into();
        inst.source_profile = "managed-resume-refusal".into();
        inst.agent_session_id = Some(sid.into());
        inst.omp_capture_generation = Some("original-generation".into());
        let store = temp.path().join("store");
        std::fs::create_dir(&store).unwrap();
        inst.extra_args = format!("--session-dir {}", shell_escape(store.to_str().unwrap()));
        let transcript = store.join("original.jsonl");
        let header = |id: &str, cwd: &std::path::Path| {
            format!(
                "{}\n",
                serde_json::json!({"type": "session", "id": id, "cwd": cwd})
            )
        };
        std::fs::write(&transcript, header(sid, &project)).unwrap();
        let binding = inst
            .asserted_resume_binding(sid, Some(&transcript))
            .unwrap();
        inst.resolve_native_execution(Some((sid, Some(&binding), false)))
            .unwrap();
        let mut no_path = binding.clone();
        no_path.transcript_path = None;
        let mut missing_file = binding.clone();
        missing_file.transcript_path = Some(store.join("missing.jsonl"));
        let mut outside_store = binding.clone();
        let outside = temp.path().join("outside.jsonl");
        std::fs::write(&outside, header(sid, &project)).unwrap();
        outside_store.transcript_path = Some(outside);
        let mut wrong_sid = binding.clone();
        let other_sid = store.join("other-id.jsonl");
        std::fs::write(
            &other_sid,
            header("66666666-7777-4888-8999-aaaaaaaaaaaa", &project),
        )
        .unwrap();
        wrong_sid.transcript_path = Some(other_sid);
        let mut wrong_cwd = binding.clone();
        let other_cwd = store.join("other-cwd.jsonl");
        std::fs::write(&other_cwd, header(sid, temp.path())).unwrap();
        wrong_cwd.transcript_path = Some(other_cwd);
        let mut wrong_filesystem = binding.clone();
        wrong_filesystem.execution.as_mut().unwrap().filesystem = "other".into();
        use ManagedResumeCause::{ExecutionContextUnattested, OmpTranscriptBindingRequired};
        let cases = [
            (None, OmpTranscriptBindingRequired),
            (
                Some(ConversationBinding::unknown(sid)),
                OmpTranscriptBindingRequired,
            ),
            (Some(no_path), OmpTranscriptBindingRequired),
            (Some(missing_file), ExecutionContextUnattested),
            (Some(outside_store), ExecutionContextUnattested),
            (Some(wrong_sid), ExecutionContextUnattested),
            (Some(wrong_cwd), ExecutionContextUnattested),
            (Some(wrong_filesystem), ExecutionContextUnattested),
        ];
        let storage =
            crate::session::storage::Storage::new_unwatched(&inst.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "exec sleep 60"])
            .output()
            .unwrap()
            .status
            .success());
        let pane = only_pane_id(&name);
        wait_for_pane_command(&pane, "sleep");
        let process = pane_field(&pane, "#{pane_pid}");
        for (binding, expected) in cases {
            for intent in [ResumeIntent::Default, ResumeIntent::Use(sid.into())] {
                inst.resume_intent = intent.clone();
                inst.agent_session_binding = binding.clone();
                inst.resume_binding = binding.clone();
                let before = inst.conversation_state();
                let failed_probe = matches!(intent, ResumeIntent::Use(_));
                storage
                    .update(|rows, _| {
                        rows[0].resume_intent = intent.clone();
                        rows[0].agent_session_binding = binding.clone();
                        rows[0].resume_binding = binding.clone();
                        rows[0].resume_probe_failed_sid = failed_probe.then(|| sid.into());
                        Ok(())
                    })
                    .unwrap();
                let error = inst
                    .restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
                    .unwrap_err();
                let expected = if failed_probe {
                    ManagedResumeCause::PreviousProbeFailed
                } else {
                    expected
                };
                assert_eq!(
                    error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                    expected,
                    "{error:#}"
                );
                assert_eq!(only_pane_id(&name), pane);
                assert_eq!(pane_field(&pane, "#{pane_pid}"), process);
                assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
                assert_eq!(inst.conversation_state(), before);
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(stored.conversation_state(), before);
                assert_eq!(
                    stored.omp_capture_generation.as_deref(),
                    Some("original-generation")
                );
                assert_eq!(
                    stored.resume_probe_failed_sid.as_deref(),
                    failed_probe.then_some(sid)
                );
                assert!(stored.lifecycle_reservation.is_none());
                assert_eq!(
                    std::fs::read_to_string(&transcript).unwrap(),
                    header(sid, &project)
                );
            }
        }
    }

    #[test]
    fn stale_fresh_launch_flag_preserves_explicit_conversation() {
        let sid = "018f47a6-7b80-7cc3-98a2-37b5f486b2a1";
        let mut inst = Instance::new("resume", ".");
        for intent in [
            ResumeIntent::Use(sid.into()),
            ResumeIntent::Fork { from: sid.into() },
        ] {
            inst.resume_intent = intent.clone();
            inst.force_fresh_next_launch = true;
            inst.apply_fresh_launch_intent();
            assert_eq!(inst.resume_intent, intent);
            assert!(!inst.force_fresh_next_launch);
        }
    }

    #[test]
    #[serial]
    fn prime_host_restart_without_sid_preserves_pane_on_preflight_failure() {
        use crate::session::test_support::{
            install_agent_plugin, install_login_shell_path_command, isolate_app_dir_at,
        };
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, wait_for_pane_command, TmuxTestSession,
        };

        crate::tmux::test_helpers::require_tmux!();
        const PLUGIN: &str = "agent-of-empires.prime-agent";
        let temp = tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let _prime =
            install_login_shell_path_command(temp.path(), "prime-agent", "#!/bin/sh\nexit 1\n")
                .and_unset(&["PRIME_AGENT_CODING_AGENT_DIR"]);
        install_agent_plugin(
            PLUGIN,
            r#"
id = "agent-of-empires.prime-agent"
name = "Prime fixture"
version = "1.0.0"
api_version = 21
[[agent_integrations]]
tool = "prime-agent"
command = "prime-agent"
[agent_integrations.launch]
"#,
        );

        let mut inst = Instance::new("prime-restart-refusal", temp.path().to_str().unwrap());
        inst.tool = "prime-agent".into();
        inst.source_profile = "prime-restart-refusal".into();
        inst.capture_started_at = Some(std::time::SystemTime::now());
        inst.record_launch_declaration(Some(LaunchDeclaration {
            plugin: PLUGIN.into(),
            command: "prime-agent".into(),
        }));
        inst.extra_args = "--session-dir outside-store".into();
        let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();

        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "exec sleep 60"])
            .output()
            .unwrap()
            .status
            .success());
        let pane = only_pane_id(&name);
        wait_for_pane_command(&pane, "sleep");
        let pid = pane_field(&pane, "#{pane_pid}");

        for enabled in [true, false] {
            crate::session::update_config(|config| {
                config.plugins.get_mut(PLUGIN).unwrap().enabled = enabled;
            })
            .unwrap();
            crate::plugin::reload_registry();
            let error = inst
                .restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
                .unwrap_err();
            let error = format!("{error:#}");
            assert_eq!(error.contains("host Terminal takeover"), enabled, "{error}");
            assert!(
                error.contains("Prime session directory is outside the managed store"),
                "{error}"
            );
            assert_eq!(only_pane_id(&name), pane);
            assert_eq!(pane_field(&pane, "#{pane_pid}"), pid);
            assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
        }
    }

    /// A sandboxed resume is watched past the host's 2 s grace until its agent's screen reads
    /// idle. Each fake lives until the test ends it, so rows assert order, not timing: the
    /// sandboxed agent dies only once the probe has watched past the host's grace.
    #[test]
    #[serial]
    fn a_sandboxed_resume_is_watched_until_its_screen_reads_idle() {
        use ProbeResult::{Alive, Dead};

        if !crate::tmux::is_tmux_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        const LIVES: &str = "exec cat";
        const PROMPT: &str = "printf '%s\\n%s\\n%s\\n' ──────── '❯ ' ────────; exec cat";
        // (agent, script, sandboxed, end the agent once the probe is past the host grace, want, whether
        // the probe accepted an idle screen rather than waiting out its deadline, a pinned fresh launch)
        for (tool, script, sandboxed, end_past_grace, want, read_idle, pinned) in [
            ("claude", LIVES, true, true, Dead, false, false),
            ("claude", LIVES, false, false, Alive, false, false),
            ("claude", PROMPT, true, false, Alive, true, false),
            ("copilot", PROMPT, true, false, Alive, true, false),
            ("claude", LIVES, true, true, Dead, false, true),
        ] {
            READ_IDLE.with(|seen| seen.set(false));
            let mut inst = Instance::new("probe-idle", "/tmp");
            inst.tool = tool.to_string();
            if sandboxed {
                inst.sandbox_info = Some(crate::session::SandboxInfo {
                    provider: None,
                    enabled: true,
                    container_id: None,
                    image: "alpine".to_string(),
                    container_name: "probe-idle".to_string(),
                    extra_env: None,
                    custom_instruction: None,
                    before_start_env: Vec::new(),
                    before_start_hook_env: Vec::new(),
                    container_workdir: None,
                    workspace_root_identity: None,
                });
            }
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            inst.source_profile = "default".into();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let generation = inst
                .acquire_lifecycle_reservation(
                    &storage,
                    LifecycleOperation::Launch,
                    Some(Status::Starting),
                )
                .unwrap();
            let pane = crate::tmux::Session::from_name(&name)
                .create_with_size_env_and_container_env(
                    "/tmp",
                    Some(script),
                    Some((80, 24)),
                    "default",
                    &[],
                    &[],
                    None,
                )
                .unwrap()
                .expect("capture the launched pane");
            let probe = LaunchProbe {
                tmux_session: name,
                pane: Some(pane.into()),
                expected: inst.conversation_state(),
            };
            let ended = std::rc::Rc::new(std::cell::Cell::new(false));
            if end_past_grace {
                let ended = ended.clone();
                let observer: PostShellCallback = Box::new(move |session| {
                    // EOF on the tty ends `cat`, so the pane dies.
                    assert!(crate::tmux::tmux_command()
                        .args(["send-keys", "-t", session.name(), "C-d"])
                        .status()
                        .unwrap()
                        .success());
                    ended.set(true);
                });
                PAST_GRACE_OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
            }
            let probed = if pinned {
                match inst.probe_pinned_fresh_launch(
                    "11111111-2222-3333-8444-555555555555",
                    &storage,
                    generation,
                    &probe,
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        assert!(error.is::<PinnedLaunchExited>(), "{error:#}");
                        assert!(
                            error.to_string().contains("exited immediately"),
                            "{error:#}"
                        );
                        ProbeResult::Dead
                    }
                }
            } else {
                inst.probe_settle(
                    &storage,
                    generation,
                    &probe,
                    RESUME_PROBE_MAX,
                    RESUME_PROBE_POLL,
                )
            };
            assert_eq!(
                probed, want,
                "{tool}: {script} sandboxed={sandboxed} pinned={pinned}"
            );
            assert_eq!(
                ended.get(),
                end_past_grace,
                "{tool}: {script} sandboxed={sandboxed}"
            );
            assert_eq!(
                READ_IDLE.with(std::cell::Cell::get),
                read_idle,
                "{tool}: {script} sandboxed={sandboxed}: idle accepted"
            );
            PAST_GRACE_OBSERVER.with(|slot| slot.borrow_mut().take());
        }
    }

    type PostShellCallback = Box<dyn FnOnce(&crate::tmux::Session)>;
    thread_local! {
        static POST_SHELL_OBSERVER: std::cell::RefCell<Option<PostShellCallback>> = const { std::cell::RefCell::new(None) };
        static PAST_GRACE_OBSERVER: std::cell::RefCell<Option<PostShellCallback>> = const { std::cell::RefCell::new(None) };
        static READ_IDLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn container_probe_read_idle() {
        READ_IDLE.with(|seen| seen.set(true));
    }

    pub(super) fn container_probe_past_host_grace(session: &crate::tmux::Session) {
        let observer = PAST_GRACE_OBSERVER.with(|slot| slot.borrow_mut().take());
        if let Some(observer) = observer {
            observer(session);
        }
    }

    thread_local! {
        static PROBE_COMMANDS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
        static PROBE_MAX: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn probe_deadline(
        default: crate::tmux::TmuxCommandDeadline,
    ) -> crate::tmux::TmuxCommandDeadline {
        PROBE_COMMANDS.with(|commands| {
            commands.get().map_or(
                default,
                crate::tmux::TmuxCommandDeadline::expiring_after_commands,
            )
        })
    }

    pub(super) fn probe_max(default: std::time::Duration) -> std::time::Duration {
        PROBE_MAX.with(|max| max.get().unwrap_or(default))
    }

    struct ProbeSettings;
    impl ProbeSettings {
        fn install(commands: Option<i64>, max: Option<std::time::Duration>) -> Self {
            PROBE_COMMANDS.with(|slot| slot.set(commands));
            PROBE_MAX.with(|slot| slot.set(max));
            Self
        }
    }
    impl Drop for ProbeSettings {
        fn drop(&mut self) {
            PROBE_COMMANDS.with(|slot| slot.set(None));
            PROBE_MAX.with(|slot| slot.set(None));
        }
    }

    pub(super) fn post_shell_observed(session: &crate::tmux::Session) {
        let observer = POST_SHELL_OBSERVER.with(|slot| slot.borrow_mut().take());
        if let Some(observer) = observer {
            observer(session);
        }
    }

    struct PostShellObserver;
    impl Drop for PostShellObserver {
        fn drop(&mut self) {
            POST_SHELL_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn public_ensure_refuses_unknown_observation_after_a_real_launch() {
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};
        use crate::tmux::test_helpers::{only_pane_id, pane_field};
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt;
        use std::rc::Rc;

        crate::tmux::test_helpers::require_tmux!();
        let real_tmux = which::which("tmux").unwrap();
        for dead in [false, true] {
            let root = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let _env = isolate_resume_environment(root.path());
            let agent_pid_file = root.path().join("actual-host-agent.pid");
            let _agent = install_fake_claude(root.path(), &format!(
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$$\" > {}\nexec sleep 60\n",
                crate::session::environment::shell_escape_script_word(&agent_pid_file.to_string_lossy()),
            ));
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.agent_hooks = false;
                config.session.smart_rename = false;
            })
            .unwrap();
            let mut instance = Instance::new("post-launch-unknown", root.path().to_str().unwrap());
            instance.tool = "claude".into();
            instance.command = "claude".into();
            instance.source_profile = "post-launch-unknown".into();
            let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let name = instance.tmux_session().unwrap().name().to_owned();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
            let _corpse = dead.then(|| observed_dead_resume_fixture(&instance));
            let blocked = root.path().join("post-finalization-query-failure");
            let bin = root.path().join("tmux-bin");
            std::fs::create_dir(&bin).unwrap();
            let shim = bin.join("tmux");
            let quote = crate::session::environment::shell_escape_script_word;
            std::fs::write(&shim, format!(
                "#!/bin/sh\nif [ -e {} ]; then\nfor arg do\ncase \"$arg\" in display-message|list-panes|list-sessions|has-session) printf '%s\\n' 'post-finalization tmux unavailable' >&2; exit 1;; esac\ndone\nfi\nexec {} \"$@\"\n",
                quote(&blocked.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
            )).unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _path = crate::session::test_support::path_prepended(&bin);
            let seen = Rc::new(RefCell::new(None));
            let observed = seen.clone();
            let cache = Rc::new(RefCell::new(None));
            let forced = cache.clone();
            let block_after_finalize = blocked.clone();
            let launched_name = name.clone();
            let _finalize = FinalizeObserver::install(instance.id.clone(), move |_, phase| {
                if !matches!(phase, FinalizePhase::After) {
                    return;
                }
                assert!(
                    observed.borrow().is_none(),
                    "one actual launch, not a replay"
                );
                let pane = only_pane_id(&launched_name);
                crate::tmux::test_helpers::wait_for_pane_agent_command(
                    &pane,
                    &agent_pid_file,
                    "sleep",
                );
                assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
                let pid = pane_field(&pane, "#{pane_pid}").parse::<u32>().unwrap();
                let birth = crate::process::process_birth_identity(pid)
                    .unwrap()
                    .expect("the finalized birth must be physically live");
                *observed.borrow_mut() = Some((pane, pid, birth));
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_present(&[&launched_name]);
                *forced.borrow_mut() = Some(guard);
                std::fs::write(&block_after_finalize, b"after actual launch finalization").unwrap();
            });
            let outcome = instance.ensure_pane_ready();
            std::fs::remove_file(&blocked).expect("post-finalization observation boundary reached");
            drop(cache.borrow_mut().take());
            let (pane, pid, birth) = seen.borrow_mut().take().expect("real birth observed");
            assert_eq!(
                only_pane_id(&name),
                pane,
                "no cleanup or replay after observation loss"
            );
            assert_eq!(
                crate::process::process_birth_identity(pid).unwrap(),
                Some(birth)
            );
            assert!(
                matches!(
                    outcome,
                    Ok(crate::session::EnsureReadyOutcome::Indeterminate {
                        cause: LaunchIndeterminateCause::ObservationFailed
                    })
                ),
                "cached presence cannot authorize a newly launched pane after observation fails \
                 (dead={dead}): {outcome:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn an_initial_launch_reload_immediately_before_terminal_birth_starts_nothing() {
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};

        crate::tmux::test_helpers::require_tmux!();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        let marker = root.path().join("agent-started");
        let _agent = install_fake_claude(
            root.path(),
            &format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\ntouch {}\nexec sleep 60\n",
            crate::session::environment::shell_escape_script_word(&marker.to_string_lossy()),
        ),
        );
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let mut instance = Instance::new("initial-terminal-birth", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        let (identity, plugins) = crate::plugin::registry_snapshot();
        instance.bind_initial_plugins(plugins);
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let accepted = crate::session::initial_launch::Acceptance {
            daemon_epoch: "terminal-daemon".into(),
            registry: identity,
        };
        crate::session::initial_launch::record(
            &instance.id,
            instance.lifecycle_generation,
            &accepted,
        )
        .unwrap();
        let pending = crate::session::initial_launch::pending(&instance.id).unwrap();
        let pending = pending.map(|mut admission| {
            admission.generation += 1;
            admission
        });
        let reached = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = reached.clone();
        let _observer = FinalizeObserver::install(instance.id.clone(), move |_, phase| {
            if matches!(phase, FinalizePhase::BeforeBirth) {
                assert!(!observed.replace(true), "the refused birth must not retry");
                crate::plugin::reload_registry();
            }
        });
        let session = instance.tmux_session().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
        let result = instance.orchestrate_resume_launch_in(
            &storage,
            None,
            true,
            ResumeLaunchOptions {
                resume_policy: ResumeAttemptPolicy::Allow,
                restart: false,
                discard_sandbox_container: false,
                conversation_carry: None,
            },
        );
        let error = result.unwrap_err();
        assert!(
            reached.get(),
            "terminal setup must reach the native spawn callback"
        );
        assert!(
            error.is::<crate::session::initial_launch::Refused>(),
            "{error:#}"
        );
        assert!(
            !session.exists(),
            "the accepted native command was never dispatched"
        );
        assert!(!marker.exists());
        assert_eq!(
            crate::session::initial_launch::pending(&instance.id).unwrap(),
            pending
        );
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.status, Status::Stopped);
        assert!(stored.lifecycle_reservation.is_none());
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn a_proven_terminal_birth_survives_failed_first_start_approval_cleanup() {
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};
        use std::os::unix::fs::PermissionsExt;

        crate::tmux::test_helpers::require_tmux!();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        let _agent = install_fake_claude(
            root.path(),
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nexec sleep 60\n",
        );
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let mut instance = Instance::new("initial-terminal-cleanup", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        let (identity, plugins) = crate::plugin::registry_snapshot();
        instance.bind_initial_plugins(plugins);
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let generation = instance.lifecycle_generation + 1;
        crate::session::initial_launch::record(
            &instance.id,
            instance.lifecycle_generation,
            &crate::session::initial_launch::Acceptance {
                daemon_epoch: "terminal-daemon".into(),
                registry: identity,
            },
        )
        .unwrap();
        let pending = crate::session::initial_launch::pending(&instance.id).unwrap();
        let pending = pending.map(|mut admission| {
            admission.generation += 1;
            admission
        });
        let journal = crate::session::get_app_dir()
            .unwrap()
            .join("initial-launch-admissions.json");
        let reached = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = reached.clone();
        let _observer = FinalizeObserver::install(instance.id.clone(), move |_, phase| {
            if matches!(phase, FinalizePhase::Before) {
                assert!(!observed.replace(true), "only one accepted physical birth");
                std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o400)).unwrap();
            }
        });
        let session = instance.tmux_session().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
        let outcome = instance
            .orchestrate_resume_launch_in(
                &storage,
                None,
                true,
                ResumeLaunchOptions {
                    resume_policy: ResumeAttemptPolicy::Allow,
                    restart: false,
                    discard_sandbox_container: false,
                    conversation_carry: None,
                },
            )
            .expect("cleanup failure must not report a live accepted agent as unstarted");
        assert!(
            reached.get(),
            "the physical receipt preceded failed cleanup"
        );
        assert!(matches!(outcome, StartOutcome::Fresh));
        assert!(session.exists());
        assert!(!session.is_pane_dead());
        assert_eq!(
            crate::session::initial_launch::pending(&instance.id).unwrap(),
            pending
        );
        let stored = storage.load().unwrap().remove(0);
        assert_ne!(stored.status, Status::Stopped);
        assert_ne!(stored.status, Status::Error);
        assert!(stored.lifecycle_reservation.is_none());
        crate::plugin::reload_registry();
        assert!(
            crate::session::initial_launch::check(&instance.id, generation, None)
                .unwrap_err()
                .is::<crate::session::initial_launch::Refused>()
        );
        assert!(
            session.exists(),
            "a retained future-birth gate does not stop accepted A"
        );
    }

    fn isolate_resume_environment(
        root: &std::path::Path,
    ) -> crate::session::test_support::EnvGuard {
        let roots = vec![
            ("HOME", root.to_path_buf()),
            ("XDG_CONFIG_HOME", root.join(".config")),
            ("CLAUDE_CONFIG_DIR", root.join(".claude")),
        ];
        let guard = crate::session::test_support::EnvGuard::set(&roots);
        crate::session::test_support::initialize_first_start_approvals();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        guard
    }

    fn install_fake_claude(
        root: &std::path::Path,
        script: &str,
    ) -> crate::session::test_support::EnvGuard {
        crate::session::test_support::install_login_shell_path_command(root, "claude", script)
    }

    /// Swaps a launched `claude` session to `b`, whose store is named by its own command or,
    /// with `redirect`, only by a `before_session` hook added since. Returns which of that store
    /// and `~/.claude` got hooks, and whether the publisher counts.
    fn hooks_after_account_restart(redirect: bool) -> [bool; 3] {
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let [default, incoming] = [".claude", "incoming"].map(|name| temp.path().join(name));
        let app = crate::session::get_app_dir().unwrap();
        std::fs::write(
            app.join("config.toml"),
            "[session.agent_detect_as]\nb = \"claude\"\n",
        )
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);
        let _claude = install_fake_claude(temp.path(), "#!/bin/sh\nexec sleep 60\n");
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut instance = Instance::new("carry-hooks", project.to_str().unwrap());
        instance.source_profile = profile.clone();
        instance.tool = "claude".into();
        instance.command = "claude".into();
        let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
        super::super::test_helpers::seed_disk_for_sidecar_test(&profile, &instance);
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        instance
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        let sid = instance.agent_session_id.clone().unwrap();
        super::super::test_helpers::write_reserved_claude_transcript(&instance, &sid);
        std::fs::remove_file(default.join("settings.json")).unwrap();
        if redirect {
            let hook = format!("echo CLAUDE_CONFIG_DIR={}", incoming.display());
            let config = format!("[session.agent_detect_as]\nb = \"claude\"\n[host_hooks]\nbefore_session = [\"{hook}\"]\n");
            std::fs::write(app.join("config.toml"), config).unwrap();
        }
        let crate::session::conversation_carry::ToolSwap::KeepConversation(carry) =
            crate::session::conversation_carry::classify(&instance, &profile, "b")
        else {
            panic!("the swap parks");
        };
        storage
            .update(|rows, _| {
                rows[0].swap_account("b");
                if !redirect {
                    rows[0].command = format!("CLAUDE_CONFIG_DIR={} claude", incoming.display());
                }
                Ok(())
            })
            .unwrap();
        let outcome = instance.restart_discarding_sandbox_container(None, true, false, carry);
        instance.stop_and_flush_poller();
        instance.kill_clean_in(&storage).unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        let [incoming, default] =
            [incoming, default].map(|store| store.join("settings.json").exists());
        [incoming, default, instance.identity_publisher_launched]
    }

    #[test]
    #[serial]
    fn account_restart_installs_hooks_only_where_the_approval_check_can_follow() {
        assert_eq!(
            hooks_after_account_restart(false),
            [true, false, true],
            "hooks landed in the environment path"
        );
        assert_eq!(
            hooks_after_account_restart(true),
            [false, false, false],
            "a before_session redirect was never disclosed"
        );
    }

    #[test]
    #[serial]
    fn account_restart_consumes_persisted_selected_store() {
        const SID: &str = "11111111-2222-3333-4444-555555555555";
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let app = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("config.toml"),
            "[session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\n[session.agent_config_dir]\na = \"~/source\"\nb = \"~/destination\"\n").unwrap();
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let relative = std::path::Path::new("projects")
            .join(crate::session::capture::encode_claude_project_path(
                &project.canonicalize().unwrap().to_string_lossy(),
            ))
            .join(format!("{SID}.jsonl"));
        for (root, content, seconds) in [
            ("source", "unselected\n", 200),
            ("destination", "selected\n", 100),
        ] {
            let path = temp.path().join(root).join(&relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new().set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                    ),
                )
                .unwrap();
        }
        let record = temp.path().join("launched");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" \"$@\" > {}\nexec sleep 60\n",
            shell_escape(&record.to_string_lossy()),
        );
        let _claude = install_fake_claude(temp.path(), &script);
        let destination = temp.path().join("destination");
        let mut instance = Instance::new("carry-runtime", project.to_str().unwrap());
        instance.source_profile = profile.clone();
        instance.tool = "a".into();
        instance.command = "claude".into();
        instance.detect_as = "claude".into();
        let binding = instance
            .asserted_resume_binding(SID, Some(&destination))
            .unwrap();
        instance.set_agent_conversation(Some(SID.into()), Some(binding), None);
        let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        instance
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        std::fs::remove_file(&record).unwrap();
        let crate::session::conversation_carry::ToolSwap::KeepConversation(Some(carry)) =
            crate::session::conversation_carry::classify(&instance, &profile, "b")
        else {
            panic!("expected account carry");
        };
        storage
            .update(|rows, _| {
                rows.iter_mut()
                    .find(|row| row.id == instance.id)
                    .unwrap()
                    .swap_account("b");
                Ok(())
            })
            .unwrap();
        let outcome = instance.restart_discarding_sandbox_container(None, true, false, Some(carry));
        instance.stop_and_flush_poller();
        let observed = std::fs::read_to_string(&record).unwrap();
        instance.kill_clean_in(&storage).unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        // Line 0 is the launched CLAUDE_CONFIG_DIR; the remaining lines are
        // the argv.
        let recorded_store = observed.lines().next().unwrap_or_default().to_string();
        assert_eq!(
            crate::session::capture::canonicalize_allowing_missing_leaf(std::path::Path::new(
                &recorded_store
            ),)
            .unwrap_or_else(|| {
                crate::git::template::lexical_normalize(std::path::Path::new(&recorded_store))
            }),
            crate::session::capture::canonicalize_allowing_missing_leaf(&destination).unwrap(),
            "the launch must receive the asserted store"
        );
        let args: Vec<_> = observed.lines().skip(1).collect();
        assert!(
            args.windows(2).any(|pair| pair == ["--resume", SID]),
            "{args:?}"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join(relative)).unwrap(),
            "selected\n"
        );
        let rows = storage.load().unwrap();
        let row = rows.iter().find(|row| row.id == instance.id).unwrap();
        assert_eq!(row.tool, "b");
        assert_eq!(
            row.agent_session_binding
                .as_ref()
                .unwrap()
                .execution
                .as_ref()
                .unwrap()
                .stores,
            vec![destination.canonicalize().unwrap()]
        );
    }

    #[test]
    fn resume_and_capture_capabilities_control_each_path() {
        let sid = "11111111-1111-1111-1111-111111111111";
        let cases = [
            ("cursor", true, true),
            ("qwen", false, false),
            ("kiro", false, false),
            ("copilot", true, false),
            ("vibe", true, false),
            ("claude", true, true),
            ("opencode", true, false),
        ];

        for (tool, resume_supported, poller_supported) in cases {
            let mut inst = Instance::new("resume-contract", "/tmp/test");
            inst.tool = tool.to_string();
            inst.agent_session_id = Some(sid.to_string());
            inst.resume_intent = ResumeIntent::Use(sid.to_string());

            assert_eq!(
                inst.supports_native_resume(),
                resume_supported,
                "{tool}: resume-probe decision"
            );
            assert_eq!(
                inst.supports_session_poller(),
                poller_supported,
                "{tool}: poller capability"
            );
            assert_eq!(
                crate::session::recovery::is_recovery_candidate(&inst),
                resume_supported,
                "{tool}: startup recovery eligibility"
            );

            let mut command = crate::agents::get_agent(tool)
                .unwrap()
                .launch_base_command();
            let base_command = command.clone();
            let resumed = inst.apply_session_flags(
                &mut command,
                inst.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.resolved_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref(),
                ),
                &mut inst.conversation_state(),
            );
            if resume_supported {
                assert!(resumed.unwrap(), "{tool}: launch resume decision");
                assert_ne!(command, base_command, "{tool}: resume selector missing");
            } else {
                assert!(
                    resumed.is_err(),
                    "{tool}: an explicit unsupported resume must fail"
                );
                assert_eq!(command, base_command, "{tool}: rejected command changed");
            }
            assert_eq!(
                build_resume_flags(crate::agents::get_agent(tool), sid, true).is_empty(),
                !resume_supported,
                "{tool}: direct resume flags"
            );
        }
    }

    #[test]
    #[serial]
    fn resume_fallback_marks_failed_and_preserves_sid_instead_of_launching_fresh() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // (sid, fake agent): one dies on any launch; one would live, but only without the stale
        // sid, and the fallback must still not launch fresh.
        for (stale_sid, script) in [
            ("11111111-1111-1111-1111-111111111111", "exit 1\n"),
            (
                "22222222-2222-2222-2222-222222222222",
                "case \"$*\" in *22222222-2222-2222-2222-222222222222*) exit 1 ;; esac\nexec /bin/sleep 30\n",
            ),
        ] {
            let temp = tempdir().unwrap();
            let project_dir = temp.path().join("project");
            std::fs::create_dir_all(&project_dir).unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
            let _env = isolate_resume_environment(temp.path());
            let storage = crate::session::storage::Storage::new_unwatched("fb-test").unwrap();
            let config =
                crate::session::config::profile_config::get_profile_config_path("fb-test").unwrap();
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(config, "[session]\nauto_resume_on_restart = true\n").unwrap();

            let mut inst = Instance::new("fallback_test", project_dir.to_str().unwrap());
            inst.tool = "claude".to_string();
            inst.source_profile = "fb-test".to_string();
            let transcript = temp
                .path()
                .join(".claude/projects")
                .join(crate::session::capture::encode_claude_project_path(
                    &project_dir.canonicalize().unwrap().to_string_lossy(),
                ))
                .join(format!("{stale_sid}.jsonl"));
            let calls = temp.path().join("native-calls");
            let loaded = temp.path().join("native-history");
            let script = format!(
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> {}\n/bin/cat {} >> {}\n{script}",
                shell_escape(calls.to_str().unwrap()),
                shell_escape(transcript.to_str().unwrap()),
                shell_escape(loaded.to_str().unwrap()),
            );
            let _fake_claude = install_fake_claude(temp.path(), &script);
            inst.command = "claude".to_string();
            inst.agent_session_id = Some(stale_sid.to_string());
            inst.status = Status::Idle;
            // Real prior conversation on disk so acquire takes the --resume path.
            seed_claude_transcript(&mut inst, stale_sid);

            let xs = vec![inst.clone()];
            storage
                .update(|i, g| {
                    *i = xs.to_vec();
                    *g = crate::session::GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                    Ok(())
                })
                .unwrap();

            let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            _ = crate::tmux::tmux_command()
                .args(["kill-session", "-t", &tmux_name])
                .output();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name);
            let outcome = inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow);

            assert_eq!(
                outcome.unwrap(),
                StartOutcome::ResumeFailed {
                    sid: stale_sid.to_string(),
                }
            );
            assert_eq!(inst.agent_session_id.as_deref(), Some(stale_sid));
            assert_eq!(inst.resume_probe_failed_sid.as_deref(), Some(stale_sid));
            assert_eq!(inst.status, Status::Error);
            assert_eq!(
                inst.last_error.as_deref(),
                Some(
                    format!("resume failed for sid {stale_sid}; preserved for explicit retry")
                        .as_str()
                )
            );
            assert!(inst.last_error_check.is_some());
            let before = storage.load().unwrap().remove(0);
            assert_eq!(before.agent_session_id.as_deref(), Some(stale_sid));
            assert_eq!(before.resume_probe_failed_sid.as_deref(), Some(stale_sid));
            let invoked = wait_for_native_args(&calls);
            assert!(
                invoked.contains(&format!("--resume {stale_sid}")),
                "{invoked}"
            );
            let history = std::fs::read(&transcript).unwrap();
            assert_eq!(std::fs::read(&loaded).unwrap(), history);

            for policy in [
                ResumeAttemptPolicy::Allow,
                ResumeAttemptPolicy::Automatic,
                ResumeAttemptPolicy::ExplicitTerminalStart,
                ResumeAttemptPolicy::HonorAutoResumeSetting,
            ] {
                let error = inst
                    .start_with_resume_fallback(None, true, policy)
                    .unwrap_err();
                assert_eq!(
                    error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                    ManagedResumeCause::PreviousProbeFailed
                );
            }
            let Err(EnsureReadyError::Tmux(error)) = inst.ensure_pane_ready() else {
                panic!("send readiness must refuse the failed target");
            };
            assert_eq!(
                error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                ManagedResumeCause::PreviousProbeFailed
            );
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.conversation_state(), before.conversation_state());
            assert_eq!(stored.lifecycle_generation, before.lifecycle_generation);
            assert!(stored.lifecycle_reservation.is_none());
            assert_eq!(stored.resume_probe_failed_sid, before.resume_probe_failed_sid);
            assert_eq!(stored.last_error, before.last_error);
            assert_eq!(std::fs::read_to_string(&calls).unwrap(), invoked);
            assert_eq!(std::fs::read(&transcript).unwrap(), history);
            assert_eq!(std::fs::read(&loaded).unwrap(), history);
            assert!(!inst.tmux_session().unwrap().exists_live());
        }
    }

    #[test]
    fn failed_probe_guidance_does_not_offer_rebinding_a_sandbox_transcript() {
        let sid = "44444444-4444-4444-8444-444444444444";
        for tool in ["pi", "omp"] {
            let mut row = Instance::new("failed-probe-guidance", "/tmp");
            row.tool = tool.into();
            row.command = tool.into();
            row.agent_session_id = Some(sid.into());
            row.resume_probe_failed_sid = Some(sid.into());
            for sandboxed in [false, true] {
                row.sandbox_info = sandboxed.then(|| {
                    super::super::test_helpers::test_sandbox("failed-probe-guidance", None)
                });
                let refusal = row
                    .check_resume_attempt(ResumeAttemptPolicy::Allow)
                    .unwrap_err();
                let cause = refusal.downcast_ref::<ManagedResumeRefused>().unwrap().0;
                let guidance = cause.message();
                assert!(
                    guidance.contains("set-session-id <session> \"\""),
                    "{guidance}"
                );
                assert_eq!(
                    guidance.contains("set-session-id <session> <native-id>"),
                    !sandboxed
                );
            }
        }
    }

    #[test]
    #[serial]
    fn restart_policy_honors_opt_out_and_prior_probe_failure() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let sid = "44444444-4444-4444-4444-444444444444";
        let calls = temp.path().join("native-calls");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> {}\ncase \"$*\" in *{sid}*) exit 1 ;; esac\nexec /bin/sleep 30\n",
            shell_escape(calls.to_str().unwrap()),
        );
        let _claude = install_fake_claude(temp.path(), &script);
        use ManagedResumeCause::{AutomaticResumeDisabled, PreviousProbeFailed};
        use ResumeAttemptPolicy::{
            Allow, Automatic, ExplicitTerminalStart, HonorAutoResumeSetting,
        };
        for (index, (policy, auto_resume, failed_probe, direct, expected)) in [
            (
                HonorAutoResumeSetting,
                false,
                false,
                false,
                Ok(StartOutcome::Fresh),
            ),
            (
                ExplicitTerminalStart,
                false,
                true,
                false,
                Ok(StartOutcome::Fresh),
            ),
            (
                Allow,
                false,
                false,
                false,
                Ok(StartOutcome::ResumeFailed { sid: sid.into() }),
            ),
            (Allow, false, true, false, Err(PreviousProbeFailed)),
            (Automatic, false, false, false, Err(AutomaticResumeDisabled)),
            (Automatic, false, true, false, Err(PreviousProbeFailed)),
            (
                ExplicitTerminalStart,
                true,
                true,
                true,
                Err(PreviousProbeFailed),
            ),
            (
                ExplicitTerminalStart,
                false,
                true,
                true,
                Ok(StartOutcome::Fresh),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&calls, "").unwrap();
            let profile = format!("restart-policy-{index}");
            let project = temp.path().join(&profile);
            std::fs::create_dir_all(&project).unwrap();
            let config =
                crate::session::config::profile_config::get_profile_config_path(&profile).unwrap();
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(
                config,
                format!("[session]\nauto_resume_on_restart = {auto_resume}\n"),
            )
            .unwrap();
            let mut inst = Instance::new("policy", project.to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = "claude".into();
            inst.command = "claude".into();
            seed_claude_transcript(&mut inst, sid);
            inst.resume_probe_failed_sid = failed_probe.then(|| sid.into());
            let before = inst.conversation_state();
            let generation = inst.lifecycle_generation;
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
            let result = if direct {
                inst.start_with_size_opts(None, true).map(|outcome| {
                    assert!(matches!(outcome, LaunchSidOutcome::Fresh { .. }));
                    StartOutcome::Fresh
                })
            } else {
                inst.start_with_resume_fallback(None, true, policy)
            };
            let stored = storage.load().unwrap().remove(0);
            match expected {
                Err(cause) => {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                        cause,
                        "case {index}: {error:#}"
                    );
                    assert_eq!(stored.conversation_state(), before);
                    assert_eq!(stored.lifecycle_generation, generation);
                    assert!(stored.lifecycle_reservation.is_none());
                    assert!(std::fs::read(&calls).unwrap().is_empty());
                    assert!(!inst.tmux_session().unwrap().exists_live());
                }
                Ok(expected) => {
                    assert_eq!(result.unwrap(), expected, "case {index}");
                    let invoked = wait_for_native_args(&calls);
                    if expected == StartOutcome::Fresh {
                        assert!(!invoked.contains(sid), "{invoked}");
                        assert_ne!(stored.agent_session_id.as_deref(), Some(sid));
                        assert_eq!(stored.resume_probe_failed_sid, None);
                        assert!(stored.is_capture_excluded(
                            sid,
                            before
                                .binding
                                .as_ref()
                                .and_then(|binding| binding.execution.as_ref())
                        ));
                    } else {
                        assert!(invoked.contains(&format!("--resume {sid}")), "{invoked}");
                        assert_eq!(stored.agent_session_id.as_deref(), Some(sid));
                        assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(sid));
                    }
                }
            }
            inst.kill_clean_in(&storage).unwrap();
        }
    }

    fn wait_for_native_args(calls: &std::path::Path) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let invoked = std::fs::read_to_string(calls).unwrap_or_default();
            if invoked.ends_with('\n') {
                return invoked;
            }
            assert!(std::time::Instant::now() < deadline, "Native did not start");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    #[serial]
    fn asserted_retry_clears_failed_marker_only_after_exact_pane_is_ready() {
        crate::tmux::test_helpers::require_tmux!();
        for ready in [false, true] {
            let temp = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
            let _env = isolate_resume_environment(temp.path());
            let sid = "44444444-4444-4444-8444-444444444444";
            let calls = temp.path().join("native-calls");
            let script = format!(
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> {}\nexec /bin/sleep 60\n",
                shell_escape(calls.to_str().unwrap()),
            );
            let _claude = install_fake_claude(temp.path(), &script);
            let mut inst = Instance::new("asserted-retry", temp.path().to_str().unwrap());
            inst.source_profile = "asserted-retry".into();
            inst.tool = "claude".into();
            inst.command = "claude".into();
            seed_claude_transcript(&mut inst, sid);
            inst.resume_intent = ResumeIntent::Use(sid.into());
            inst.resume_binding.clone_from(&inst.agent_session_binding);
            inst.resume_probe_failed_sid = Some(sid.into());
            let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let name = inst.tmux_session().unwrap().name().to_owned();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
            let profile = inst.source_profile.clone();
            let _finalize = super::super::start::test_support::FinalizeObserver::install(
                inst.id.clone(),
                move |_, phase| {
                    if matches!(
                        phase,
                        super::super::start::test_support::FinalizePhase::After
                    ) {
                        let row = crate::session::Storage::new_unwatched(&profile)
                            .unwrap()
                            .load()
                            .unwrap()
                            .remove(0);
                        assert_eq!(row.resume_probe_failed_sid.as_deref(), Some(sid));
                    }
                },
            );
            let _probe = (!ready).then(|| ProbeSettings::install(Some(0), None));
            let outcome = inst
                .start_with_resume_fallback(None, true, ResumeAttemptPolicy::ExplicitTerminalStart)
                .unwrap();
            let invoked = wait_for_native_args(&calls);
            assert!(invoked.contains(&format!("--resume {sid}")), "{invoked}");
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.agent_session_id.as_deref(), Some(sid));
            assert_eq!(
                stored.resume_probe_failed_sid.as_deref(),
                (!ready).then_some(sid)
            );
            assert!(stored.lifecycle_reservation.is_none());
            assert!(inst.tmux_session().unwrap().exists_live());
            if ready {
                assert_eq!(outcome, StartOutcome::Resumed);
            } else {
                assert!(matches!(outcome, StartOutcome::Indeterminate { .. }));
                for policy in [ResumeAttemptPolicy::Allow, ResumeAttemptPolicy::Automatic] {
                    let error = stored.check_resume_attempt(policy).unwrap_err();
                    assert_eq!(
                        error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                        ManagedResumeCause::PreviousProbeFailed
                    );
                }
            }
            inst.kill_clean_in(&storage).unwrap();
        }
    }

    #[test]
    #[serial]
    fn startup_replays_only_the_matching_durable_native_birth() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        for (published, matching_receipt) in [
            (false, Some(true)),
            (true, Some(true)),
            (false, Some(false)),
            (false, None),
        ] {
            let matches = matching_receipt == Some(true);
            let mut row = Instance::new(
                &format!("recover-{published}-{matching_receipt:?}"),
                root.path().to_str().unwrap(),
            );
            storage
                .update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            let generation = row
                .acquire_lifecycle_reservation(
                    &storage,
                    LifecycleOperation::Launch,
                    Some(Status::Starting),
                )
                .unwrap();
            let session = row.tmux_session().unwrap();
            let _guard = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
            let receipt = session
                .create_with_size_env_and_container_env(
                    root.path().to_str().unwrap(),
                    Some("exec sleep 120"),
                    None,
                    "default",
                    &[],
                    &[],
                    None,
                )
                .unwrap()
                .unwrap();
            let prior = row.conversation_state();
            let mut launched = prior.clone();
            launched.session_id = Some("recovered-id".into());
            let declaration = crate::session::LaunchDeclaration {
                plugin: "recovered-plugin".into(),
                command: "claude".into(),
            };
            storage
                .update(|rows, _| {
                    let stored = rows.iter_mut().find(|stored| stored.id == row.id).unwrap();
                    if published {
                        stored.adopt_conversation_state(launched.clone());
                    }
                    stored.unproven_native_birth_generation = Some(generation);
                    stored.native_birth_checkpoint = matching_receipt.map(|_| {
                        Box::new(NativeBirthCheckpoint {
                            generation,
                            session_name: if matches {
                                session.name().to_owned()
                            } else {
                                "different-session".into()
                            },
                            receipt: std::sync::Arc::new(receipt.clone()),
                            prior: prior.clone(),
                            launched: launched.clone(),
                            capture_started_at: None,
                            launch_executable: None,
                            launch_declaration: Some(declaration.clone()),
                            omp_capture_metadata: None,
                        })
                    });
                    Ok(())
                })
                .unwrap();
            row.recover_native_birth_in(&storage).unwrap();
            let stored = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|stored| stored.id == row.id)
                .unwrap();
            assert_eq!(stored.lifecycle_generation, generation);
            assert_eq!(
                stored.unproven_native_birth_generation,
                (!matches).then_some(generation)
            );
            assert_eq!(
                stored.native_birth_checkpoint.is_none(),
                matches || matching_receipt.is_none()
            );
            assert_eq!(
                stored.agent_session_id,
                if matches {
                    launched.session_id
                } else {
                    prior.session_id
                }
            );
            assert_eq!(stored.launch_declaration, matches.then_some(declaration));
            let current = row.capture_revival_target().unwrap().unwrap();
            assert_eq!(current.pane.identity, receipt.identity);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn direct_start_without_a_birth_receipt_does_not_publish_the_prepared_conversation() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        use crate::tmux::test_helpers::{only_pane_id, pane_field};
        use std::os::unix::fs::PermissionsExt;

        crate::tmux::test_helpers::require_tmux!();
        let real_tmux = which::which("tmux").unwrap();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _native_helper = crate::session::instance::test_helpers::frozen_test_helper(
            root.path(),
            concat!(
                module_path!(),
                "::direct_start_without_a_birth_receipt_does_not_publish_the_prepared_conversation"
            ),
        );
        let _env = isolate_resume_environment(root.path());
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let births = root.path().join("actual-native-births");
        let _agent = install_fake_claude(root.path(), &format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf x >> {}\nexec sleep 60\n",
            shell_escape(&births.to_string_lossy()),
        ));
        let mut instance =
            Instance::new("no-receipt-no-publication", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "no-receipt-no-publication".into();
        seed_claude_transcript(&mut instance, "77777777-7777-4777-8777-777777777777");
        instance.resume_intent = ResumeIntent::Cleared;
        let prior = instance.conversation_state();
        let execution = serde_json::to_value(&instance.active_execution).unwrap();
        let prior_start = instance.last_start_time;
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = instance.tmux_session().unwrap().name().to_owned();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        let bin = root.path().join("tmux-shim");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("tmux");
        let quote = crate::session::environment::shell_escape_script_word;
        std::fs::write(&shim, format!(
            "#!/bin/sh\nfor arg do\nif [ \"$arg\" = new-session ]; then {} \"$@\" >/dev/null; exit $?; fi\ndone\nexec {} \"$@\"\n",
            quote(&real_tmux.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
        )).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::path_prepended(&bin);
        let result = instance.start_with_size_opts(None, true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // The shell creates the file before printf writes to it.
        while std::fs::read(&births).unwrap_or_default().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the real Native program did not start: {result:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read(&births).unwrap(),
            b"x",
            "one actual birth, no replay"
        );
        let pane = only_pane_id(&name);
        assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
        let pid = pane_field(&pane, "#{pane_pid}").parse::<u32>().unwrap();
        assert!(crate::process::process_birth_identity(pid)
            .unwrap()
            .is_some());
        let error =
            result.expect_err("a missing birth receipt cannot publish prepared Native state");
        assert_eq!(
            error.downcast_ref::<LaunchIndeterminateCause>(),
            Some(&LaunchIndeterminateCause::OwnershipUnproven),
            "{error:#}"
        );
        let mut stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.conversation_state(), prior);
        assert_eq!(
            serde_json::to_value(&stored.active_execution).unwrap(),
            execution
        );
        assert_eq!(stored.last_start_time, prior_start);
        assert_eq!(instance.conversation_state(), prior);
        assert!(matches!(
            stored.ensure_pane_ready().unwrap(),
            super::super::EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::OwnershipUnproven,
            }
        ));
        assert!(stored.lock_for_input(None).is_err());
        assert_eq!(std::fs::read(&births).unwrap(), b"x");
    }

    #[test]
    #[serial]
    fn explicit_fresh_after_failed_resume_requires_durable_conversation_publication() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let sid = "77777777-7777-4777-8777-777777777777";
        for (tool, with_peer) in [
            ("claude", false),
            ("claude", true),
            ("copilot", false),
            ("copilot", true),
        ] {
            let _agent = crate::session::test_support::install_login_shell_path_command(
                temp.path(),
                tool,
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nexec /bin/sleep 60\n",
            );
            let project = temp.path().join(format!("{tool}-shared-{with_peer}"));
            std::fs::create_dir(&project).unwrap();
            let profile = format!("fresh-publication-{tool}-shared-{with_peer}");
            let mut instance = Instance::new(tool, project.to_str().unwrap());
            instance.tool = tool.into();
            instance.command = tool.into();
            instance.source_profile = profile.clone();
            instance.agent_session_id = Some(sid.into());
            instance.resume_probe_failed_sid = Some(sid.into());
            instance.resume_intent = ResumeIntent::Cleared;
            let before = instance.conversation_state();
            let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
                instance.tmux_session().unwrap().name(),
            );
            let peer = std::rc::Rc::new(std::cell::RefCell::new(None));
            let captured_peer = peer.clone();
            let _finalize = super::super::start::test_support::FinalizeObserver::install(
                instance.id.clone(),
                move |row, phase| {
                    if with_peer
                        && matches!(
                            phase,
                            super::super::start::test_support::FinalizePhase::Before
                        )
                    {
                        assert!(captured_peer.borrow().is_none());
                        let name = row.tmux_session().unwrap().name().to_owned();
                        let pane = crate::tmux::test_helpers::only_pane_id(&name);
                        let actual_peer = add_live_probe_peer(&pane);
                        *captured_peer.borrow_mut() =
                            Some((actual_peer, row.terminal_scopes.clone()));
                    }
                },
            );
            {
                let _fault = super::super::sid_persist::test_support::WriteFailures::install(
                    instance.id.clone(),
                    false,
                    true,
                );
                let error = instance
                    .start_with_resume_fallback(
                        None,
                        true,
                        ResumeAttemptPolicy::ExplicitTerminalStart,
                    )
                    .expect_err("fresh success requires its conversation transition to commit");
                assert!(
                    error.to_string().contains("durable publication"),
                    "{tool}: {error:#}"
                );
                if with_peer {
                    let ((peer_pane, peer_pid, peer_birth), prior_scopes) = peer
                        .borrow_mut()
                        .take()
                        .expect("real peer added after birth capture");
                    assert!(
                        crate::process::process_birth_is_live(peer_pid, &peer_birth).unwrap(),
                        "finalization cleanup must preserve the unrelated real peer {peer_pid}: {error:#}"
                    );
                    assert_eq!(
                        crate::tmux::test_helpers::pane_field(&peer_pane, "#{pane_dead}"),
                        "0"
                    );
                    let stored = storage.load().unwrap().remove(0);
                    assert_eq!(stored.conversation_state(), before);
                    assert_eq!(stored.terminal_scopes, prior_scopes);
                    continue;
                }
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(stored.conversation_state(), before);
                assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(sid));
                assert!(stored.lifecycle_reservation.is_none());
                assert!(!instance.tmux_session().unwrap().exists_live());
            }
            let outcome = instance
                .start_with_resume_fallback(None, true, ResumeAttemptPolicy::ExplicitTerminalStart)
                .unwrap();
            assert_eq!(outcome, StartOutcome::Fresh);
            assert_eq!(instance.agent_session_id.is_some(), tool == "claude");
            assert_ne!(instance.agent_session_id.as_deref(), Some(sid));
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.conversation_state(), instance.conversation_state());
            assert_eq!(stored.resume_intent, ResumeIntent::Default);
            assert_eq!(stored.resume_probe_failed_sid, None);
            assert!(stored.lifecycle_reservation.is_none());
            instance.kill_clean_in(&storage).unwrap();
        }
    }

    #[test]
    #[serial]
    fn resume_failed_fires_when_pane_dies_inside_post_shell_grace_window() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let project_dir = temp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_str().unwrap();
        let _env = isolate_resume_environment(temp.path());

        let storage = crate::session::storage::Storage::new_unwatched("fb-test-grace").unwrap();

        let stale_sid = "33333333-3333-3333-3333-333333333333".to_string();
        let mut inst = Instance::new("fallback_grace_test", project_path);
        inst.tool = "claude".to_string();
        inst.source_profile = "fb-test-grace".to_string();
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *{stale}*) exec sleep 30 ;; esac\nexec sleep 30\n",
            stale = stale_sid,
        );
        let _fake_claude = install_fake_claude(temp.path(), &script);
        inst.command = "claude".to_string();
        inst.agent_session_id = Some(stale_sid.clone());
        inst.status = Status::Idle;
        // Real prior conversation on disk so acquire takes the --resume path.
        seed_claude_transcript(&mut inst, &stale_sid);

        let xs = vec![inst.clone()];
        storage
            .update(|i, g| {
                *i = xs.to_vec();
                *g = crate::session::GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();

        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &tmux_name])
            .output();

        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name.clone());
        let observed = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed_in_probe = observed.clone();
        let probe_name = tmux_name.clone();
        POST_SHELL_OBSERVER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |session| {
                assert!(session.exists());
                assert!(!session.is_pane_dead());
                assert!(!session.is_pane_running_shell());
                observed_in_probe.set(true);
                let pane = crate::tmux::test_helpers::only_pane_id(&probe_name);
                let mut kill = crate::tmux::tmux_command();
                kill.args(["send-keys", "-t", &pane, "C-c"]);
                assert!(kill.output().unwrap().status.success());
                crate::tmux::test_helpers::wait_for_pane_dead(&pane);
            }))
        });
        let _observer = PostShellObserver;
        let outcome = inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow);
        assert!(
            observed.get(),
            "the observer must enter the post-shell grace branch before death"
        );

        _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &tmux_name])
            .output();

        assert_eq!(
            outcome.unwrap(),
            StartOutcome::ResumeFailed {
                sid: stale_sid.clone()
            }
        );
        assert_eq!(inst.agent_session_id.as_deref(), Some(stale_sid.as_str()));
        assert_eq!(
            inst.resume_probe_failed_sid.as_deref(),
            Some(stale_sid.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn implicit_sandbox_revival_resolves_login_before_touching_the_corpse() {
        use crate::session::test_support::{
            failing_container_runtime, sandbox_needing_login, unset_claude_auth_routes,
        };
        crate::tmux::test_helpers::require_tmux!();
        for auth in [false, true] {
            let root = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let _env = isolate_resume_environment(root.path());
            let _auth = unset_claude_auth_routes();
            let (_runtime, calls) = failing_container_runtime(root.path());
            let mut instance = Instance::new("implicit-sandbox", root.path().to_str().unwrap());
            instance.source_profile = "implicit-sandbox".into();
            sandbox_needing_login(root.path(), &mut instance);
            let counter = root.path().join("before-start-runs");
            let hook = format!(
                "echo run >> {}; echo {}",
                shell_escape(&counter.to_string_lossy()),
                if auth {
                    "ANTHROPIC_API_KEY=sk-test-hook"
                } else {
                    "FOO=bar"
                },
            );
            crate::session::config::update_config(|config| {
                config.host_hooks.before_start = vec![hook];
            })
            .unwrap();
            let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let (_corpse, _) = observed_dead_resume_fixture(&instance);
            let original = instance.capture_revival_target().unwrap().unwrap();
            let result =
                instance.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow);
            let error = result.expect_err("the isolated runtime cannot launch");
            assert_eq!(
                std::fs::read_to_string(&counter).unwrap_or_default(),
                "run\n",
                "implicit revival must resolve its login hook exactly once"
            );
            assert_eq!(
                error.is::<crate::session::SandboxLoginRequired>(),
                !auth,
                "{error:#}"
            );
            assert_eq!(
                !std::fs::read_to_string(&calls)
                    .unwrap_or_default()
                    .is_empty(),
                auth,
                "only the hook with an auth route may reach the runtime"
            );
            if !auth {
                let retained = instance.capture_revival_target().unwrap().unwrap();
                assert_eq!(retained.pane, original.pane);
                assert_eq!(retained.state, crate::tmux::utils::PaneProbe::Dead);
            }
            assert!(storage
                .load()
                .unwrap()
                .remove(0)
                .lifecycle_reservation
                .is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn conversion_reports_unconfirmed_restart_without_losing_its_runtime() {
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};
        use crate::tmux::test_helpers::{
            only_pane_id, wait_for_pane_agent_command, TmuxTestSession,
        };
        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let births = root.path().join("births");
        let pid = root.path().join("agent.pid");
        let _agent = install_fake_claude(root.path(), &format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf x >> {}\nprintf '%s\\n' \"$$\" > {}\nexec sleep 60\n",
            shell_escape(&births.to_string_lossy()), shell_escape(&pid.to_string_lossy()),
        ));
        let mut instance = Instance::new("conversion-unconfirmed", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "conversion-unconfirmed".into();
        seed_claude_transcript(&mut instance, "77777777-7777-4777-8777-777777777777");
        let conversation = instance.conversation_state();
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = instance.tmux_session().unwrap().name().to_owned();
        let _pane = TmuxTestSession::from_name(&name);
        let quiesced = || crate::session::attach_project::Quiesced {
            pane_was_live: true,
            ..Default::default()
        };
        crate::session::config::update_config(|config| {
            config.session.auto_resume_on_restart = false;
        })
        .unwrap();
        let (_, failure) = crate::session::attach_project::resume_after_conversion(
            &storage,
            &instance.id,
            quiesced(),
            None,
        );
        assert!(
            failure.as_ref().is_some_and(|message| {
                message.contains(ManagedResumeCause::AutomaticResumeDisabled.message())
            }),
            "moving a session did not authorize a fresh launch: {failure:?}"
        );
        let row = storage.load().unwrap().remove(0);
        assert!(conversation.matches(&row));
        assert!(!births.exists());
        crate::session::config::update_config(|config| {
            config.session.auto_resume_on_restart = true;
        })
        .unwrap();

        let final_name = name.clone();
        let profile = instance.source_profile.clone();
        let id = instance.id.clone();
        let _finalize = FinalizeObserver::install(instance.id.clone(), move |_, phase| {
            if matches!(phase, FinalizePhase::After) {
                wait_for_pane_agent_command(&only_pane_id(&final_name), &pid, "sleep");
                crate::session::Storage::new_unwatched(&profile)
                    .unwrap()
                    .update(|rows, _| {
                        rows.iter_mut().find(|row| row.id == id).unwrap().title =
                            "peer title".into();
                        Ok(())
                    })
                    .unwrap();
            }
        });
        let _settings = ProbeSettings::install(Some(0), None);
        let (_, failure) = crate::session::attach_project::resume_after_conversion(
            &storage,
            &instance.id,
            quiesced(),
            None,
        );
        assert!(
            failure.as_ref().is_some_and(
                |message| message.contains(LaunchIndeterminateCause::CommandTimedOut.message())
            ),
            "conversion must report uncertain readiness: {failure:?}"
        );
        let row = storage.load().unwrap().remove(0);
        assert_eq!(row.title, "peer title");
        assert_eq!(row.agent_session_id, conversation.session_id);
        assert_eq!(row.agent_session_binding, conversation.binding);
        assert!(row.lifecycle_reservation.is_none());
        assert!(row.launch_executable.is_some());
        assert_eq!(
            crate::tmux::utils::probe_pane(&name),
            crate::tmux::utils::PaneProbe::Alive
        );
        assert_eq!(std::fs::read(&births).unwrap(), b"x");
    }

    fn observed_dead_resume_fixture(
        instance: &Instance,
    ) -> (
        crate::tmux::test_helpers::TmuxTestSession,
        LegacyToolObservation,
    ) {
        use crate::tmux::test_helpers::{
            wait_for_pane_command, wait_for_pane_dead, TmuxTestSession,
        };
        let session = instance.tmux_session().unwrap();
        let guard = TmuxTestSession::from_name(session.name());
        let observation = session
            .create_with_size_env_and_container_env(
                &instance.project_path,
                Some("exec sleep 60"),
                None,
                &instance.source_profile,
                &[],
                &[],
                None,
            )
            .unwrap()
            .expect("real creation must capture its pane");
        let pane = &observation.identity.pane_id;
        wait_for_pane_command(pane, "sleep");
        assert!(crate::tmux::tmux_command()
            .args([
                "set-option",
                "-p",
                "-t",
                pane,
                "remain-on-exit",
                "on",
                ";",
                "send-keys",
                "-t",
                pane,
                "C-c",
            ])
            .status()
            .unwrap()
            .success());
        wait_for_pane_dead(pane);
        (guard, observation)
    }

    fn add_live_probe_peer(pane: &str) -> (String, u32, crate::process::ProcessBirthIdentity) {
        let output = crate::tmux::tmux_command()
            .args([
                "split-window",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                pane,
                "exec sleep 60",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let peer = std::str::from_utf8(&output.stdout)
            .unwrap()
            .trim()
            .to_owned();
        crate::tmux::test_helpers::wait_for_pane_command(&peer, "sleep");
        let pid = crate::tmux::test_helpers::pane_field(&peer, "#{pane_pid}")
            .parse()
            .unwrap();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .unwrap();
        (peer, pid, birth)
    }

    #[test]
    #[serial]
    fn owned_dead_pane_without_durable_launch_owner_is_preserved() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        let mut instance = Instance::new("owned-dead-no-owner", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "owned-dead-no-owner".into();
        let sid = "11111111-2222-4333-8444-555555555555";
        instance.agent_session_id = Some(sid.into());
        assert!(instance.supports_native_resume());
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        let (_pane, observation) = observed_dead_resume_fixture(&instance);
        let probe = LaunchProbe {
            tmux_session: instance.tmux_session().unwrap().name().to_owned(),
            pane: Some(observation.into()),
            expected: instance.conversation_state(),
        };
        let releases = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed_releases = releases.clone();
        let _release = crate::process::systemd::release_probe::install(move |_| {
            observed_releases.set(observed_releases.get() + 1);
        });
        for launch in [
            LaunchSidOutcome::Existing { sid: sid.into() },
            LaunchSidOutcome::Fresh {
                pinned_prior_sid: Some(sid.into()),
            },
        ] {
            assert_eq!(
                instance
                    .finish_resume_launch(launch, &storage, 0, &probe)
                    .unwrap(),
                StartOutcome::Indeterminate {
                    cause: LaunchIndeterminateCause::OwnershipUnproven,
                }
            );
            assert_eq!(
                crate::tmux::utils::probe_pane(&probe.tmux_session),
                crate::tmux::utils::PaneProbe::Dead
            );
            assert!(storage.load().unwrap().is_empty());
            assert_eq!(instance.resume_probe_failed_sid, None);
            assert_eq!(releases.get(), 0);
        }
    }

    #[test]
    #[serial]
    fn sandbox_restart_does_not_discard_when_the_pane_teardown_is_refused() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        let (_runtime, calls) =
            crate::session::test_support::existing_container_runtime(root.path(), "claude", true);
        let mut instance = Instance::new("discard-refused", root.path().to_str().unwrap());
        crate::session::test_support::sandbox_needing_login(root.path(), &mut instance);
        let (_pane, observation) = observed_dead_resume_fixture(&instance);
        let target = instance.capture_revival_target().unwrap().unwrap();
        let (peer, pid, birth) = add_live_probe_peer(&observation.identity.pane_id);
        let result = instance.retire_and_discard_terminal_sandbox(Some(&target));
        assert!(matches!(result, Err(error) if error.is::<LaunchIndeterminateCause>()));
        assert!(crate::process::process_birth_is_live(pid, &birth).unwrap());
        assert_eq!(
            crate::tmux::test_helpers::pane_field(&peer, "#{pane_dead}"),
            "0"
        );
        assert!(!std::fs::read_to_string(calls)
            .unwrap_or_default()
            .lines()
            .any(|line| line.starts_with("rm ")));
    }

    #[test]
    #[serial]
    fn revival_refuses_a_split_at_the_atomic_teardown_boundary() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = isolate_resume_environment(root.path());
        let mut instance = Instance::new("revival-split-race", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "revival-split-race".into();
        let sid = "11111111-2222-4333-8444-555555555555";
        instance.agent_session_id = Some(sid.into());
        let _agent = install_fake_claude(root.path(), "#!/bin/sh\nexec sleep 60\n");
        seed_claude_transcript(&mut instance, sid);
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let (_pane, observation) = observed_dead_resume_fixture(&instance);
        let peer = std::rc::Rc::new(std::cell::RefCell::new(None));
        let inserted_peer = peer.clone();
        let _boundary =
            crate::tmux::utils::owned_probe_test_support::BeforeRemoval::install(move |expected| {
                *inserted_peer.borrow_mut() = Some(add_live_probe_peer(&expected.identity.pane_id));
            });
        let releases = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed_releases = releases.clone();
        let _release = crate::process::systemd::release_probe::install(move |_| {
            observed_releases.set(observed_releases.get() + 1);
        });
        let outcome = instance.ensure_pane_ready().unwrap();
        assert!(matches!(outcome, EnsureReadyOutcome::Indeterminate { .. }));
        let peer = peer.borrow();
        let (pane, pid, birth) = peer
            .as_ref()
            .expect("split must race the actual tmux guard");
        assert!(crate::process::process_birth_is_live(*pid, birth).unwrap());
        assert_eq!(
            crate::tmux::test_helpers::pane_field(pane, "#{pane_dead}"),
            "0"
        );
        assert_eq!(
            crate::tmux::test_helpers::pane_field(&observation.identity.pane_id, "#{pane_dead}"),
            "1",
        );
        assert_eq!(releases.get(), 0);
        let row = storage.load().unwrap().remove(0);
        assert!(row.lifecycle_reservation.is_none());
        assert_eq!(row.agent_session_id, instance.agent_session_id);
    }

    #[test]
    #[serial]
    fn resume_capture_recovers_a_pending_fork_child_but_not_its_parent() {
        use crate::session::instance::test_helpers::{write_sidecar, SIDECAR_TEST_FRESH_UUID};
        let parent = "018f47a6-7b80-7cc3-98a2-37b5f486b2a1";
        for (published, child) in [(SIDECAR_TEST_FRESH_UUID, true), (parent, false)] {
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());
            let mut inst = Instance::new("fork", "/tmp/x");
            inst.tool = "claude".to_string();
            inst.resume_intent = ResumeIntent::Fork {
                from: parent.to_string(),
            };
            let storage = crate::session::storage::Storage::new_unwatched("default").unwrap();
            let dir = write_sidecar(&inst.id, published);

            inst.capture_resume_launch_target_in(CaptureStorage::Scoped(&storage));

            std::fs::remove_dir_all(&dir).ok();
            assert_eq!(inst.resume_intent.is_default(), child, "{published}");
            assert_eq!(
                inst.agent_session_id.as_deref(),
                child.then_some(published),
                "{published}"
            );
        }
    }

    #[test]
    #[serial]
    fn only_a_qualified_asserted_pin_can_retry_a_failed_target() {
        let home = crate::session::test_support::isolate_app_dir();
        let _env = isolate_resume_environment(home.path());
        let _agent = install_fake_claude(home.path(), "#!/bin/sh\nexec /bin/sleep 60\n");
        let sid = "11111111-2222-4333-8444-555555555555";
        let mut inst = Instance::new("retry", home.path().to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        seed_claude_transcript(&mut inst, sid);
        inst.resume_probe_failed_sid = Some(sid.into());
        let asserted = inst.agent_session_binding.clone().unwrap();
        let observed = ConversationBinding {
            provenance: ConversationProvenance::Observed,
            ..asserted.clone()
        };
        let without_execution = ConversationBinding {
            execution: None,
            ..asserted.clone()
        };
        for (intent, binding, qualified_assertion) in [
            (ResumeIntent::Default, None, false),
            (
                ResumeIntent::Fork { from: sid.into() },
                Some(asserted.clone()),
                false,
            ),
            (ResumeIntent::Use(sid.into()), Some(observed), false),
            (
                ResumeIntent::Use(sid.into()),
                Some(without_execution),
                false,
            ),
            (ResumeIntent::Use(sid.into()), Some(asserted), true),
        ] {
            inst.resume_intent = intent;
            inst.resume_binding = binding;
            for (policy, manual) in [
                (ResumeAttemptPolicy::Automatic, false),
                (ResumeAttemptPolicy::Allow, false),
                (ResumeAttemptPolicy::ExplicitTerminalStart, true),
                (ResumeAttemptPolicy::HonorAutoResumeSetting, true),
            ] {
                let result = inst.apply_resume_policy(policy);
                if qualified_assertion && manual {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                        ManagedResumeCause::PreviousProbeFailed,
                        "{:?} {policy:?}",
                        inst.resume_intent
                    );
                }
                assert!(!inst.force_fresh_next_launch);
                assert_eq!(inst.agent_session_id.as_deref(), Some(sid));
            }
        }
    }

    /// Restart through the real prepare step (flush + capture), then the
    /// finish-side reload and policy, with `auto_resume_on_restart = false`.
    fn restart_with_auto_resume_off(
        root: &std::path::Path,
        profile: &str,
        mut inst: Instance,
        published: Option<&str>,
        daemon_style: bool,
    ) -> Instance {
        use crate::session::instance::test_helpers::{seed_disk_for_sidecar_test, write_sidecar};
        let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        let _agent = install_fake_claude(root, "#!/bin/sh\nexec sleep 60\n");
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "[session]\nauto_resume_on_restart = false\n").unwrap();
        inst.tool = "claude".to_string();
        inst.source_profile = profile.to_string();
        let launch_id = uuid::Uuid::new_v4().to_string();
        let dir = published.map(|sid| {
            let dir = write_sidecar(&inst.id, sid);
            std::fs::remove_file(dir.join("session_id")).unwrap();
            crate::hooks::write_session_id_via_guard(&inst.id, sid, Some(&launch_id)).unwrap();
            let leaf = crate::hooks::session_id_leaf(Some(&launch_id)).unwrap();
            inst.active_execution = Some(ActiveExecution {
                capture_plugin: None,
                launch_id: launch_id.clone(),
                binding: inst.resolve_native_execution(None).unwrap().binding,
                capture: Some(CaptureContext::Hooks(dir.join(leaf.as_ref()))),
                container: None,
                container_cwd: None,
            });
            dir
        });
        seed_disk_for_sidecar_test(profile, &inst);
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let reservation = LaunchReservation {
            initial_approval: None,
            generation: inst.lifecycle_generation,
            title_lock: crate::session::acquire_session_title_lock(&inst.id).unwrap(),
            lifecycle_lock: storage.acquire_instance_lifecycle_lock(&inst.id).unwrap(),
            revival: None,
        };
        if daemon_style {
            // Capture on the outgoing row, then launch a reloaded row that inherits it.
            inst.capture_before_restart_in(&storage).unwrap();
            let mut started = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == inst.id)
                .unwrap();
            started.inherit_process_runtime(inst);
            inst = started;
            inst.prepare_reserved_launch_hooks(&storage, false, false, reservation)
                .unwrap();
        } else {
            inst.prepare_reserved_launch_hooks(&storage, true, false, reservation)
                .unwrap();
        }
        inst.reconcile_from_store(&storage).unwrap();
        inst.capture_then_apply_resume_policy(
            &storage,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
        )
        .unwrap();
        if let Some(dir) = dir {
            std::fs::remove_dir_all(dir).ok();
        }
        inst
    }

    #[test]
    #[serial]
    fn daemon_restart_keeps_a_child_recovered_on_the_outgoing_row() {
        use crate::session::instance::test_helpers::SIDECAR_TEST_FRESH_UUID;
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new(
            "fork",
            &crate::session::test_support::project_dir(temp.path()),
        );
        inst.resume_intent = ResumeIntent::Fork {
            from: "018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string(),
        };

        let inst = restart_with_auto_resume_off(
            temp.path(),
            "daemon-recovered-fork",
            inst,
            Some(SIDECAR_TEST_FRESH_UUID),
            true,
        );

        assert!(inst.resume_intent.is_default());
        assert!(!inst.force_fresh_next_launch);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(SIDECAR_TEST_FRESH_UUID)
        );
    }
}
