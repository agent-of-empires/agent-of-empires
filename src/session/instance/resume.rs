//! Attest terminal recovery before teardown; retain failed targets until explicit recovery.

use super::*;

pub use aoe_daemon_client::ManagedResumeCause;

pub(super) fn managed_resume_cause(error: &anyhow::Error) -> ManagedResumeCause {
    if let Some(cause) = error.downcast_ref::<ManagedResumeCause>() {
        *cause
    } else if error.is::<super::execution::UnattestedOpenCodeSchema>() {
        ManagedResumeCause::OpenCodeSchemaUnattested
    } else if error.is::<super::execution::UnattestedCodexPolicy>() {
        ManagedResumeCause::CodexConversationUnverified
    } else {
        ManagedResumeCause::ExecutionContextUnattested
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message())]
pub(crate) struct ManagedResumeRefused(pub ManagedResumeCause);

/// Manual restarts honor configured Fresh; send and automatic recovery cannot infer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeAttemptPolicy {
    Automatic,
    HonorAutoResumeSetting,
    Allow,
}

pub(crate) struct LaunchReservation {
    pub(crate) generation: u64,
    pub(crate) revival: Option<RevivalTarget>,
    pub(crate) start_admission: Option<NativeStartAdmission>,
    pub(crate) title_lock: crate::session::storage::StorageFlock,
    pub(crate) lifecycle_lock: crate::session::storage::StorageFlock,
}

#[derive(Clone)]
pub(crate) struct RevivalTarget {
    pub(super) pane: std::sync::Arc<LegacyToolObservation>,
    pub(crate) state: crate::tmux::utils::PaneProbe,
}

pub(crate) struct PreparedLaunchReservation {
    pub(crate) generation: u64,
    pub(super) revival: Option<RevivalTarget>,
    pub(crate) start_admission: Option<NativeStartAdmission>,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("Indeterminate launch is pending durable finalization: {cause}")]
pub(crate) struct LaunchFinalizationPending {
    pub(crate) generation: u64,
    pub(crate) cause: LaunchIndeterminateCause,
    evidence: std::sync::Arc<(Instance, LaunchProbe, Option<LaunchSandboxSnapshot>)>,
}

impl LaunchFinalizationPending {
    pub(crate) fn probe_birth(&self) -> Result<bool> {
        let (_, probe, _) = self.evidence.as_ref();
        let Some(pane) = probe.pane.as_ref() else {
            return Ok(false);
        };
        Ok(crate::tmux::utils::probe_owned_pane(
            &probe.tmux_session,
            pane,
            &crate::tmux::TmuxCommandDeadline::new(),
        )?
        .is_some_and(|observed| observed.state == crate::tmux::utils::PaneProbe::Alive))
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
    }
}
/// Finite launch observations safe to expose without tmux diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchIndeterminateCause {
    CommandTimedOut,
    ObservationFailed,
    StabilizationExpired,
    OwnershipUnproven,
}

impl LaunchIndeterminateCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CommandTimedOut => "command_timed_out",
            Self::ObservationFailed => "observation_failed",
            Self::StabilizationExpired => "stabilization_expired",
            Self::OwnershipUnproven => "ownership_unproven",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::CommandTimedOut => "Agent readiness is unknown because a tmux command timed out. Runtime and conversation preserved. Inspect the existing pane and restore tmux access before retrying; no input was sent.",
            Self::ObservationFailed => "Agent readiness is unknown because tmux observation failed. Runtime and conversation preserved. Inspect the existing pane and restore tmux access before retrying; no input was sent.",
            Self::StabilizationExpired => "Agent readiness was not established within the observation window. Runtime and conversation preserved. Inspect the existing pane before retrying; no input was sent.",
            Self::OwnershipUnproven => "Agent readiness is unknown because launch ownership changed or could not be proved. Runtime and conversation preserved. Refresh and inspect the current pane before retrying; no input was sent.",
        }
    }
}

impl std::fmt::Display for LaunchIndeterminateCause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for LaunchIndeterminateCause {}

/// Physical admission and selected context retained across pre-launch hooks.
pub(crate) struct NativeStartAdmission {
    pub(super) tmux_session: String,
    pub(super) revival: Option<RevivalTarget>,
    created_at: crate::time::Timestamp,
    selection: [u8; 32],
}

impl NativeStartAdmission {
    fn capture(
        instance: &Instance,
        tmux_session: String,
        corpse: Option<LegacyToolObservation>,
    ) -> Result<Self> {
        Ok(Self {
            tmux_session,
            revival: corpse.map(|pane| RevivalTarget {
                pane: std::sync::Arc::new(pane),
                state: crate::tmux::utils::PaneProbe::Dead,
            }),
            created_at: instance.created_at,
            selection: instance.native_preparation_selection()?,
        })
    }

    pub(crate) fn revival_target(&self) -> Option<RevivalTarget> {
        self.revival.clone()
    }

    pub(crate) fn selection(&self) -> &[u8; 32] {
        &self.selection
    }

    pub(crate) fn verify_context(&self, instance: &Instance) -> Result<()> {
        anyhow::ensure!(
            self.created_at == instance.created_at
                && self.selection == instance.native_preparation_selection()?,
            LifecycleReservationError::Superseded
        );
        Ok(())
    }

    fn verify_store_context(
        &self,
        instance: &Instance,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        self.verify_context(instance)?;
        let row = storage
            .load()?
            .into_iter()
            .find(|row| row.id == instance.id)
            .ok_or(LifecycleReservationError::Superseded)?;
        self.verify_context(&row)
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let deadline = crate::tmux::TmuxCommandDeadline::new();
        let unchanged = match self.revival.as_ref() {
            Some(target) => matches!(
                crate::tmux::utils::probe_owned_pane(&self.tmux_session, &target.pane, &deadline)
                    .map_err(|error| error.context(LaunchIndeterminateCause::ObservationFailed))?,
                Some(crate::tmux::utils::OwnedPaneProbe {
                    state: crate::tmux::utils::PaneProbe::Dead
                        | crate::tmux::utils::PaneProbe::Missing,
                    exclusive: true,
                    ..
                })
            ),
            None => crate::tmux::utils::observe_pane(&self.tmux_session, &deadline)
                .map_err(|error| error.context(LaunchIndeterminateCause::ObservationFailed))?
                .is_none(),
        };
        anyhow::ensure!(unchanged, LaunchIndeterminateCause::OwnershipUnproven);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeResult {
    Alive,
    Dead,
    Indeterminate(LaunchIndeterminateCause),
}

/// Transient proof captured at physical launch, before publication can adopt peer state.
#[derive(Debug, Clone)]
pub(crate) struct LaunchProbe {
    pub(super) tmux_session: String,
    pub(super) pane: Option<std::sync::Arc<LegacyToolObservation>>,
    pub(super) expected: ConversationState,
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

pub(crate) struct ResumeLaunchOptions {
    pub(crate) resume_policy: ResumeAttemptPolicy,
    pub(crate) restart: bool,
    pub(crate) conversation_carry: Option<ConversationCarry>,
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
    pub(crate) fn observe_native_pane(
        &self,
    ) -> Result<(
        String,
        Option<LegacyToolObservation>,
        crate::tmux::utils::PaneProbe,
    )> {
        let observed = (|| -> Result<_> {
            let Some(name) = crate::tmux::unique_agent_session_name(&self.id)? else {
                return Ok((
                    crate::tmux::Session::generate_name(&self.id, &self.title),
                    None,
                    crate::tmux::utils::PaneProbe::Missing,
                ));
            };
            let deadline = crate::tmux::TmuxCommandDeadline::new();
            let (pane, state, _) = crate::tmux::utils::observe_pane(&name, &deadline)?
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
            Ok((name, Some(pane), state))
        })();
        observed.map_err(|error: anyhow::Error| {
            if error.is::<LaunchIndeterminateCause>() {
                error
            } else {
                anyhow::Error::new(self.probe_failure_cause(error))
            }
        })
    }

    /// Alive includes shells and Error/Stopped projections; none authorizes replacement.
    pub(crate) fn admit_native_start(&self) -> Result<Option<NativeStartAdmission>> {
        let (tmux_session, pane, state) = self.observe_native_pane()?;
        match state {
            crate::tmux::utils::PaneProbe::Alive => Ok(None),
            crate::tmux::utils::PaneProbe::Dead => Ok(Some(NativeStartAdmission::capture(
                self,
                tmux_session,
                Some(pane.ok_or(LaunchIndeterminateCause::OwnershipUnproven)?),
            )?)),
            crate::tmux::utils::PaneProbe::Missing => Ok(Some(NativeStartAdmission::capture(
                self,
                tmux_session,
                None,
            )?)),
            crate::tmux::utils::PaneProbe::Unknown => {
                Err(LaunchIndeterminateCause::ObservationFailed.into())
            }
        }
    }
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
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            false,
            ResumeLaunchOptions {
                resume_policy,
                restart: true,
                conversation_carry: None,
            },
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
            discard_sandbox_container,
            ResumeLaunchOptions {
                resume_policy: ResumeAttemptPolicy::HonorAutoResumeSetting,
                restart: true,
                conversation_carry,
            },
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

    /// Resume only the selected conversation. A confirmed failed probe retains
    /// its ID, binding and marker; later automatic attempts require recovery.
    /// Manual configured-Fresh launches and explicit pins keep their own intent.
    /// Pinned fresh targets receive the same liveness probe without a resume marker.
    /// Unknown readiness preserves the runtime and returns `Indeterminate`.
    pub(crate) fn start_with_resume_fallback(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        resume_policy: ResumeAttemptPolicy,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            false,
            ResumeLaunchOptions {
                resume_policy,
                restart: false,
                conversation_carry: None,
            },
        )
    }

    fn orchestrate_resume_launch(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        discard_sandbox_container: bool,
        options: ResumeLaunchOptions,
    ) -> Result<StartOutcome> {
        let profile = self.effective_profile();
        let storage = crate::session::storage::Storage::new(&profile, self.resolve_file_watch())
            .context("failed to open lifecycle lock storage")?;
        self.orchestrate_resume_launch_in(
            &storage,
            size,
            skip_on_launch,
            discard_sandbox_container,
            options,
        )
    }

    pub(crate) fn orchestrate_resume_launch_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        discard_sandbox_container: bool,
        mut options: ResumeLaunchOptions,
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
        let mut live_observed = false;
        let mut start_admission = None;
        let captured = if options.restart {
            self.capture_revival_target()
        } else {
            self.admit_native_start().map(|admission| match admission {
                Some(admission) => {
                    let revival = admission.revival_target();
                    start_admission = Some(admission);
                    revival
                }
                None => {
                    live_observed = true;
                    None
                }
            })
        };
        let revival = match captured {
            Ok(revival) => revival,
            Err(error) => {
                return match error.downcast_ref::<LaunchIndeterminateCause>() {
                    Some(&cause) => Ok(StartOutcome::Indeterminate { cause }),
                    None => Err(error),
                };
            }
        };
        if !options.restart
            && (live_observed
                || revival
                    .as_ref()
                    .is_some_and(|target| target.state == crate::tmux::utils::PaneProbe::Alive))
        {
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
        let promoted_restart = !options.restart
            && revival
                .as_ref()
                .is_some_and(|target| target.state == crate::tmux::utils::PaneProbe::Dead);
        options.restart |= promoted_restart;
        self.check_resume_attempt(options.resume_policy)?;
        if options.restart && self.status == Status::Error {
            self.status = Status::Idle;
            self.last_error.clear();
            self.last_error_evidence = None;
            self.last_error_check = None;
        }
        let generation = self.acquire_lifecycle_reservation(
            storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )?;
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
        if discard_sandbox_container {
            if let Err(error) = self.discard_stale_sandbox_container() {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        }
        self.resume_reserved_launch(
            storage,
            size,
            skip_on_launch,
            LaunchReservation {
                generation,
                revival,
                start_admission,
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
        let reservation =
            match self.prepare_reserved_launch_hooks(storage, options.restart, reservation) {
                Ok(reservation) => reservation,
                Err(error) => {
                    if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                        let probe = LaunchProbe {
                            tmux_session: self.tmux_session()?.name().to_owned(),
                            pane: None,
                            expected: self.conversation_state(),
                        };
                        return self.preserve_indeterminate_launch(
                            storage, generation, &probe, None, cause,
                        );
                    }
                    return Err(error);
                }
            };
        let hook_result =
            self.run_agent_launch_hooks(skip_on_launch, storage, None, Some(generation));
        self.finish_reserved_launch(storage, size, options, reservation, hook_result)
    }

    pub(crate) fn capture_revival_target(&self) -> Result<Option<RevivalTarget>> {
        let Some(name) = crate::tmux::unique_agent_session_name(&self.id)? else {
            return Ok(None);
        };
        let (pane, state, _) =
            crate::tmux::utils::observe_pane(&name, &crate::tmux::TmuxCommandDeadline::new())
                .map_err(|error| anyhow::Error::from(self.probe_failure_cause(error)))?
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
        Ok(Some(RevivalTarget {
            pane: std::sync::Arc::new(pane),
            state,
        }))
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
                })
            })?;
        Ok(StartOutcome::Indeterminate { cause })
    }
    pub(crate) fn capture_before_restart_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        self.capture_before_restart_with_selection(storage, None)
    }

    fn capture_before_restart_with_selection(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        selection: Option<&mut [u8; 32]>,
    ) -> Result<()> {
        self.recovered_fork_child = None;
        let awaited = self.conversation_state().awaits_fork_child();
        let captured = self.stop_and_flush_poller_lifecycle_locked(storage, selection);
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

    pub(crate) fn discard_reserved_restart_container(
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

    pub(crate) fn prepare_reserved_launch_hooks(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        restart: bool,
        reservation: LaunchReservation,
    ) -> Result<PreparedLaunchReservation> {
        let LaunchReservation {
            generation,
            revival,
            mut start_admission,
            title_lock,
            lifecycle_lock,
        } = reservation;
        let captured = (|| -> Result<()> {
            if let Some(admission) = start_admission.as_ref() {
                admission.verify_store_context(self, storage)?;
            }
            if restart || revival.is_some() {
                self.capture_before_restart_with_selection(
                    storage,
                    start_admission
                        .as_mut()
                        .map(|admission| &mut admission.selection),
                )?;
            }
            if let Some(admission) = start_admission.as_ref() {
                admission.verify_store_context(self, storage)?;
            }
            Ok(())
        })();
        if let Err(error) = captured {
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }

        drop(lifecycle_lock);
        drop(title_lock);
        Ok(PreparedLaunchReservation {
            generation,
            revival,
            start_admission,
        })
    }

    /// Explicit Same reasserts an already bound target, never an unqualified raw ID.
    /// The launch repeats this validation after hooks, under its existing fences.
    pub(crate) fn qualify_recovery_same(&mut self) -> Result<()> {
        anyhow::ensure!(
            !matches!(
                self.resume_intent,
                ResumeIntent::Fork { .. } | ResumeIntent::Cleared
            ),
            "Same recovery cannot replace a Fresh or fork selection"
        );
        let (sid, binding, _) = self
            .conversation_target()
            .context("Same recovery has no selected conversation")?;
        let binding = binding
            .filter(|binding| binding.is_known() && binding.session_id == sid)
            .context("Same recovery requires an execution-qualified conversation binding")?
            .clone();
        let sid = sid.to_owned();
        self.resume_binding = Some(binding);
        self.resume_intent = ResumeIntent::Use(sid);
        self.force_fresh_next_launch = false;
        self.preflight_resume_launch()?;
        Ok(())
    }

    pub(crate) fn select_recovery_fresh(&mut self) {
        self.resume_intent = ResumeIntent::Cleared;
        self.resume_binding = None;
        self.force_fresh_next_launch = false;
        self.resume_probe_failed_sid = None;
        self.pending_initial_turn = None;
        self.queued_prompts.clear();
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

    /// Validate a requested resume independently of the cascade's retry policy.
    pub(super) fn preflight_resume_launch(&self) -> Result<()> {
        if !self.force_fresh_next_launch && self.conversation_target().is_some() {
            if let Some(execution) = self.resolve_launch_execution()? {
                let validate_target = !matches!(self.resume_intent, ResumeIntent::Default)
                    || self
                        .conversation_target()
                        .and_then(|(_, binding, _)| binding)
                        .is_some_and(ConversationBinding::is_known);
                if validate_target && !self.validate_prime_fork_handoff(&execution)? {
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
    fn capture_then_apply_resume_policy(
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
        if recovered_fork {
            Ok(())
        } else {
            self.apply_resume_policy(resume_policy)
        }
    }

    pub(crate) fn finish_reserved_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        options: ResumeLaunchOptions,
        reservation: PreparedLaunchReservation,
        hook_result: Result<()>,
    ) -> Result<StartOutcome> {
        let PreparedLaunchReservation {
            generation,
            revival,
            start_admission,
        } = reservation;
        let (_title_lock, _lifecycle_lock) =
            self.reacquire_launch_locks_after_hooks(storage, generation, hook_result)?;
        let ResumeLaunchOptions {
            resume_policy,
            restart,
            conversation_carry,
        } = options;
        if !restart || start_admission.is_some() {
            let admitted = start_admission
                .as_ref()
                .ok_or_else(|| anyhow::Error::new(LaunchIndeterminateCause::OwnershipUnproven))
                .and_then(|admission| admission.verify_context(self));
            if let Err(error) = admitted {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        }
        // Capture may refresh memory, but publication must compare against durable prior state.
        let prior = self.conversation_state();
        if let Err(error) = self
            .capture_then_apply_resume_policy(storage, resume_policy)
            .and_then(|()| self.preflight_resume_launch())
        {
            self.adopt_conversation_state(prior);
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        if std::mem::take(&mut self.force_fresh_next_launch) {
            self.resume_intent = ResumeIntent::Cleared;
        }
        let sandbox_prior = self
            .sandbox_info
            .as_ref()
            .filter(|sandbox| sandbox.enabled)
            .map(|sandbox| LaunchSandboxSnapshot {
                container_name: sandbox.container_name.clone(),
                container_id: sandbox.container_id.clone(),
                workdir: sandbox.container_workdir.clone(),
            });
        let spawned = (|| {
            let prepared = self
                .stop_carry_and_prepare_in(
                    storage,
                    restart,
                    conversation_carry,
                    prior,
                    revival.as_ref(),
                )
                .map_err(|error| Box::new(LaunchFailure { error, born: None }))?;
            self.spawn_prepared_launch(size, storage, prepared)
        })();
        let (launch_outcome, probe) = match spawned {
            Ok(spawned) => spawned,
            Err(failure) => {
                let LaunchFailure { error, born } = *failure;
                if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                    let probe = LaunchProbe {
                        tmux_session: self.tmux_session()?.name().to_owned(),
                        pane: None,
                        expected: self.conversation_state(),
                    };
                    return self.preserve_indeterminate_launch(
                        storage,
                        generation,
                        &probe,
                        sandbox_prior.as_ref(),
                        cause,
                    );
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
            return self.preserve_indeterminate_launch(
                storage,
                generation,
                &probe,
                sandbox_prior.as_ref(),
                cause,
            );
        }
        let expected = matches!(outcome, StartOutcome::Fresh).then_some(&probe.expected);
        if let Err(error) = self.commit_lifecycle_launch(storage, generation, restart, expected) {
            if let Some(&cause) = error.downcast_ref::<LaunchIndeterminateCause>() {
                return self.preserve_indeterminate_launch(
                    storage,
                    generation,
                    &probe,
                    sandbox_prior.as_ref(),
                    cause,
                );
            }
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        Ok(outcome)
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
    ) -> Result<PreparedLaunch> {
        let retiring = restart || revival.is_some();
        let publication = if retiring {
            self.prime_root_publication(true)
        } else {
            None
        };
        if retiring {
            let generation = self.lifecycle_generation;
            if let Err(error) = self.kill_for_revival_locked(revival) {
                if error.is::<LaunchIndeterminateCause>() {
                    match self.restore_capture_after_refused_revival(storage, generation, expected)
                    {
                        Ok(PollerStart::Started) => {}
                        Ok(outcome) => tracing::warn!(target: "session.store", session = %self.id,
                            ?outcome, "retained runtime capture is not yet running after revival refusal"),
                        Err(restore) => tracing::warn!(target: "session.store", session = %self.id,
                            error = %format_args!("{restore:#}"), "retained runtime capture could not be restored"),
                    }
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
        if retiring {
            return self.refresh_prepared_prime_launch_after_pane_stop_in(
                stores,
                prepared,
                publication,
            );
        }
        Ok(prepared)
    }

    /// A pre-removal refusal may restore only its still-current captured producer.
    fn restore_capture_after_refused_revival(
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

    #[cfg(test)]
    fn stop_carry_and_prepare(
        &mut self,
        restart: bool,
        conversation_carry: Option<ConversationCarry>,
        expected: ConversationState,
    ) -> Result<PreparedLaunch> {
        let storage =
            crate::session::storage::Storage::new_unwatched(&self.effective_profile()).unwrap();
        let revival = if restart {
            self.capture_revival_target()?
        } else {
            self.admit_native_start()?
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?
                .revival_target()
        };
        self.stop_carry_and_prepare_in(
            &storage,
            restart,
            conversation_carry,
            expected,
            revival.as_ref(),
        )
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

    pub(crate) fn check_resume_attempt(&self, policy: ResumeAttemptPolicy) -> Result<()> {
        self.resume_attempt_policy(policy).map(|_| ())
    }

    pub(super) fn apply_resume_policy(&mut self, policy: ResumeAttemptPolicy) -> Result<()> {
        if self.resume_attempt_policy(policy)? {
            self.force_fresh_next_launch = true;
        }
        Ok(())
    }

    fn resume_attempt_policy(&self, policy: ResumeAttemptPolicy) -> Result<bool> {
        if self.force_fresh_next_launch || self.resume_intent == ResumeIntent::Cleared {
            return Ok(false);
        }
        let Some((sid, _, _)) = self.conversation_target() else {
            return Ok(false);
        };
        let default = self.resume_intent == ResumeIntent::Default;
        let previously_failed = self.resume_probe_failed_sid.as_deref() == Some(sid);
        if previously_failed && policy != ResumeAttemptPolicy::HonorAutoResumeSetting {
            return Err(ManagedResumeRefused(ManagedResumeCause::PreviousProbeFailed).into());
        }
        let auto_resume = !default
            || policy == ResumeAttemptPolicy::Allow
            || crate::session::config::profile_config::resolve_config_or_warn(
                &self.effective_profile(),
            )
            .session
            .auto_resume_on_restart;
        if default
            && policy == ResumeAttemptPolicy::HonorAutoResumeSetting
            && !auto_resume
            && (self.status_agent().is_some() || self.default_selector_agent().is_some())
        {
            return Ok(true);
        }
        if previously_failed && default {
            return Err(ManagedResumeRefused(ManagedResumeCause::PreviousProbeFailed).into());
        }
        if default && policy == ResumeAttemptPolicy::Automatic && !auto_resume {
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
        anyhow::bail!("agent exited immediately when pinned to session id {sid}{detail}")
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
            ProbeResult::Alive => return Ok(StartOutcome::Resumed),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::session::instance::launch_command::build_resume_flags;
    use crate::session::instance::test_helpers::{install_aliases, seed_claude_transcript};
    use serial_test::serial;
    use tempfile::tempdir;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn first_pi_ensure_accepts_own_final_capture_but_not_a_hook_selection_change(
    ) -> Result<()> {
        use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_dead, TmuxTestSession};
        if !crate::tmux::test_helpers::tmux_available() {
            return Ok(());
        }
        let python = which::which("python3")?;
        let (_hooks, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir()?;
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.smart_rename = false;
            config.session.agent_status_hooks = false;
        })?;
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        const BEFORE: &str = "22f13307-461c-4161-908e-95a247fac750";
        const FINAL: &str = "01a0538e-5868-7c22-84bc-40cfd7a09ab1";
        const FOREIGN: &str = "53c04d61-6476-4d29-a6aa-f4b254d2b0b4";
        for (same_sid, foreign_hook) in [(true, false), (false, false), (false, true)] {
            let label = format!("pi-first-ensure-{same_sid}-{foreign_hook}");
            let argv = home.path().join(format!("{label}.argv"));
            let pid_file = home.path().join(format!("{label}.pid"));
            let input = home.path().join(format!("{label}.input"));
            let hook_log = home.path().join(format!("{label}.hooks"));
            let native = format!(
                "#!{}\nimport json,os,sys\nif '--help' in sys.argv: print('--session --session-id --fork');sys.exit(0)\nif '--version' in sys.argv: print('0.59.1');sys.exit(0)\nopen({},'w').write(str(os.getpid()))\np={}\nopen(p+'.tmp','w').write(json.dumps(sys.argv[1:]))\nos.replace(p+'.tmp',p)\nwhile True:\n data=os.read(0,4096)\n if not data: break\n with open({},'ab') as log: log.write(data)\n",
                python.display(), serde_json::to_string(&pid_file.to_string_lossy())?,
                serde_json::to_string(&argv.to_string_lossy())?,
                serde_json::to_string(&input.to_string_lossy())?,
            );
            let _path = crate::session::test_support::install_login_shell_path_command(
                home.path(),
                "pi",
                &native,
            );
            let mut row = Instance::new(&label, home.path().to_str().unwrap());
            row.source_profile = label.clone();
            row.tool = "pi".into();
            row.extra_args = format!(
                "--session-dir {}",
                shell_escape(home.path().to_str().unwrap())
            );
            row.agent_session_id = Some(if same_sid { FINAL } else { BEFORE }.into());
            let storage = crate::session::Storage::new_unwatched(&label)?;
            storage.update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })?;
            let transcript = crate::session::instance::test_helpers::publish_host_pi_transcript(
                &row.id,
                FINAL,
                home.path(),
            );
            let sessions = crate::session::get_profile_dir(&label)?.join("sessions.json");
            let hook_path = home.path().join(format!("{label}.hook.py"));
            let mutation = if foreign_hook {
                format!(
                    "p={}\nrows=json.load(open(p))\nfor row in rows:\n if row['id']=={}:\n  row['resume_intent']=json.loads({})\n  row['resume_binding']=None\nopen(p+'.peer','w').write(json.dumps(rows))\nos.replace(p+'.peer',p)\n",
                    serde_json::to_string(&sessions.to_string_lossy())?,
                    serde_json::to_string(&row.id)?,
                    serde_json::to_string(&serde_json::to_string(&ResumeIntent::Use(FOREIGN.into()))?)?,
                )
            } else {
                String::new()
            };
            std::fs::write(
                &hook_path,
                format!(
                    "import json,os\nwith open({},'a') as log: log.write('hook\\n')\n{}",
                    serde_json::to_string(&hook_log.to_string_lossy())?,
                    mutation,
                ),
            )?;
            let hook = format!(
                "{} {}",
                crate::session::environment::shell_escape_script_word(&python.to_string_lossy()),
                crate::session::environment::shell_escape_script_word(&hook_path.to_string_lossy())
            );
            let config = crate::session::config::profile_config::get_profile_config_path(&label)?;
            std::fs::write(
                config,
                format!("[hooks]\non_launch={}\n", serde_json::to_string(&[hook])?),
            )?;
            let name = row.tmux_session()?.name().to_owned();
            let _pane = TmuxTestSession::from_name(&name);
            anyhow::ensure!(crate::tmux::tmux_command()
                .args([
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    &name,
                    "sleep 60"
                ])
                .output()?
                .status
                .success());
            // Keep a real dead pane, not an absent name or prepared marker.
            // remain-on-exit must be configured before the terminating command.
            let pane = only_pane_id(&name);
            anyhow::ensure!(crate::tmux::tmux_command()
                .args(["set-option", "-t", &name, "remain-on-exit", "on"])
                .output()?
                .status
                .success());
            anyhow::ensure!(crate::tmux::tmux_command()
                .args(["respawn-pane", "-k", "-t", &pane, "exit 17"])
                .output()?
                .status
                .success());
            wait_for_pane_dead(&pane);
            let original =
                crate::tmux::utils::observe_pane(&name, &crate::tmux::TmuxCommandDeadline::new())?
                    .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?
                    .0;
            let result = row.orchestrate_resume_launch_in(
                &storage,
                None,
                false,
                false,
                ResumeLaunchOptions {
                    resume_policy: ResumeAttemptPolicy::Allow,
                    restart: false,
                    conversation_carry: None,
                },
            );
            assert_eq!(std::fs::read_to_string(&hook_log)?, "hook\n");
            let durable = storage.load_instances_complete()?.remove(0);
            assert_eq!(durable.agent_session_id.as_deref(), Some(FINAL));
            assert_eq!(durable.pi_session_path.as_deref(), transcript.to_str());
            assert_eq!(durable.lifecycle_generation, 1);
            if foreign_hook {
                assert!(
                    result
                        .as_ref()
                        .is_err_and(|error| error.is::<LifecycleReservationError>()),
                    "{result:?}"
                );
                assert_eq!(durable.resume_intent, ResumeIntent::Use(FOREIGN.into()));
                assert!(!argv.exists() && !pid_file.exists() && !input.exists());
                let retained = crate::tmux::utils::observe_pane(
                    &name,
                    &crate::tmux::TmuxCommandDeadline::new(),
                )?
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
                assert_eq!(retained.0, original);
                assert_eq!(retained.1, crate::tmux::utils::PaneProbe::Dead);
            } else {
                assert_eq!(result?, StartOutcome::Resumed);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !argv.exists() {
                    anyhow::ensure!(
                        std::time::Instant::now() < deadline,
                        "actual Pi child has not published argv"
                    );
                    std::thread::yield_now();
                }
                let args: Vec<String> = serde_json::from_slice(&std::fs::read(&argv)?)?;
                assert!(
                    args.windows(2)
                        .any(|pair| pair[0] == "--session"
                            && pair[1] == transcript.to_string_lossy()),
                    "{args:?}"
                );
                let pid = std::fs::read_to_string(&pid_file)?.parse::<u32>()?;
                let birth = crate::process::process_birth_identity(pid)?
                    .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
                assert!(crate::process::process_birth_is_live(pid, &birth)?);
                assert!(!input.exists());
                row.kill_clean_in(&storage)?;
            }
        }
        Ok(())
    }

    #[test]
    fn native_start_context_rejects_changed_selection_and_row_reuse() -> Result<()> {
        let original = Instance::new("preparation context", "/tmp/preparation-context");
        let admission = NativeStartAdmission::capture(&original, "unobserved".into(), None)?;
        let mut current = original.clone();
        current.lifecycle_generation += 1; // The admitted operation owns its reservation.
        current.title = "renamed display".into();
        current.status = Status::Error;
        admission.verify_context(&current)?;

        current.agent_session_id = Some("another-selected-conversation".into());
        let changed = admission.verify_context(&current).unwrap_err();
        assert_eq!(
            changed.downcast_ref::<LifecycleReservationError>(),
            Some(&LifecycleReservationError::Superseded)
        );
        let mut reused = original;
        reused.created_at += crate::time::Duration::seconds(1);
        let changed = admission.verify_context(&reused).unwrap_err();
        assert_eq!(
            changed.downcast_ref::<LifecycleReservationError>(),
            Some(&LifecycleReservationError::Superseded)
        );
        Ok(())
    }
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
    #[serial(hook_base)]
    fn fresh_publication_keeps_the_durable_cas_baseline() {
        use crate::session::instance::test_helpers::write_sidecar;
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        let _agent = install_fake_claude(temp.path(), "#!/bin/sh\nexec sleep 60\n");
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let (old, fresh) = (
            "11111111-2222-4333-8444-555555555555",
            "66666666-7777-4888-8999-aaaaaaaaaaaa",
        );
        let mut inst = Instance::new("fresh-publication", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = "fresh-publication".into();
        seed_claude_transcript(&mut inst, old);
        seed_claude_transcript(&mut inst.clone(), fresh);
        let binding = inst.resolve_native_execution(None).unwrap().binding;
        let launch_id = uuid::Uuid::new_v4().to_string();
        let directory = write_sidecar(&inst.id, old);
        let leaf = crate::hooks::session_id_leaf(Some(&launch_id)).unwrap();
        inst.active_execution = Some(ActiveExecution {
            launch_id: launch_id.clone(),
            binding,
            capture: Some(CaptureContext::Hooks(directory.join(leaf.as_ref()))),
            container: None,
            container_cwd: None,
        });
        let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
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
        crate::hooks::write_session_id_via_guard(&inst.id, fresh, Some(&launch_id)).unwrap();
        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(old)
        );
        assert_eq!(inst.capture_freshest_conversation().unwrap().sid, fresh);
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        let outcome = inst
            .finish_reserved_launch(
                &storage,
                None,
                ResumeLaunchOptions {
                    resume_policy: ResumeAttemptPolicy::Allow,
                    restart: true,
                    conversation_carry: None,
                },
                PreparedLaunchReservation {
                    generation,
                    revival: None,
                    start_admission: None,
                },
                Ok(()),
            )
            .unwrap();
        assert_eq!(outcome, StartOutcome::Resumed);
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.agent_session_id.as_deref(), Some(fresh));
        assert_eq!(
            stored.agent_session_binding.as_ref().unwrap().session_id,
            fresh
        );
        assert_ne!(
            stored.active_execution.as_ref().unwrap().launch_id,
            launch_id
        );
        assert_eq!(stored.active_execution, inst.active_execution);
        assert_eq!(
            inst.restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
                .unwrap(),
            StartOutcome::Resumed
        );
        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(fresh)
        );
        inst.kill_clean_in(&storage).unwrap();
    }

    #[test]
    #[serial]
    fn explicit_fresh_configuration_clears_opaque_wrapper_identity() {
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, wait_for_pane_command, TmuxTestSession,
        };
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let ready = temp.path().join("agent-ready");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$$\" > {}\nexec /bin/sleep 60\n",
            shell_escape(ready.to_str().unwrap())
        );
        let _agent = install_fake_claude(temp.path(), &script);
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let profile = "opaque-fresh-policy";
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "[session]\nauto_resume_on_restart=false\n").unwrap();
        let mut inst = Instance::new("opaque-fresh-policy", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = profile.into();
        let sid = "11111111-2222-4333-8444-555555555555";
        seed_claude_transcript(&mut inst, sid);
        inst.command = format!(
            "/bin/sh -c 'exec {}'",
            temp.path().join("bin/claude").display()
        );
        assert!(!inst.supports_native_resume());
        let before = inst.conversation_state();
        let storage = crate::session::Storage::new_unwatched(profile).unwrap();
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
        assert!(inst
            .restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
            .is_err());
        assert_eq!(only_pane_id(&name), pane);
        assert_eq!(pane_field(&pane, "#{pane_pid}"), process);
        assert_eq!(storage.load().unwrap()[0].conversation_state(), before);
        let outcome = inst
            .restart_with_resume_policy(None, true, ResumeAttemptPolicy::HonorAutoResumeSetting)
            .unwrap();
        assert_eq!(outcome, StartOutcome::Fresh);
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.agent_session_id, None);
        assert_eq!(stored.agent_session_binding, None);
        assert_eq!(stored.resume_intent, ResumeIntent::Default);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "opaque wrapper did not run its agent"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(crate::process::worker::is_pid_alive(pid));
        assert_ne!(pane_field(&only_pane_id(&name), "#{pane_pid}"), process);
        inst.kill_clean_in(&storage).unwrap();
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
                let refusal = error
                    .downcast_ref::<ManagedResumeRefused>()
                    .expect("managed resume must return its typed refusal");
                if intent == ResumeIntent::Default {
                    assert_eq!(refusal.0, expected);
                }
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
    #[serial]
    fn cleared_bare_wrapper_launch_does_not_invent_a_managed_identity() {
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path().to_path_buf()),
            ("CLAUDE_CONFIG_DIR", temp.path().join(".claude")),
        ]);
        let old = "11111111-2222-4333-8444-555555555555";
        for (label, failed_probe) in [("loop-breaker", true), ("policy", false)] {
            let profile = format!("bare-wrapper-cleared-{label}");
            let path =
                crate::session::config::profile_config::get_profile_config_path(&profile).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path,
                "[session]\nauto_resume_on_restart = false\n[session.agent_detect_as]\nwork-claude = \"claude\"\n"
            ).unwrap();
            let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
            let mut inst = Instance::new(label, temp.path().to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = "work-claude".into();
            inst.command = "work-claude".into();
            inst.agent_session_id = Some(old.into());
            inst.resume_probe_failed_sid = failed_probe.then(|| old.into());
            assert!(inst.execution_agent().is_err());
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();

            inst.apply_resume_policy(ResumeAttemptPolicy::HonorAutoResumeSetting)
                .unwrap();
            let expected = inst.apply_fresh_launch_intent();
            let prepared = inst.prepare_launch_command(expected.clone()).unwrap();
            assert!(inst.agent_session_id.is_none());
            assert!(!prepared.is_existing);
            let command = prepared.command.unwrap();
            assert!(!command.contains("--session-id"), "{command}");
            assert!(!command.contains("--resume"), "{command}");
            assert_eq!(
                inst.persist_session_id(&profile, &expected),
                SidPersistOutcome::Published
            );
            let row = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == inst.id)
                .unwrap();
            assert!(row.agent_session_id.is_none());
            assert_eq!(row.resume_probe_failed_sid, None);
            assert_eq!(row.resume_intent, ResumeIntent::Default);
            let expected = inst.conversation_state();
            let second = inst.prepare_launch_command(expected.clone()).unwrap();
            assert!(!second.is_existing);
            assert_eq!(inst.conversation_state(), expected);
            assert!(!second.command.unwrap().contains("--session-id"));

            for intent in [
                ResumeIntent::Use(old.into()),
                ResumeIntent::Fork { from: old.into() },
            ] {
                let mut explicit = row.clone();
                explicit.resume_intent = intent;
                assert!(explicit
                    .prepare_launch_command(explicit.conversation_state())
                    .is_err());
            }
        }
    }

    /// Pins the order inside `stop_carry_and_prepare`: the launch command is
    /// built from whether the incoming account's transcript exists, so the
    /// carry has to have published it by then. Preparing first yields
    /// `--session-id <sid>` on an id the agent rejects as already in use once
    /// the carry creates the transcript (#3399, #4030).
    #[test]
    #[serial]
    fn carry_runs_before_the_launch_command_picks_its_resume_flag() {
        const SID: &str = "11111111-2222-3333-4444-555555555555";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let stub = tempdir().unwrap();
        let _claude = install_fake_claude(stub.path(), "#!/bin/sh\nexit 1\n");
        let home = dirs::home_dir().expect("home");
        let app_dir = crate::session::get_app_dir().expect("app dir");
        std::fs::create_dir_all(&app_dir).expect("app dir");
        std::fs::write(
            app_dir.join("config.toml"),
            "[session.agent_detect_as]\n\
             claude-1 = \"claude\"\n\
             claude-2 = \"claude\"\n\
             \n\
             [session.agent_config_dir]\n\
             claude-1 = \"~/dot-claude-1\"\n\
             claude-2 = \"~/dot-claude-2\"\n",
        )
        .expect("config");
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);

        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("project");
        let mut inst = Instance::new("t", project.to_str().unwrap());
        inst.tool = "claude-1".to_string();
        inst.detect_as = "claude".to_string();
        // The renamed-wrapper shape these per-account tools take: a bare token
        // the launch shell resolves, which keeps native resume available.
        inst.command = "claude".to_string();
        inst.agent_session_id = Some(SID.to_string());

        // The outgoing account holds the conversation, the incoming one does not.
        let encoded = crate::session::capture::encode_claude_project_path(
            &crate::session::capture::canonicalize_or_raw(project.to_str().unwrap())
                .to_string_lossy(),
        );
        let seeded = home.join("dot-claude-1").join("projects").join(&encoded);
        std::fs::create_dir_all(&seeded).expect("seed dir");
        std::fs::write(seeded.join(format!("{SID}.jsonl")), "conversation\n").expect("seed");
        inst.agent_session_binding =
            Some(inst.asserted_resume_binding(SID, None).expect("binding"));

        let carry = match crate::session::conversation_carry::classify(&inst, &profile, "claude-2")
        {
            crate::session::conversation_carry::ToolSwap::KeepConversation(Some(carry)) => carry,
            other => panic!("expected a planned carry, got {other:?}"),
        };
        inst.swap_account("claude-2");
        let expected = inst.conversation_state();
        let prepared = inst
            .stop_carry_and_prepare(false, Some(carry), expected)
            .expect("prepare");

        assert!(
            prepared.is_existing,
            "the carried transcript must be visible when the flag is chosen"
        );
        assert!(
            prepared
                .command
                .as_deref()
                .is_some_and(|command| command.contains(&format!("--resume {SID}"))),
            "expected --resume on the carried conversation, got: {:?}",
            prepared.command
        );
        let resumed = inst
            .resolve_native_execution(inst.conversation_target())
            .expect("execution");
        assert_eq!(
            resumed.binding.stores.first(),
            Some(&home.join("dot-claude-2").canonicalize().unwrap()),
            "account swap must consume target store"
        );
    }
    /// A sandboxed resume is watched past the host's 2 s grace until its agent's screen reads
    /// idle. Each fake lives until the test ends it, so rows assert order, not timing: the
    /// sandboxed agent dies only once the probe has watched past the host's grace.
    #[test]
    #[serial]
    fn a_sandboxed_resume_is_watched_until_its_screen_reads_idle() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        const LIVES: &str = "exec cat";
        const PROMPT: &str = "printf '%s\\n%s\\n%s\\n' ──────── '❯ ' ────────; exec cat";
        // (script, sandboxed, end the agent once the probe is past the host grace, want, whether the
        // probe accepted an idle screen rather than waiting out its deadline, a pinned fresh launch)
        for (script, sandboxed, end_past_grace, want, read_idle, pinned) in [
            (LIVES, true, true, ProbeResult::Dead, false, false),
            (LIVES, false, false, ProbeResult::Alive, false, false),
            (PROMPT, true, false, ProbeResult::Alive, true, false),
            (LIVES, true, true, ProbeResult::Dead, false, true),
        ] {
            READ_IDLE.with(|seen| seen.set(false));
            let mut inst = Instance::new("probe-idle", "/tmp");
            inst.tool = "claude".to_string();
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
                "{script} sandboxed={sandboxed} pinned={pinned}"
            );
            assert_eq!(
                ended.get(),
                end_past_grace,
                "{script} sandboxed={sandboxed}"
            );
            assert_eq!(
                READ_IDLE.with(std::cell::Cell::get),
                read_idle,
                "{script} sandboxed={sandboxed}: idle accepted"
            );
            PAST_GRACE_OBSERVER.with(|slot| slot.borrow_mut().take());
        }
    }

    /// The container watch runs only for an agent whose screen can read idle; for any other it
    /// could end only at its deadline. Deadline zero, so a watch polls once and nothing is timed.
    #[test]
    #[serial]
    fn a_sandboxed_resume_is_watched_only_where_its_screen_can_read_idle() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        const CONFIGURED: &str = "configured-rules-probe";
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take(CONFIGURED);
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_rules = vec![crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Running,
            contains: Some("never-on-screen".to_string()),
            regex: None,
        }];
        crate::tmux::status_rules::install_from_config(CONFIGURED, &config);
        // (tool, profile, watched)
        let rows = [
            ("antigravity", "", false),
            ("copilot", "", false),
            ("droid", "", false),
            ("gemini", "", false),
            ("omp", "", false),
            ("opencode", "", false),
            ("pi", "", false),
            ("qwen", "", false),
            ("vibe", "", false),
            ("claude", CONFIGURED, false),
            ("claude", "", true),
            ("codex", "", true),
            ("cursor", "", true),
            ("hermes", "", true),
        ];
        let mut wrong = Vec::new();
        for (tool, profile, watched) in rows {
            READ_IDLE.with(|seen| seen.set(false));
            let mut inst = Instance::new("probe-idle", "/tmp");
            inst.tool = tool.to_string();
            inst.source_profile = profile.to_string();
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
            let mut args: Vec<String> = ["new-session", "-d", "-s", &name, "-x", "80", "-y", "24"]
                .map(String::from)
                .into();
            args.extend(["sh".to_string(), "-c".to_string(), "exec cat".to_string()]);
            crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
            crate::tmux::utils::append_remain_on_exit_args(&mut args, &name);
            assert!(crate::tmux::tmux_command()
                .args(args)
                .status()
                .unwrap()
                .success());
            crate::tmux::refresh_session_cache();
            let pane = crate::tmux::first_pane_id(&name).unwrap();
            let probe = inst.screen_reads_idle(&crate::tmux::Session::from_name(&name), &pane);
            let read_idle = READ_IDLE.with(std::cell::Cell::get);
            if probe.is_some() != watched || read_idle {
                wrong.push(format!(
                    "{tool} {profile:?}: {probe:?}, read idle {read_idle}"
                ));
            }
        }
        assert!(wrong.is_empty(), "wrongly watched: {wrong:#?}");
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

    fn owned_probe_fields(output: &std::process::Output) -> (&str, [&str; 10]) {
        let text = std::str::from_utf8(&output.stdout).unwrap().trim_end();
        let (length, data) = text.split_once('|').unwrap();
        let (socket, suffix) = data.split_at(length.parse().unwrap());
        let mut parts = suffix.strip_prefix('|').unwrap().splitn(10, '|');
        (socket, std::array::from_fn(|_| parts.next().unwrap()))
    }

    fn replace_owned_probe_fields(
        output: &mut std::process::Output,
        replacements: &[(usize, &str)],
    ) {
        let (socket, mut fields) = owned_probe_fields(output);
        for &(index, value) in replacements {
            fields[index] = value;
        }
        output.stdout = format!("{}|{socket}|{}\n", socket.len(), fields.join("|")).into_bytes();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    #[serial(hook_base)]
    fn outer_launch_probe_preserves_unknown_runtime() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};
        use crate::tmux::test_helpers::{only_pane_id, pane_field};
        use crate::tmux::utils::owned_probe_test_support::Observer;
        use std::cell::{Cell, RefCell};
        use std::os::unix::process::ExitStatusExt;
        use std::rc::Rc;

        struct CaseContext {
            resumed: bool,
            fault: &'static str,
        }
        impl Drop for CaseContext {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    eprintln!(
                        "probe fixture flavor={} fault={}",
                        if self.resumed {
                            "resumed"
                        } else {
                            "fresh-pinned"
                        },
                        self.fault
                    );
                }
            }
        }

        if !crate::tmux::test_helpers::tmux_available() {
            return;
        }
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        for resumed in [true, false] {
            for fault in [
                "lookup_timeout",
                "pane_timeout",
                "failed",
                "malformed",
                "expiry",
                "cached_absence",
                "superseded",
                "same_sid_assertion",
                "concurrent_status",
                "replacement",
                "rename_only",
                "dead_recheck_timeout",
                "dead_recheck_malformed",
                "dead_recheck_owner",
                "dead_recheck_status",
                "dead_recheck_marked",
                "dead_remove_timeout",
                "server_changed",
                "pane_pid_missing",
                "dead_pid_changed",
                "dead",
                "absence",
            ] {
                if !resumed && fault == "dead_recheck_marked" {
                    continue;
                }
                let _case = CaseContext { resumed, fault };
                let logs = crate::session::test_support::LogCapture::start();
                let dead_first = fault == "dead" || fault.starts_with("dead_");
                let expects_peer_publication = matches!(fault, "superseded" | "dead_recheck_owner");
                let root = tempdir().unwrap();
                let _app = crate::session::test_support::isolate_app_dir_at(root.path());
                let _native_helper = crate::session::instance::test_helpers::frozen_test_helper(
                    root.path(),
                    concat!(
                        module_path!(),
                        "::outer_launch_probe_preserves_unknown_runtime"
                    ),
                );
                let _env = isolate_resume_environment(root.path());
                let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
                crate::session::config::update_config(|config| {
                    config.systemd.enabled = false;
                    config.session.smart_rename = false;
                })
                .unwrap();
                let project = root.path().join("project");
                std::fs::create_dir(&project).unwrap();
                let argv = root.path().join("argv");
                let native_ready = root.path().join("native.pid");
                let pending_ready = root.path().join("native.pid.tmp");
                let script = format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nprintf '%s\\n' \"$$\" > {}\nmv {} {}\n{}\n",
                    shell_escape(&argv.to_string_lossy()),
                    shell_escape(&pending_ready.to_string_lossy()),
                    shell_escape(&pending_ready.to_string_lossy()),
                    shell_escape(&native_ready.to_string_lossy()),
                    if dead_first {
                        "exit 1"
                    } else {
                        "exec sleep 60"
                    }
                );
                let _agent = install_fake_claude(root.path(), &script);
                let mut instance = Instance::new("probe safety", project.to_str().unwrap());
                instance.tool = "claude".into();
                instance.command = "claude".into();
                instance.source_profile = "probe-safety".into();
                if resumed {
                    seed_claude_transcript(&mut instance, SID);
                } else {
                    std::fs::create_dir_all(root.path().join(".claude")).unwrap();
                    instance.agent_session_id = Some(SID.into());
                }
                let owned_generation = instance.lifecycle_generation + 1;
                let storage =
                    crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
                storage
                    .update(|rows, _| {
                        rows.push(instance.clone());
                        Ok(())
                    })
                    .unwrap();
                let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
                let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
                let sentinel =
                    crate::tmux::test_helpers::TmuxTestSession::new("probe-absence-sentinel");
                if fault == "absence" {
                    crate::tmux::Session::from_name(sentinel.name())
                        .create(
                            project.to_str().unwrap(),
                            Some("exec sleep 60"),
                            &instance.source_profile,
                        )
                        .unwrap();
                }
                let snapshot = Rc::new(RefCell::new(None));
                let seen = snapshot.clone();
                let canonical_snapshot = Rc::new(RefCell::new(None));
                let canonical_seen = canonical_snapshot.clone();
                let cache = Rc::new(RefCell::new(None));
                let force_cache = cache.clone();
                let old_pane = Rc::new(RefCell::new(None));
                let old_pane_guard = old_pane.clone();
                let peer = Rc::new(RefCell::new(None));
                let peer_pane = peer.clone();
                let _finalize = FinalizeObserver::install(
                    instance.id.clone(),
                    move |row, phase| {
                        if !matches!(phase, FinalizePhase::After) {
                            return;
                        }
                        let pane = only_pane_id(&name);
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        let native_pid =
                            loop {
                                if let Some(pid) = std::fs::read_to_string(&native_ready)
                                    .ok()
                                    .and_then(|text| text.trim().parse::<u32>().ok())
                                {
                                    break pid;
                                }
                                assert!(std::time::Instant::now() < deadline,
                                "fake Agent did not publish PID/argv receipt; pane output: {:?}",
                                crate::tmux::Session::from_name(&name).capture_pane(30));
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            };
                        let native_birth = if dead_first {
                            while pane_field(&pane, "#{pane_dead}") != "1" {
                                assert!(std::time::Instant::now() < deadline,
                                    "fake Agent {native_pid} was invoked but pane stayed live; native alive={}; pane output: {:?}",
                                    crate::process::worker::is_pid_alive(native_pid),
                                    crate::tmux::Session::from_name(&name).capture_pane(30));
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                            None
                        } else {
                            let birth = crate::process::process_birth_identity(native_pid)
                                .unwrap()
                                .expect("invoked fake Agent has a process birth");
                            assert!(
                                crate::process::process_birth_is_live(native_pid, &birth).unwrap()
                            );
                            assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
                            Some(birth)
                        };
                        let args = std::fs::read_to_string(&argv).unwrap();
                        let args: Vec<_> = args.lines().collect();
                        let selector = if resumed { "--resume" } else { "--session-id" };
                        assert!(
                            args.windows(2).any(|pair| pair == [selector, SID]),
                            "{args:?}"
                        );
                        let canonical = crate::session::Storage::new_unwatched(&row.source_profile)
                            .unwrap()
                            .load()
                            .unwrap()
                            .into_iter()
                            .find(|stored| stored.id == row.id)
                            .unwrap();
                        assert_eq!(canonical.lifecycle_generation, owned_generation);
                        *canonical_seen.borrow_mut() = Some(canonical);
                        if fault == "cached_absence" {
                            let guard = crate::tmux::SessionCacheGuard::capture();
                            guard.force_present(&[]);
                            *force_cache.borrow_mut() = Some(guard);
                        }
                        *seen.borrow_mut() = Some((
                            row.clone(),
                            pane.clone(),
                            pane_field(&pane, "#{pane_pid}"),
                            native_pid,
                            native_birth,
                        ));
                        if fault == "absence" {
                            let output = crate::tmux::tmux_command()
                                .args(["kill-session", "-t", &name])
                                .output()
                                .unwrap();
                            assert!(output.status.success());
                        }
                        if matches!(fault, "replacement" | "rename_only") {
                            let old_name = if fault == "rename_only" {
                                crate::tmux::Session::generate_name(&row.id, "renamed probe")
                            } else {
                                format!("{name}_old")
                            };
                            *old_pane_guard.borrow_mut() = Some(
                                crate::tmux::test_helpers::TmuxTestSession::from_name(&old_name),
                            );
                            let renamed = crate::tmux::tmux_command()
                                .args(["rename-session", "-t", &name, &old_name])
                                .output()
                                .unwrap();
                            assert!(renamed.status.success());
                            if fault == "replacement" {
                                let output = crate::tmux::tmux_command()
                                    .args(["new-session", "-d", "-s", &name, "exec sleep 60"])
                                    .output()
                                    .unwrap();
                                assert!(output.status.success());
                                let replacement = only_pane_id(&name);
                                let peer_pid = pane_field(&replacement, "#{pane_pid}");
                                let peer_birth = crate::process::process_birth_identity(
                                    peer_pid.parse().unwrap(),
                                )
                                .unwrap()
                                .expect("replacement pane process has a birth");
                                assert!(crate::process::process_birth_is_live(
                                    peer_pid.parse().unwrap(),
                                    &peer_birth
                                )
                                .unwrap());
                                *peer_pane.borrow_mut() =
                                    Some((name.clone(), replacement.clone(), peer_pid, peer_birth));
                            }
                        }
                    },
                );
                let observed = Rc::new(Cell::new(0usize));
                let observed_query = observed.clone();
                let profile = instance.source_profile.clone();
                let id = instance.id.clone();
                let peer_publication = Rc::new(RefCell::new(None));
                let injected_peer = peer_publication.clone();
                let _observation = Observer::install(move |output| {
                    let sample = observed_query.get() + 1;
                    observed_query.set(sample);
                    match fault {
                        "pane_pid_missing" | "dead_pid_changed" => {
                            let other_pid = std::process::id().to_string();
                            replace_owned_probe_fields(
                                output,
                                &[(
                                    2,
                                    if fault == "pane_pid_missing" {
                                        ""
                                    } else {
                                        &other_pid
                                    },
                                )],
                            );
                        }
                        "dead_recheck_timeout" if sample == 1 => {
                            PROBE_COMMANDS.with(|commands| commands.set(Some(0)));
                        }
                        "dead_recheck_malformed" if sample == 2 => {
                            output.stdout = b"not a pane observation\n".to_vec();
                        }
                        "dead_recheck_marked" => {
                            if sample == 1 {
                                assert_eq!(owned_probe_fields(output).1[4], "1");
                                crate::session::Storage::new_unwatched(&profile)
                                    .unwrap()
                                    .update(|rows, _| {
                                        rows.iter_mut()
                                            .find(|row| row.id == id)
                                            .unwrap()
                                            .resume_probe_failed_sid = Some(SID.into());
                                        Ok(())
                                    })
                                    .unwrap();
                            } else if sample == 2 {
                                output.stdout = b"not a pane observation\n".to_vec();
                            }
                        }
                        "dead_recheck_owner" | "dead_recheck_status" | "dead_remove_timeout"
                            if sample == 2 =>
                        {
                            crate::session::Storage::new_unwatched(&profile)
                                .unwrap()
                                .update(|rows, _| {
                                    let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                                    row.status = Status::Running;
                                    if fault == "dead_recheck_owner" {
                                        assert_eq!(row.lifecycle_generation, owned_generation);
                                        row.lifecycle_generation = owned_generation + 1;
                                        row.lifecycle_reservation = None;
                                        *injected_peer.borrow_mut() = Some((
                                            row.lifecycle_generation,
                                            row.lifecycle_reservation.clone(),
                                            row.conversation_state(),
                                            row.resume_probe_failed_sid.clone(),
                                        ));
                                    }
                                    Ok(())
                                })
                                .unwrap();
                            if fault == "dead_recheck_status" {
                                output.stdout = b"not a pane observation\n".to_vec();
                            } else if fault == "dead_remove_timeout" {
                                crate::tmux::utils::owned_probe_test_support::expire_removal();
                            }
                        }
                        "failed" => {
                            output.status = std::process::ExitStatus::from_raw(1 << 8);
                            output.stderr = b"private tmux transport diagnostic".to_vec();
                        }
                        "malformed" => output.stdout = b"not a pane observation\n".to_vec(),
                        "server_changed" => {
                            let other_pid = std::process::id().to_string();
                            replace_owned_probe_fields(output, &[(3, &other_pid)]);
                        }
                        "expiry" => {
                            replace_owned_probe_fields(output, &[(8, "sh"), (9, "")]);
                        }
                        "superseded" | "same_sid_assertion" | "concurrent_status" => {
                            if sample != 1 {
                                return;
                            }
                            crate::session::Storage::new_unwatched(&profile)
                                .unwrap()
                                .update(|rows, _| {
                                    let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                                    row.status = Status::Running;
                                    if fault == "superseded" {
                                        assert_eq!(row.lifecycle_generation, owned_generation);
                                        row.lifecycle_generation = owned_generation + 1;
                                        row.lifecycle_reservation = None;
                                        row.resume_probe_failed_sid = Some(SID.into());
                                        *injected_peer.borrow_mut() = Some((
                                            row.lifecycle_generation,
                                            row.lifecycle_reservation.clone(),
                                            row.conversation_state(),
                                            row.resume_probe_failed_sid.clone(),
                                        ));
                                    } else if fault == "same_sid_assertion" {
                                        row.resume_intent = ResumeIntent::Use(SID.into());
                                        row.resume_binding = row.agent_session_binding.clone();
                                        row.resume_probe_failed_sid = Some(SID.into());
                                    }
                                    Ok(())
                                })
                                .unwrap();
                            if fault == "concurrent_status" {
                                output.stdout = b"not a pane observation\n".to_vec();
                            }
                        }
                        _ => {}
                    }
                });
                let _settings = ProbeSettings::install(
                    match fault {
                        "lookup_timeout" => Some(0),
                        "pane_timeout" => Some(1),
                        _ => None,
                    },
                    (fault == "expiry").then_some(std::time::Duration::ZERO),
                );
                let released = Rc::new(Cell::new(0));
                let releases = released.clone();
                let _release = crate::process::systemd::release_probe::install(move |_| {
                    releases.set(releases.get() + 1)
                });
                let result = if fault == "lookup_timeout" {
                    match instance.ensure_pane_ready_with_size(None) {
                        Ok(EnsureReadyOutcome::Indeterminate { cause }) => {
                            Ok(StartOutcome::Indeterminate { cause })
                        }
                        other => panic!("Ensure must refuse uncertain readiness: {other:?}"),
                    }
                } else if fault == "pane_timeout" {
                    let result = crate::session::restart::perform_restart(
                        crate::session::restart::RestartRequest {
                            session_id: instance.id.clone(),
                            instance,
                            size: None,
                            skip_on_launch: true,
                            bound_hooks: false,
                            discard_sandbox_container: false,
                            conversation_carry: None,
                        },
                    );
                    instance = *result.instance;
                    result.outcome.map_err(anyhow::Error::msg)
                } else {
                    instance.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
                };
                let (before, pane, pid, native_pid, native_birth) = snapshot
                    .borrow_mut()
                    .take()
                    .expect("real outer finalizer ran");
                if !matches!(
                    fault,
                    "lookup_timeout" | "pane_timeout" | "replacement" | "rename_only" | "absence"
                ) {
                    assert!(
                        observed.get() > 0,
                        "fault must follow a real exact-pane observation"
                    );
                }
                if fault.starts_with("dead_recheck_") || fault == "dead_remove_timeout" {
                    assert_eq!(
                        observed.get(),
                        if fault == "dead_recheck_timeout" {
                            1
                        } else {
                            2
                        },
                        "fault must occur after the first confirmed-dead observation"
                    );
                }
                if matches!(fault, "dead" | "absence") {
                    if resumed {
                        assert_eq!(
                            result.unwrap(),
                            StartOutcome::ResumeFailed { sid: SID.into() }
                        );
                    } else {
                        assert!(result.is_err());
                    }
                    assert!(!instance.tmux_session().unwrap().exists_live());
                    let stored = storage.load().unwrap().remove(0);
                    assert_eq!(
                        stored.resume_probe_failed_sid.as_deref(),
                        resumed.then_some(SID)
                    );
                    assert_eq!(released.get(), 1);
                    continue;
                }
                let stored = storage.load().unwrap().remove(0);
                let canonical_before = canonical_snapshot
                    .borrow_mut()
                    .take()
                    .expect("real canonical publication observed before fault injection");
                assert_eq!(pane_field(&pane, "#{pane_pid}"), pid);
                if let Some(birth) = native_birth.as_ref() {
                    assert!(
                        crate::process::process_birth_is_live(native_pid, birth).unwrap(),
                        "the same invoked fake Agent must survive without replacement"
                    );
                }
                assert_eq!(
                    pane_field(&pane, "#{pane_dead}"),
                    if dead_first { "1" } else { "0" }
                );
                if fault == "same_sid_assertion" {
                    assert_eq!(stored.agent_session_id.as_deref(), Some(SID));
                    assert_eq!(stored.resume_intent, ResumeIntent::Use(SID.into()));
                    assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(SID));
                } else {
                    assert_eq!(
                        stored.conversation_state(),
                        canonical_before.conversation_state()
                    );
                    assert_eq!(
                        stored.resume_probe_failed_sid.as_deref(),
                        if fault == "superseded"
                            || fault == "dead_recheck_marked"
                            || (fault == "dead_remove_timeout" && resumed)
                        {
                            Some(SID)
                        } else {
                            canonical_before.resume_probe_failed_sid.as_deref()
                        }
                    );
                }
                assert_eq!(stored.active_execution, canonical_before.active_execution);
                assert_eq!(stored.terminal_scopes, canonical_before.terminal_scopes);
                assert_eq!(
                    stored.lifecycle_generation,
                    canonical_before.lifecycle_generation + u64::from(expects_peer_publication)
                );
                assert!(stored.lifecycle_reservation.is_none());
                assert_eq!(instance.capture_started_at, before.capture_started_at);
                assert_eq!(released.get(), 0);
                let transcript = root
                    .path()
                    .join(".claude")
                    .join("projects")
                    .join(crate::session::capture::encode_claude_project_path(
                        project.canonicalize().unwrap().to_str().unwrap(),
                    ))
                    .join(format!("{SID}.jsonl"));
                if resumed {
                    assert_eq!(std::fs::read_to_string(transcript).unwrap(), "seed\n");
                } else {
                    assert!(!transcript.exists());
                }
                if matches!(
                    fault,
                    "superseded"
                        | "same_sid_assertion"
                        | "concurrent_status"
                        | "dead_recheck_owner"
                        | "dead_recheck_status"
                        | "dead_remove_timeout"
                ) {
                    assert_eq!(stored.status, Status::Running);
                }
                if let Some((name, peer_pane, peer_pid, peer_birth)) = peer.borrow().as_ref() {
                    assert_ne!(*peer_pane, pane);
                    assert_eq!(only_pane_id(name), *peer_pane);
                    assert_eq!(pane_field(peer_pane, "#{pane_pid}"), *peer_pid);
                    assert_eq!(pane_field(peer_pane, "#{pane_dead}"), "0");
                    assert!(crate::process::process_birth_is_live(
                        peer_pid.parse().unwrap(),
                        peer_birth
                    )
                    .unwrap());
                }
                assert!(std::sync::Arc::ptr_eq(
                    instance
                        .capture_poller
                        .handle()
                        .expect("capture remains installed"),
                    before
                        .capture_poller
                        .handle()
                        .expect("finalizer installed capture"),
                ));
                if !dead_first {
                    assert!(instance.capture_poller.is_running());
                }
                // The independently executed fixture write, not the subject's result or its
                // final generation alone, determines whether publication authority was lost.
                let peer_publication = peer_publication.borrow_mut().take();
                assert_eq!(peer_publication.is_some(), expects_peer_publication);
                if let Some((generation, reservation, conversation, marker)) = peer_publication {
                    assert_eq!(stored.lifecycle_generation, generation);
                    assert_eq!(stored.lifecycle_reservation, reservation);
                    assert_eq!(stored.conversation_state(), conversation);
                    assert_eq!(stored.resume_probe_failed_sid, marker);
                    let error = result.expect_err("the foreign publication forbids finalization");
                    let pending = error
                        .downcast_ref::<LaunchFinalizationPending>()
                        .expect("lost ownership retains explicit finalization debt");
                    assert_eq!(pending.generation, canonical_before.lifecycle_generation);
                    assert_eq!(pending.cause, LaunchIndeterminateCause::OwnershipUnproven);
                    assert!(
                        matches!(
                            error.downcast_ref::<LifecycleReservationError>(),
                            Some(LifecycleReservationError::Superseded)
                        ),
                        "{error:#}"
                    );
                } else {
                    let outcome = result.unwrap();
                    if fault == "cached_absence" {
                        assert_eq!(
                            outcome,
                            if resumed {
                                StartOutcome::Resumed
                            } else {
                                StartOutcome::Fresh
                            }
                        );
                    } else {
                        let cause = match fault {
                            "lookup_timeout"
                            | "pane_timeout"
                            | "dead_recheck_timeout"
                            | "dead_remove_timeout" => LaunchIndeterminateCause::CommandTimedOut,
                            "expiry" => LaunchIndeterminateCause::StabilizationExpired,
                            "same_sid_assertion" | "replacement" | "rename_only"
                            | "server_changed" | "pane_pid_missing" | "dead_pid_changed" => {
                                LaunchIndeterminateCause::OwnershipUnproven
                            }
                            _ => LaunchIndeterminateCause::ObservationFailed,
                        };
                        assert_eq!(
                            outcome,
                            StartOutcome::Indeterminate { cause },
                            "private launch diagnostics:\n{}",
                            logs.contents()
                        );
                    }
                }
                instance.capture_poller.clear();
            }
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
                config.session.agent_status_hooks = false;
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

    fn isolate_resume_environment(
        root: &std::path::Path,
    ) -> crate::session::test_support::EnvGuard {
        let roots = vec![
            ("HOME", root.to_path_buf()),
            ("XDG_CONFIG_HOME", root.join(".config")),
            ("CLAUDE_CONFIG_DIR", root.join(".claude")),
        ];
        let guard = crate::session::test_support::EnvGuard::set(&roots);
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

    fn dead_resume_fixture(inst: &Instance) -> crate::tmux::test_helpers::TmuxTestSession {
        use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_dead, TmuxTestSession};
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let guard = TmuxTestSession::from_name(name.clone());
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "true",
                ";",
                "set-option",
                "-p",
                "-t",
                &name,
                "remain-on-exit",
                "on",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        wait_for_pane_dead(&only_pane_id(&name));
        crate::tmux::refresh_session_cache();
        guard
    }

    #[test]
    #[serial]
    fn a_native_launch_records_the_executable_it_ran() {
        const PROFILE: &str = "launch-executable";
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let _claude = install_fake_claude(temp.path(), "#!/bin/sh\nsleep 30\n");
        let mut inst = Instance::new("launch-executable", project.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.command = "claude".to_string();
        inst.source_profile = PROFILE.to_string();
        let storage = crate::session::storage::Storage::new_unwatched(PROFILE).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name);

        inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();

        let recorded = inst.launch_executable.clone().expect("recorded on the row");
        assert!(recorded.is_absolute());
        assert_eq!(recorded.file_name().unwrap(), "claude");
        let rows = storage.load().unwrap();
        let row = rows.iter().find(|row| row.id == inst.id).unwrap();
        assert_eq!(row.launch_executable.as_deref(), Some(recorded.as_path()));
    }

    #[test]
    #[serial]
    fn start_with_resume_fallback_uses_launch_sid_for_probe_decision() {
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};
        const PROFILE: &str = "launch-sid-probe";
        const LAUNCHED_SID: &str = "11111111-1111-1111-1111-111111111111";
        const PEER_SID: &str = "22222222-2222-2222-2222-222222222222";

        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let argv_path = temp.path().join("argv");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 1\n",
            shell_escape(&argv_path.to_string_lossy())
        );
        let _claude = install_fake_claude(temp.path(), &script);
        let mut inst = Instance::new("launch-sid-probe", project.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.command = "claude".to_string();
        inst.source_profile = PROFILE.to_string();
        inst.agent_session_id = Some(LAUNCHED_SID.to_string());
        seed_claude_transcript(&mut inst, LAUNCHED_SID);
        let storage = crate::session::storage::Storage::new_unwatched(PROFILE).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name.clone());
        let finalized = std::rc::Rc::new(std::cell::Cell::new(false));
        let finalized_in_observer = finalized.clone();
        let retained_capture =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let _observer = FinalizeObserver::install(inst.id.clone(), move |instance, phase| {
            match phase {
                FinalizePhase::Before => {
                    let pane = crate::tmux::test_helpers::only_pane_id(&tmux_name);
                    crate::tmux::test_helpers::wait_for_pane_dead(&pane);
                    let argv = std::fs::read_to_string(&argv_path).unwrap();
                    let args: Vec<_> = argv.lines().collect();
                    assert!(
                        args.windows(2)
                            .any(|pair| pair == ["--resume", LAUNCHED_SID]),
                        "actual agent argv: {args:?}"
                    );
                    assert_eq!(instance.agent_session_id.as_deref(), Some(LAUNCHED_SID));
                    let peer_storage =
                        crate::session::storage::Storage::new_unwatched(PROFILE).unwrap();
                    peer_storage
                        .update(|rows, _| {
                            let row = rows.iter_mut().find(|row| row.id == instance.id).unwrap();
                            row.agent_session_id = Some(PEER_SID.to_string());
                            row.active_execution = instance.active_execution.clone();
                            row.active_execution
                                .as_mut()
                                .unwrap()
                                .launch_id
                                .push_str("-retained");
                            row.capture_started_at = Some(retained_capture);
                            row.launch_executable = Some("/bin/sh".into());
                            Ok(())
                        })
                        .unwrap();
                }
                FinalizePhase::After => {
                    assert_eq!(instance.agent_session_id.as_deref(), Some(PEER_SID), "real finalize CAS skip must reload peer identity before producing the launch outcome");
                    finalized_in_observer.set(true);
                }
            }
        });
        let outcome = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert!(finalized.get(), "native launch must reach finalization");
        assert_eq!(
            outcome,
            StartOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::OwnershipUnproven,
            }
        );
        let rows = storage.load().unwrap();
        let row = rows.iter().find(|row| row.id == inst.id).unwrap();
        assert_eq!(row.agent_session_id.as_deref(), Some(PEER_SID));
        assert_eq!(row.capture_started_at, Some(retained_capture));
        assert_eq!(
            row.launch_executable.as_deref(),
            Some(std::path::Path::new("/bin/sh"))
        );
        assert!(row
            .active_execution
            .as_ref()
            .unwrap()
            .launch_id
            .ends_with("-retained"));
        assert_eq!(
            row.resume_probe_failed_sid, None,
            "failure of A must not mark the peer's B as failed"
        );
        assert!(inst.tmux_session().unwrap().exists_live());
    }

    #[test]
    #[serial]
    fn missing_probe_owner_preserves_even_a_dead_pane() {
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let mut inst = Instance::new("missing-probe-owner", "/tmp/test");
        inst.tool = "claude".to_string();
        inst.source_profile = "missing-probe-owner".to_string();
        let launched_sid = "11111111-1111-1111-1111-111111111111";
        inst.agent_session_id = Some(launched_sid.to_string());
        let storage =
            crate::session::storage::Storage::new_unwatched(&inst.source_profile).unwrap();
        let _pane = dead_resume_fixture(&inst);
        for launch in [
            LaunchSidOutcome::Existing {
                sid: launched_sid.to_owned(),
            },
            LaunchSidOutcome::Fresh {
                pinned_prior_sid: None,
            },
        ] {
            let result = inst
                .finish_resume_launch(
                    launch,
                    &storage,
                    0,
                    &LaunchProbe {
                        tmux_session: String::new(),
                        pane: None,
                        expected: inst.conversation_state(),
                    },
                )
                .unwrap();
            assert_eq!(
                result,
                StartOutcome::Indeterminate {
                    cause: LaunchIndeterminateCause::OwnershipUnproven
                }
            );
        }
        assert_eq!(inst.resume_probe_failed_sid, None);
        assert!(inst.tmux_session().unwrap().exists());
        assert!(inst.tmux_session().unwrap().is_pane_dead());
    }

    #[test]
    #[serial]
    fn restart_outcome_for_acp_session_is_fresh() {
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());

        let mut inst = Instance::new("acp_test", "/tmp/x");
        inst.view = crate::session::instance::View::Structured;
        inst.agent_session_id = Some("11111111-1111-1111-1111-111111111111".to_string());
        inst.tool = "claude".to_string();

        let outcome = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(outcome, StartOutcome::Fresh);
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
            ("11111111-1111-1111-1111-111111111111", "#!/bin/sh\nexit 1\n"),
            (
                "22222222-2222-2222-2222-222222222222",
                "#!/bin/sh\ncase \"$*\" in *22222222-2222-2222-2222-222222222222*) exit 1 ;; esac\nexec sleep 30\n",
            ),
        ] {
            let temp = tempdir().unwrap();
            let project_dir = temp.path().join("project");
            std::fs::create_dir_all(&project_dir).unwrap();
            let _env = isolate_resume_environment(temp.path());
            let storage = crate::session::storage::Storage::new_unwatched("fb-test").unwrap();

            let mut inst = Instance::new("fallback_test", project_dir.to_str().unwrap());
            inst.tool = "claude".to_string();
            inst.source_profile = "fb-test".to_string();
            let _fake_claude = install_fake_claude(temp.path(), script);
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
            let _ = crate::tmux::tmux_command()
                .args(["kill-session", "-t", &tmux_name])
                .output();
            let outcome = inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow);
            let _ = crate::tmux::tmux_command()
                .args(["kill-session", "-t", &tmux_name])
                .output();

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
            let loaded = storage.load().unwrap();
            let row = loaded.iter().find(|i| i.id == inst.id).expect("instance");
            assert_eq!(row.agent_session_id.as_deref(), Some(stale_sid));
            assert_eq!(row.resume_probe_failed_sid.as_deref(), Some(stale_sid));
        }
    }

    #[test]
    #[serial]
    fn moved_known_default_restart_probes_sid_without_rebinding_history() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let _claude = install_fake_claude(temp.path(), "#!/bin/sh\nexit 1\n");
        let before = temp.path().join("before");
        let after = temp.path().join("after");
        std::fs::create_dir_all(&before).unwrap();
        std::fs::create_dir_all(&after).unwrap();
        let profile = "moved-known-default-restart";
        let sid = "11111111-2222-4333-8444-555555555555";
        let mut inst = Instance::new("moved-known", before.to_str().unwrap());
        inst.source_profile = profile.into();
        inst.tool = "claude".into();
        inst.command = "claude".into();
        seed_claude_transcript(&mut inst, sid);
        let known = inst.agent_session_binding.clone();
        inst.project_path = after.to_str().unwrap().into();
        for intent in [
            ResumeIntent::Use(sid.into()),
            ResumeIntent::Fork { from: sid.into() },
        ] {
            let mut explicit = inst.clone();
            explicit.resume_intent = intent;
            explicit.resume_binding = known.clone();
            assert!(explicit
                .prepare_launch_command(explicit.conversation_state())
                .is_err());
        }
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        // The pane the failed resume discards has its scope released while
        // the launch reservation still fences a replacement.
        let held_at_release = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = std::rc::Rc::clone(&held_at_release);
        let _probe = crate::process::systemd::release_probe::install(move |id| {
            let held = crate::session::storage::Storage::new_unwatched(profile)
                .unwrap()
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .and_then(|row| row.lifecycle_reservation)
                .map(|reservation| reservation.op);
            seen.borrow_mut().push((id.to_string(), held));
        });
        let outcome = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(outcome, StartOutcome::ResumeFailed { sid: sid.into() });
        assert_eq!(
            *held_at_release.borrow(),
            [(inst.id.clone(), Some(LifecycleOperation::Launch))]
        );
        assert_eq!(inst.agent_session_binding, known);
        assert_eq!(inst.resume_probe_failed_sid.as_deref(), Some(sid));
        let saved = storage.load().unwrap();
        assert_eq!(saved[0].agent_session_binding, known);
        assert_eq!(saved[0].agent_session_id.as_deref(), Some(sid));
        assert_eq!(saved[0].resume_probe_failed_sid.as_deref(), Some(sid));
    }

    #[test]
    #[serial]
    fn restart_policy_honors_opt_out_and_prior_probe_failure() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let sid = "44444444-4444-4444-4444-444444444444";
        let calls = temp.path().join("native-calls");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> {}\ncase \"$*\" in *{sid}*) exit 1 ;; esac\nexec /bin/sleep 30\n",
            shell_escape(calls.to_str().unwrap()),
        );
        let _claude = install_fake_claude(temp.path(), &script);
        use ManagedResumeCause::{AutomaticResumeDisabled, PreviousProbeFailed};
        use ResumeAttemptPolicy::{Allow, Automatic, HonorAutoResumeSetting};
        for (index, (policy, auto_resume, failed_probe, direct, expected)) in [
            (
                HonorAutoResumeSetting,
                false,
                false,
                false,
                Ok(StartOutcome::Fresh),
            ),
            (
                HonorAutoResumeSetting,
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
                HonorAutoResumeSetting,
                true,
                true,
                true,
                Err(PreviousProbeFailed),
            ),
            (
                HonorAutoResumeSetting,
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
            match expected {
                Err(cause) => {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error
                            .downcast_ref::<ManagedResumeRefused>()
                            .map(|refusal| refusal.0),
                        Some(cause),
                        "case {index}: {error:#}",
                    );
                    let stored = storage.load().unwrap().remove(0);
                    assert_eq!(stored.conversation_state(), before);
                    assert_eq!(stored.lifecycle_generation, generation);
                    assert!(stored.lifecycle_reservation.is_none());
                    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "");
                    assert!(!inst.tmux_session().unwrap().exists_live());
                }
                Ok(expected) => {
                    assert_eq!(result.unwrap(), expected, "case {index}");
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let invoked = loop {
                        let recorded = std::fs::read_to_string(&calls).unwrap();
                        if !recorded.is_empty() {
                            break recorded;
                        }
                        assert!(std::time::Instant::now() < deadline, "Native did not start");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    };
                    let stored = storage.load().unwrap().remove(0);
                    if expected == StartOutcome::Fresh {
                        assert!(!invoked.contains(sid), "{invoked}");
                        assert_ne!(stored.agent_session_id.as_deref(), Some(sid));
                        assert_eq!(stored.resume_probe_failed_sid, None);
                    } else {
                        assert!(invoked.contains(sid), "{invoked}");
                        assert_eq!(stored.agent_session_id.as_deref(), Some(sid));
                        assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(sid));
                    }
                }
            }
            inst.kill_clean_in(&storage).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    #[serial(hook_base)]
    fn stale_shared_hook_status_cannot_authorize_a_new_execution_boot_shell() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        real_native_hook_case(
            false,
            concat!(
                module_path!(),
                "::stale_shared_hook_status_cannot_authorize_a_new_execution_boot_shell"
            ),
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    #[serial(hook_base)]
    fn refused_revival_restores_capture_before_the_next_native_publication() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        real_native_hook_case(
            true,
            concat!(
                module_path!(),
                "::refused_revival_restores_capture_before_the_next_native_publication"
            ),
        );
    }

    #[cfg(unix)]
    fn real_native_hook_case(capture_after_refusal: bool, test_name: &str) {
        use crate::tmux::test_helpers::{only_pane_id, pane_field};
        use std::io::Write;

        crate::tmux::test_helpers::require_tmux!();
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _native_helper =
            crate::session::instance::test_helpers::frozen_test_helper(root.path(), test_name);
        let _env = isolate_resume_environment(root.path());
        let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_status_hooks = true;
            config.session.smart_rename = false;
        })
        .unwrap();
        let mut instance = Instance::new("qualified-hook-owner", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "qualified-hook-owner".into();
        let directory = crate::hooks::dir_guard::hook_base_path().join(&instance.id);
        let command = root.path().join("actual-installed-status-command");
        let status_command = crate::hooks::status_command_for_event(
            crate::agents::HookStatus::Running,
            &[],
            crate::hooks::HookInstallTarget::Host,
            true,
        );
        std::fs::write(&command, &status_command).unwrap();
        let mode = root.path().join("producer-mode");
        let ready = root.path().join("producer-ready");
        let request = root.path().join("publish-next-id");
        let published = root.path().join("producer-publication");
        let births = root.path().join("native-births");
        std::fs::write(&mode, b"A").unwrap();
        let _agent = install_fake_claude(
            root.path(),
            &format!(
                r#"#!/bin/sh
case "$1" in --help|--version) exit 1 ;; esac
SID=
while [ "$#" -gt 0 ]; do
case "$1" in --resume|--session-id) shift; SID="$1" ;; esac
shift
done
[ -n "$SID" ] || exit 92
SOURCE="${{AOE_SESSION_SOURCE:?missing actual launch source}}"
D={directory}
mkdir -p "$D"; chmod 700 "$D"
printf %s "$SID" > "$D/session_id.$SOURCE"
MODE=$(cat {mode})
if [ "$MODE" = A ]; then
printf '{{"session_id":"%s"}}' "$SID" | sh {command}
fi
printf x >> {births}
printf '%s|%s|%s\n' "$$" "$SOURCE" "$SID" > {ready}.tmp
mv {ready}.tmp {ready}."$MODE"
while [ ! -e {request} ]; do sleep 0.01; done
NEXT=$(cat {request})
printf %s "$NEXT" > "$D/session_id.$SOURCE"
printf '%s|%s|%s\n' "$$" "$SOURCE" "$NEXT" > {published}.tmp
mv {published}.tmp {published}
exec sleep 60
"#,
                directory = shell_escape(&directory.to_string_lossy()),
                mode = shell_escape(&mode.to_string_lossy()),
                command = shell_escape(&command.to_string_lossy()),
                births = shell_escape(&births.to_string_lossy()),
                ready = shell_escape(&ready.to_string_lossy()),
                request = shell_escape(&request.to_string_lossy()),
                published = shell_escape(&published.to_string_lossy()),
            ),
        );
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        const NEXT: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
        seed_claude_transcript(&mut instance, SID);
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = instance.tmux_session().unwrap().name().to_owned();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        assert_eq!(
            instance.start_with_size_opts(None, true).unwrap(),
            LaunchSidOutcome::Existing { sid: SID.into() },
            "the real outgoing Native launch must resume the attested conversation"
        );
        let wait_publication = |path: &std::path::Path| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !path.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the real Agent did not publish {}",
                    path.display()
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let text = std::fs::read_to_string(path).unwrap();
            let fields: Vec<_> = text.trim().split('|').map(str::to_owned).collect();
            assert_eq!(fields.len(), 3);
            fields
        };
        let first = wait_publication(&ready.with_extension("A"));
        assert_eq!(first[2], SID);
        assert_eq!(
            first[1],
            instance.active_execution.as_ref().unwrap().launch_id
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("status")).unwrap(),
            "running"
        );
        let original_pane = only_pane_id(&name);
        if capture_after_refusal {
            assert!(
                instance.capture_poller.is_running(),
                "the outgoing watcher must actually run"
            );
            let (peer, peer_pid, peer_birth) = add_live_probe_peer(&original_pane);
            let outcome = instance
                .restart_with_resume_policy(None, false, ResumeAttemptPolicy::Allow)
                .unwrap();
            assert!(matches!(outcome, StartOutcome::Indeterminate { .. }));
            assert!(crate::process::process_birth_is_live(peer_pid, &peer_birth).unwrap());
            assert_eq!(pane_field(&peer, "#{pane_dead}"), "0");
            let mut next_history: Instance =
                serde_json::from_value(serde_json::to_value(&instance).unwrap()).unwrap();
            next_history.source_profile = instance.source_profile.clone();
            seed_claude_transcript(&mut next_history, NEXT);
            std::fs::write(&request, NEXT).unwrap();
            let publication = wait_publication(&published);
            assert_eq!(
                publication[0], first[0],
                "the same preserved Native producer publishes"
            );
            assert_eq!(publication[1], first[1]);
            assert_eq!(publication[2], NEXT);
            assert!(instance.capture_poller.is_running(),
                "the refused public revival must restore the watcher before this real Native publication");
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let _runtime = runtime.enter();
            let watch = crate::file_watch::FileWatchService::new().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                crate::session::sync::drain_and_persist_session_ids(
                    std::slice::from_mut(&mut instance),
                    &watch,
                );
                if storage.load().unwrap()[0].agent_session_id.as_deref() == Some(NEXT) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline,
                    "the next real Native publication was lost after refusal; no maintenance/reload was run");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(instance.capture_poller.is_running());
            assert_eq!(std::fs::read(&births).unwrap(), b"x");
            assert!(crate::process::process_birth_is_live(peer_pid, &peer_birth).unwrap());
            instance.capture_poller.stop();
        } else {
            std::fs::write(&mode, b"B").unwrap();
            instance.restart_with_size_opts(None, true).unwrap();
            let second = wait_publication(&ready.with_extension("B"));
            assert_eq!(
                second[2], SID,
                "even reusing the same conversation cannot reuse A's status"
            );
            assert_ne!(
                first[1], second[1],
                "the actual second launch has a new source"
            );
            assert_eq!(
                second[1],
                instance.active_execution.as_ref().unwrap().launch_id
            );
            let pane = only_pane_id(&name);
            // Represent the supported unprotected/legacy boot-shell state with a real tmux
            // process, not by forging metadata or weakening the protected-wrapper exemption.
            assert!(crate::tmux::tmux_command()
                .args(["respawn-pane", "-k", "-t", &pane, "/bin/sh"])
                .status()
                .unwrap()
                .success());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let panes = crate::tmux::batch_pane_metadata().unwrap();
                let (_, observed) =
                    crate::tmux::agent_pane_metadata_in(&panes, &instance.id, &instance.title)
                        .unwrap()
                        .unwrap();
                if !observed.pane_dead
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
                    "the real unprotected boot shell is not observable"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let pid = pane_field(&pane, "#{pane_pid}").parse::<u32>().unwrap();
            let birth = crate::process::process_birth_identity(pid)
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    instance.ensure_pane_ready().unwrap(),
                    crate::session::EnsureReadyOutcome::Indeterminate { .. }
                ),
                "A's shared status must not authorize B's unprotected boot shell"
            );
            let mut hook = std::process::Command::new("sh")
                .args(["-c", &status_command])
                .env("AOE_INSTANCE_ID", &instance.id)
                .env(crate::hooks::SESSION_SOURCE_ENV, &second[1])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            hook.stdin
                .take()
                .unwrap()
                .write_all(format!(r#"{{"session_id":"{SID}"}}"#).as_bytes())
                .unwrap();
            assert!(hook.wait().unwrap().success());
            assert_eq!(
                instance.ensure_pane_ready().unwrap(),
                crate::session::EnsureReadyOutcome::Indeterminate {
                    cause: LaunchIndeterminateCause::StabilizationExpired,
                },
                "even B's qualified hook cannot authorize a replacement process"
            );
            assert_eq!(only_pane_id(&name), pane);
            assert_eq!(
                crate::process::process_birth_identity(pid).unwrap(),
                Some(birth)
            );
            assert_eq!(std::fs::read(&births).unwrap(), b"xx");
            instance.capture_poller.stop();
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn ensure_rechecks_a_corpse_that_appears_after_the_initial_missing_probe() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        use crate::tmux::test_helpers::{only_pane_id, TmuxTestSession};
        use std::os::unix::fs::PermissionsExt;

        crate::tmux::test_helpers::require_tmux!();
        let real_tmux = which::which("tmux").unwrap();
        for shared in [false, true] {
            let root = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let _native_helper = crate::session::instance::test_helpers::frozen_test_helper(
                root.path(),
                concat!(
                    module_path!(),
                    "::ensure_rechecks_a_corpse_that_appears_after_the_initial_missing_probe"
                ),
            );
            let _env = isolate_resume_environment(root.path());
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.agent_status_hooks = false;
                config.session.smart_rename = false;
            })
            .unwrap();
            let argv = root.path().join("actual-resume-argv");
            let _agent = install_fake_claude(root.path(), &format!(
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$@\" > {}\nexec sleep 60\n",
                shell_escape(&argv.to_string_lossy()),
            ));
            let mut instance = Instance::new("missing-then-corpse", root.path().to_str().unwrap());
            instance.tool = "claude".into();
            instance.command = "claude".into();
            instance.source_profile = "missing-then-corpse".into();
            const SID: &str = "77777777-7777-4777-8777-777777777777";
            seed_claude_transcript(&mut instance, SID);
            let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let sentinel = TmuxTestSession::new("missing-corpse-server-sentinel");
            crate::tmux::Session::from_name(sentinel.name())
                .create(
                    root.path().to_str().unwrap(),
                    Some("exec sleep 60"),
                    &instance.source_profile,
                )
                .unwrap();
            let name = instance.tmux_session().unwrap().name().to_owned();
            let _pane = TmuxTestSession::from_name(&name);
            assert_eq!(
                crate::tmux::utils::probe_pane(&name),
                crate::tmux::utils::PaneProbe::Missing
            );
            let requested = root.path().join("actual-missing-query-finished");
            let ready = root.path().join("second-actor-corpse-ready");
            let stdout = root.path().join("original-inventory.stdout");
            let stderr = root.path().join("original-inventory.stderr");
            let actor_request = requested.clone();
            let actor_ready = ready.clone();
            let actor_row = instance.clone();
            let actor_name = name.clone();
            let actor_sentinel = sentinel.name().to_owned();
            let actor_stdout = stdout.clone();
            let actor = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !actor_request.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the initial real Missing query was not observed"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let inventory = std::fs::read_to_string(&actor_stdout).unwrap();
                assert!(
                    inventory
                        .lines()
                        .any(|line| { line.split('|').next() == Some(actor_sentinel.as_str()) }),
                    "the successful real inventory must contain the sentinel: {inventory}"
                );
                assert!(
                    !inventory
                        .lines()
                        .any(|line| { line.split('|').next() == Some(actor_name.as_str()) }),
                    "the saved real inventory must predate the new corpse: {inventory}"
                );
                let guard = TmuxTestSession::from_name(&actor_name);
                let mut args = vec![
                    "new-session".into(),
                    "-d".into(),
                    "-P".into(),
                    "-F".into(),
                    "#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{socket_path}".into(),
                    "-s".into(),
                    actor_name.clone(),
                    "-c".into(),
                    actor_row.project_path.clone(),
                    "exec sleep 60".into(),
                ];
                let target = format!("={actor_name}:");
                crate::tmux::utils::append_remain_on_exit_args(&mut args, &target);
                crate::tmux::utils::append_pane_base_index_args(&mut args, &target);
                crate::tmux::append_session_kind_args(
                    &mut args,
                    &target,
                    crate::tmux::SessionKind::Agent,
                );
                // Create a real marked pane without publishing a newer Rust inventory.
                let output = crate::tmux::tmux_command().args(&args).output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let observation =
                    crate::tmux::utils::created_pane_observation(&output.stdout).unwrap();
                crate::tmux::test_helpers::wait_for_pane_command(
                    &observation.identity.pane_id,
                    "sleep",
                );
                assert!(crate::tmux::tmux_command()
                    .args(["send-keys", "-t", &observation.identity.pane_id, "C-c"])
                    .status()
                    .unwrap()
                    .success());
                crate::tmux::test_helpers::wait_for_pane_dead(&observation.identity.pane_id);
                let peer = shared.then(|| add_live_probe_peer(&observation.identity.pane_id));
                std::fs::write(
                    &actor_ready,
                    b"real managed corpse created by the second actor",
                )
                .unwrap();
                (guard, observation, peer)
            });
            let bin = root.path().join("tmux-race");
            std::fs::create_dir(&bin).unwrap();
            let shim = bin.join("tmux");
            let quote = crate::session::environment::shell_escape_script_word;
            std::fs::write(&shim, format!(
                "#!/bin/sh\nMATCH=; PREV=; PREV2=; for arg do\nif [ \"$PREV2\" = list-sessions ] && [ \"$PREV\" = -F ] && [ \"$arg\" = '#{{session_name}}|#{{session_activity}}|#{{@aoe_kind}}' ]; then MATCH=1; fi\nPREV2=$PREV; PREV=$arg\ndone\nif [ -n \"$MATCH\" ] && [ ! -e {} ]; then\n{} \"$@\" >{} 2>{}; R=$?\nif [ \"$R\" -eq 0 ]; then\n: > {}; while [ ! -e {} ]; do sleep 0.01; done\nfi\ncat {}; cat {} >&2; exit \"$R\"\nfi\nexec {} \"$@\"\n",
                quote(&requested.to_string_lossy()),
                quote(&real_tmux.to_string_lossy()), quote(&stdout.to_string_lossy()), quote(&stderr.to_string_lossy()),
                quote(&requested.to_string_lossy()), quote(&ready.to_string_lossy()),
                quote(&stdout.to_string_lossy()), quote(&stderr.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
            )).unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _path = crate::session::test_support::path_prepended(&bin);
            let result = instance.ensure_pane_ready();
            let (_corpse_guard, old, peer) = actor.join().expect("the real corpse actor completed");
            assert!(
                ready.exists(),
                "the actual corpse predates the second public probe"
            );
            let inventory = std::fs::read_to_string(&stdout).unwrap();
            assert!(inventory
                .lines()
                .any(|line| { line.split('|').next() == Some(sentinel.name()) }));
            assert!(!inventory
                .lines()
                .any(|line| { line.split('|').next() == Some(name.as_str()) }));
            assert!(std::fs::read(&stderr).unwrap().is_empty());
            if let Some((peer_pane, pid, birth)) = peer {
                assert!(
                    crate::process::process_birth_is_live(pid, &birth).unwrap(),
                    "a shared replacement must not be torn down: {result:?}"
                );
                assert_eq!(
                    crate::tmux::test_helpers::pane_field(&peer_pane, "#{pane_dead}"),
                    "0"
                );
                assert!(
                    matches!(
                        result,
                        Ok(crate::session::EnsureReadyOutcome::Indeterminate { .. })
                    ),
                    "{result:?}"
                );
                assert!(
                    !argv.exists(),
                    "a refused shared corpse must not launch or replay"
                );
            } else {
                assert!(matches!(result, Ok(crate::session::EnsureReadyOutcome::Started | crate::session::EnsureReadyOutcome::Respawned)),
                    "the same public ensure must revive a newly observed exclusive corpse: {result:?}");
                assert_ne!(only_pane_id(&name), old.identity.pane_id);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !argv.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the resumed real Agent did not start"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let args = std::fs::read_to_string(&argv).unwrap();
                assert!(
                    args.lines()
                        .collect::<Vec<_>>()
                        .windows(2)
                        .any(|pair| pair == ["--resume", SID]),
                    "{args}"
                );
                assert_eq!(
                    storage.load().unwrap()[0].agent_session_id.as_deref(),
                    Some(SID)
                );
            }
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
            config.session.agent_status_hooks = false;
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
        while !std::fs::metadata(&births).is_ok_and(|metadata| metadata.len() > 0) {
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
        assert!(matches!(
            stored.native_input_fence(true).unwrap_err().downcast_ref(),
            Some(LaunchIndeterminateCause::OwnershipUnproven)
        ));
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
                        ResumeAttemptPolicy::HonorAutoResumeSetting,
                    )
                    .expect_err("fresh success requires its conversation transition to commit");
                assert!(
                    error.is::<super::super::start::LaunchPublicationFailure>(),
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
                .start_with_resume_fallback(None, true, ResumeAttemptPolicy::HonorAutoResumeSetting)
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
    fn stale_probe_failed_sid_is_not_retried_on_next_attempt() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let project_dir = temp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_str().unwrap();
        let _env = isolate_resume_environment(temp.path());

        let storage = crate::session::storage::Storage::new_unwatched("fb-loop-break").unwrap();

        let stale_sid = "66666666-6666-6666-6666-666666666666".to_string();
        let mut inst = Instance::new("fallback_loop_break_test", project_path);
        inst.tool = "claude".to_string();
        inst.source_profile = "fb-loop-break".to_string();
        let calls = temp.path().join("native-calls");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> {}\ncase \"$*\" in *{stale_sid}*) exit 1 ;; esac\nexec /bin/sleep 60\n",
            shell_escape(calls.to_str().unwrap())
        );
        let _fake_claude = install_fake_claude(temp.path(), &script);
        inst.command = "claude".to_string();
        inst.agent_session_id = Some(stale_sid.clone());
        inst.status = Status::Idle;
        seed_claude_transcript(&mut inst, &stale_sid);
        let transcript = temp
            .path()
            .join(".claude/projects")
            .join(crate::session::capture::encode_claude_project_path(
                &project_dir.canonicalize().unwrap().to_string_lossy(),
            ))
            .join(format!("{stale_sid}.jsonl"));
        let original_transcript = std::fs::read(&transcript).unwrap();

        let xs = vec![inst.clone()];
        storage
            .update(|i, g| {
                *i = xs.to_vec();
                *g = crate::session::GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();

        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &tmux_name])
            .output();

        let first = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(
            first,
            StartOutcome::ResumeFailed {
                sid: stale_sid.clone(),
            }
        );
        assert_eq!(
            inst.resume_probe_failed_sid.as_deref(),
            Some(stale_sid.as_str())
        );

        let native_calls = std::fs::read(&calls).unwrap();
        let before = storage.load().unwrap().remove(0);
        for policy in [
            ResumeAttemptPolicy::Allow,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
            ResumeAttemptPolicy::Automatic,
        ] {
            let error = inst
                .start_with_resume_fallback(None, true, policy)
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<ManagedResumeRefused>()
                    .map(|refusal| refusal.0),
                Some(ManagedResumeCause::PreviousProbeFailed),
            );
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.conversation_state(), before.conversation_state());
            assert_eq!(stored.lifecycle_generation, before.lifecycle_generation);
            assert_eq!(
                stored.resume_probe_failed_sid.as_deref(),
                Some(stale_sid.as_str())
            );
            assert_eq!(stored.last_error, before.last_error);
            assert_eq!(std::fs::read(&calls).unwrap(), native_calls);
            assert_eq!(std::fs::read(&transcript).unwrap(), original_transcript);
            assert!(!inst.tmux_session().unwrap().exists_live());
        }
        inst.kill_clean_in(&storage).unwrap();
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
        let _ = crate::tmux::tmux_command()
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

        let _ = crate::tmux::tmux_command()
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

    #[test]
    fn pinned_fresh_probe_uses_resolved_alias_capability() {
        const PROFILE: &str = "pinned-probe-alias";
        let _registry = install_aliases(PROFILE, &[("work-claude", "claude")]);
        let mut inst = Instance::new("alias", "/tmp/x");
        inst.source_profile = PROFILE.to_string();
        inst.tool = "work-claude".to_string();
        inst.command = "claude".to_string();
        assert!(inst.should_probe_pinned_fresh_launch(Some("11111111-2222-3333-4444-555555555555")));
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
            config.session.agent_status_hooks = false;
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
        let warnings = crate::session::attach_project::resume_after_conversion(
            &storage,
            &instance.id,
            crate::session::attach_project::Quiesced {
                pane_was_live: true,
                ..Default::default()
            },
        );
        assert!(
            warnings.iter().any(
                |warning| warning.contains(LaunchIndeterminateCause::CommandTimedOut.message())
            ),
            "conversion must report uncertain readiness: {warnings:?}"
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

    #[cfg(unix)]
    #[test]
    #[serial]
    fn revival_retains_replacement_between_dead_observation_and_capture_return() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        use crate::tmux::test_helpers::{only_pane_id, pane_field, TmuxTestSession};
        use std::os::unix::fs::PermissionsExt;
        crate::tmux::test_helpers::require_tmux!();
        let real_tmux = which::which("tmux").unwrap();
        for replacement_dead in [false, true] {
            let root = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let _native_helper = crate::session::instance::test_helpers::frozen_test_helper(
                root.path(),
                concat!(
                    module_path!(),
                    "::revival_retains_replacement_between_dead_observation_and_capture_return"
                ),
            );
            let _env = isolate_resume_environment(root.path());
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.agent_status_hooks = false;
                config.session.smart_rename = false;
            })
            .unwrap();
            let argv = root.path().join("actual-positive-native.argv");
            let pid_file = root.path().join("actual-positive-native.pid");
            let _agent = install_fake_claude(root.path(), &format!(
                "#!{}\nimport os,sys\nif len(sys.argv)>1 and sys.argv[1] in ('--help','--version'): sys.exit(1)\np={}\nwith open(p+'.tmp','w') as f: f.write(str(os.getpid()))\nos.replace(p+'.tmp',p)\np={}\nwith open(p+'.tmp','w') as f: f.write('\\n'.join(sys.argv[1:])+'\\n')\nos.replace(p+'.tmp',p)\nwhile True:\n data=os.read(0,4096)\n if not data: break\n",
                which::which("python3").unwrap().display(),
                serde_json::to_string(&pid_file.to_string_lossy()).unwrap(),
                serde_json::to_string(&argv.to_string_lossy()).unwrap(),
            ));
            let mut instance =
                Instance::new("dead-observation-replaced", root.path().to_str().unwrap());
            instance.source_profile = "dead-observation-replaced".into();
            instance.tool = "claude".into();
            instance.command = "claude".into();
            const SID: &str = "77777777-7777-4777-8777-777777777777";
            seed_claude_transcript(&mut instance, SID);
            let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let sentinel = TmuxTestSession::new("dead-observation-server-sentinel");
            crate::tmux::Session::from_name(sentinel.name())
                .create(
                    root.path().to_str().unwrap(),
                    Some("exec sleep 60"),
                    &instance.source_profile,
                )
                .unwrap();
            let (_old_guard, old) = observed_dead_resume_fixture(&instance);
            let name = instance.tmux_session().unwrap().name().to_owned();
            let requested = root.path().join("real-dead-observation-finished");
            let ready = root.path().join("replacement-ready");
            let stdout = root.path().join("real-dead-observation.stdout");
            let count = root.path().join("exact-old-pane-observations");
            let actor_request = requested.clone();
            let actor_ready = ready.clone();
            let actor_row = instance.clone();
            let actor_stdout = stdout.clone();
            let old_pane = old.identity.pane_id.clone();
            let actor = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !actor_request.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "physical dead observation must complete"
                    );
                    std::thread::yield_now();
                }
                let receipt = std::fs::read_to_string(&actor_stdout).unwrap();
                let fields: Vec<_> = receipt.trim_end().splitn(9, '|').collect();
                assert_eq!(fields[3], old_pane);
                assert_eq!(
                    fields[6], "1",
                    "the held receipt must describe the old real corpse"
                );
                assert!(crate::tmux::tmux_command()
                    .args(["kill-pane", "-t", &old_pane])
                    .status()
                    .unwrap()
                    .success());
                let (guard, replacement) = if replacement_dead {
                    observed_dead_resume_fixture(&actor_row)
                } else {
                    let session = actor_row.tmux_session().unwrap();
                    let guard = TmuxTestSession::from_name(session.name());
                    let replacement = session
                        .create_with_size_env_and_container_env(
                            &actor_row.project_path,
                            Some("exec sleep 60"),
                            None,
                            &actor_row.source_profile,
                            &[],
                            &[],
                            None,
                        )
                        .unwrap()
                        .unwrap();
                    crate::tmux::test_helpers::wait_for_pane_command(
                        &replacement.identity.pane_id,
                        "sleep",
                    );
                    (guard, replacement)
                };
                let native_birth = if replacement_dead {
                    None
                } else {
                    let pid = replacement.identity.pane_pid.unwrap();
                    let birth = crate::process::process_birth_identity(pid)
                        .unwrap()
                        .unwrap();
                    assert!(crate::process::process_birth_is_live(pid, &birth).unwrap());
                    Some((pid, birth))
                };
                assert!(crate::process::process_birth_is_live(
                    replacement.server.pid,
                    &replacement.server.birth,
                )
                .unwrap());
                std::fs::write(
                    &actor_ready,
                    b"replacement identity and kernel birth captured",
                )
                .unwrap();
                (guard, replacement, native_birth)
            });
            let bin = root.path().join("tmux-race");
            std::fs::create_dir(&bin).unwrap();
            let shim = bin.join("tmux");
            let quote = crate::session::environment::shell_escape_script_word;
            let format = "#{n:socket_path}|#{socket_path}|#{session_id}|#{pane_id}|#{pane_pid}|#{pid}|#{pane_dead}|#{pane_current_command}|#{pane_start_command}";
            std::fs::write(&shim, format!(
                "#!/bin/sh\nCOMMAND=; TARGET=; FORMAT=; PREV=; for arg do\n[ \"$arg\" != display-message ] || COMMAND=1\nif [ \"$PREV\" = -t ] && [ \"$arg\" = {} ]; then TARGET=1; fi\n[ \"$arg\" != {} ] || FORMAT=1\nPREV=$arg\ndone\nif [ -n \"$COMMAND\" ] && [ -n \"$TARGET\" ] && [ -n \"$FORMAT\" ] && [ ! -e {} ]; then\nCOUNT=0; if [ -f {} ]; then read -r COUNT < {}; fi\nCOUNT=$((COUNT + 1)); printf '%s\\n' \"$COUNT\" > {}\nif [ \"$COUNT\" -eq 2 ]; then\n{} \"$@\" > {}; R=$?\n[ \"$R\" -eq 0 ] || exit \"$R\"\n: > {}; while [ ! -e {} ]; do sleep 0.01; done\ncat {}; exit \"$R\"\nfi\nfi\nexec {} \"$@\"\n",
                quote(&old.identity.pane_id), quote(format),
                quote(&requested.to_string_lossy()), quote(&count.to_string_lossy()),
                quote(&count.to_string_lossy()), quote(&count.to_string_lossy()),
                quote(&real_tmux.to_string_lossy()), quote(&stdout.to_string_lossy()),
                quote(&requested.to_string_lossy()), quote(&ready.to_string_lossy()),
                quote(&stdout.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
            )).unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _path = crate::session::test_support::path_prepended(&bin);
            let result = instance.ensure_pane_ready();
            let (_replacement_guard, replacement, native_birth) = actor.join().unwrap();
            assert!(
                matches!(
                    result,
                    Ok(crate::session::EnsureReadyOutcome::Indeterminate { .. })
                ),
                "{result:?}, replacement_dead={replacement_dead}"
            );
            assert_eq!(std::fs::read_to_string(count).unwrap().trim(), "2");
            assert_ne!(replacement.identity.pane_id, old.identity.pane_id);
            assert_eq!(only_pane_id(&name), replacement.identity.pane_id);
            let retained = crate::tmux::utils::probe_owned_pane(
                &name,
                &replacement,
                &crate::tmux::TmuxCommandDeadline::new(),
            )
            .unwrap()
            .expect("the original replacement receipt must still own the pane");
            assert!(retained.exclusive, "replacement_dead={replacement_dead}");
            assert_eq!(
                retained.state,
                if replacement_dead {
                    crate::tmux::utils::PaneProbe::Dead
                } else {
                    crate::tmux::utils::PaneProbe::Alive
                },
                "replacement_dead={replacement_dead}"
            );
            assert_eq!(
                pane_field(&replacement.identity.pane_id, "#{@aoe_kind}"),
                crate::tmux::SessionKind::Agent.as_marker(),
                "replacement_dead={replacement_dead}"
            );
            if !replacement_dead {
                assert_eq!(
                    pane_field(&replacement.identity.pane_id, "#{pane_pid}"),
                    replacement.identity.pane_pid.unwrap().to_string(),
                    "replacement_dead={replacement_dead}"
                );
            }
            assert_eq!(
                pane_field(&replacement.identity.pane_id, "#{pane_dead}"),
                if replacement_dead { "1" } else { "0" },
                "replacement_dead={replacement_dead}"
            );
            assert!(std::fs::read_to_string(stdout)
                .unwrap()
                .contains(&old.identity.pane_id));
            assert!(crate::process::process_birth_is_live(
                replacement.server.pid,
                &replacement.server.birth,
            )
            .unwrap());
            if let Some((pid, birth)) = native_birth.as_ref() {
                assert!(
                    crate::process::process_birth_is_live(*pid, birth).unwrap(),
                    "the actor-captured replacement birth must survive the refusal"
                );
            }
            assert!(
                !argv.exists() && !pid_file.exists(),
                "the refused original operation must not invoke or replay Native work"
            );
            // A separate operation may observe the replacement; the refused operation may not.
            let generation = storage.load().unwrap()[0].lifecycle_generation;
            let positive = instance.ensure_pane_ready().unwrap();
            if replacement_dead {
                assert!(
                    matches!(
                        positive,
                        crate::session::EnsureReadyOutcome::Started
                            | crate::session::EnsureReadyOutcome::Respawned
                    ),
                    "{positive:?}"
                );
                let pane = only_pane_id(&name);
                assert_ne!(pane, replacement.identity.pane_id);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !argv.exists() {
                    assert!(std::time::Instant::now() < deadline,
                        "the independent positive operation did not enter the actual Native child; pane output: {:?}",
                        crate::tmux::Session::from_name(&name).capture_pane(30));
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let args = std::fs::read_to_string(&argv).unwrap();
                assert!(
                    args.lines()
                        .zip(args.lines().skip(1))
                        .any(|(arg, value)| arg == "--resume" && value == SID),
                    "{args}"
                );
                let pid = std::fs::read_to_string(&pid_file)
                    .unwrap()
                    .trim()
                    .parse::<u32>()
                    .unwrap();
                let birth = crate::process::process_birth_identity(pid)
                    .unwrap()
                    .unwrap();
                assert!(crate::process::process_birth_is_live(pid, &birth).unwrap());
                let receipt = instance
                    .agent_pane
                    .physical
                    .as_ref()
                    .expect("the positive launch retains its own physical birth receipt");
                assert_eq!(receipt.identity.pane_id, pane);
                let pane_pid = receipt.identity.pane_pid.unwrap();
                let mut ancestor = pid;
                while ancestor != pane_pid && ancestor > 1 {
                    ancestor = crate::process::parent_and_argv0(ancestor)
                        .expect("the actual Native child has its original pane ancestry")
                        .0;
                }
                assert_eq!(ancestor, pane_pid);
                assert!(storage.load().unwrap()[0].lifecycle_generation > generation);
                assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
            } else {
                assert_eq!(positive, crate::session::EnsureReadyOutcome::AlreadyAlive);
                assert_eq!(storage.load().unwrap()[0].lifecycle_generation, generation);
                let (pid, birth) = native_birth.as_ref().unwrap();
                assert!(crate::process::process_birth_is_live(*pid, birth).unwrap());
                assert_eq!(only_pane_id(&name), replacement.identity.pane_id);
                assert!(
                    !argv.exists() && !pid_file.exists(),
                    "the live positive no-op must not invoke a second Native child"
                );
            }
        }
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
        if !crate::tmux::test_helpers::tmux_available() {
            return;
        }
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
    fn shared_dead_probe_preserves_peers_and_only_justified_failure_markers() {
        if !crate::tmux::test_helpers::tmux_available() {
            return;
        }
        for after_marker in [false, true] {
            let root = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let _env = isolate_resume_environment(root.path());
            let mut instance = Instance::new("shared-dead-probe", root.path().to_str().unwrap());
            instance.tool = "claude".into();
            instance.command = "claude".into();
            instance.source_profile = "shared-dead-probe".into();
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
            let peer = std::rc::Rc::new(std::cell::RefCell::new(None));
            if !after_marker {
                *peer.borrow_mut() = Some(add_live_probe_peer(
                    &probe.pane.as_ref().unwrap().identity.pane_id,
                ));
            }
            let removal_peer = peer.clone();
            let profile = instance.source_profile.clone();
            let _removal = crate::tmux::utils::owned_probe_test_support::BeforeRemoval::install(
                move |expected| {
                    assert!(
                        after_marker,
                        "a shared initial observation must refuse before removal"
                    );
                    let row = crate::session::Storage::new_unwatched(&profile)
                        .unwrap()
                        .load()
                        .unwrap()
                        .remove(0);
                    assert_eq!(row.resume_probe_failed_sid.as_deref(), Some(sid));
                    *removal_peer.borrow_mut() =
                        Some(add_live_probe_peer(&expected.identity.pane_id));
                },
            );
            let releases = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed_releases = releases.clone();
            let _release = crate::process::systemd::release_probe::install(move |_| {
                observed_releases.set(observed_releases.get() + 1);
            });
            assert!(matches!(
                instance
                    .remove_probed_pane(&storage, generation, &probe, Some(sid))
                    .unwrap(),
                ProbeResult::Indeterminate(_)
            ));
            let row = storage.load().unwrap().remove(0);
            assert_eq!(
                row.resume_probe_failed_sid.as_deref(),
                after_marker.then_some(sid)
            );
            assert!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation));
            assert_eq!(releases.get(), 0);
            assert_eq!(
                crate::tmux::test_helpers::pane_field(
                    &probe.pane.as_ref().unwrap().identity.pane_id,
                    "#{pane_dead}"
                ),
                "1"
            );
            let borrowed_peer = peer.borrow();
            let (pane, pid, birth) = borrowed_peer.as_ref().expect("peer must have been created");
            assert_eq!(
                crate::tmux::test_helpers::pane_field(pane, "#{pane_dead}"),
                "0"
            );
            assert!(crate::process::process_birth_is_live(*pid, birth).unwrap());
            assert_eq!(
                crate::tmux::test_helpers::pane_field(pane, "#{session_id}"),
                probe.pane.as_ref().unwrap().identity.session_id
            );
            drop(borrowed_peer);
            drop(_removal);
            instance
                .release_indeterminate_launch(&storage, generation, &probe, None)
                .unwrap();
            let revived = instance.ensure_pane_ready();
            let peer = peer.borrow();
            let (pane, pid, birth) = peer.as_ref().unwrap();
            assert!(
                crate::process::process_birth_is_live(*pid, birth).unwrap(),
                "revival killed an unrelated peer: {revived:?}"
            );
            assert_eq!(
                crate::tmux::test_helpers::pane_field(pane, "#{pane_dead}"),
                "0"
            );
            assert_eq!(releases.get(), 0);
            if after_marker {
                let error = match revived {
                    Err(super::super::EnsureReadyError::Tmux(error)) => error,
                    other => panic!("the failed probe must refuse revival: {other:?}"),
                };
                assert_eq!(
                    error
                        .downcast_ref::<ManagedResumeRefused>()
                        .map(|refusal| refusal.0),
                    Some(ManagedResumeCause::PreviousProbeFailed)
                );
                let unchanged = storage.load().unwrap().remove(0);
                assert_eq!(unchanged.conversation_state(), row.conversation_state());
                assert_eq!(unchanged.lifecycle_generation, row.lifecycle_generation);
                assert!(unchanged.lifecycle_reservation.is_none());
            } else {
                assert!(matches!(
                    revived,
                    Ok(super::super::EnsureReadyOutcome::Indeterminate { .. })
                ));
            }
        }
    }

    #[test]
    #[serial]
    #[serial(hook_base)]
    fn omp_pin_confirmation_during_grace_keeps_only_the_captured_launch_owner() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        if !crate::tmux::test_helpers::tmux_available() {
            return;
        }
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        const PEER_SID: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
        let python = which::which("python3").unwrap();
        for (change, with_witness) in ["confirmed", "repinned", "generation", "execution"]
            .into_iter()
            .flat_map(|change| [false, true].map(|with_witness| (change, with_witness)))
        {
            let root = tempdir().unwrap();
            let _app = crate::session::test_support::isolate_app_dir_at(root.path());
            let _native_helper = crate::session::instance::test_helpers::frozen_test_helper(
                root.path(),
                concat!(
                    module_path!(),
                    "::omp_pin_confirmation_during_grace_keeps_only_the_captured_launch_owner"
                ),
            );
            let _env = isolate_resume_environment(root.path());
            let (_hooks, _base, _hook_root) = crate::hooks::test_support::BaseGuard::ready();
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.smart_rename = false;
            })
            .unwrap();
            let ready = root.path().join("actual-native-ready.json");
            let input = root.path().join("actual-native-input");
            let native = format!(
                "#!{}\nimport json,os,sys\nif len(sys.argv)>1 and sys.argv[1] in ('--help','--version'): sys.exit(1)\nrecord={{'pid':os.getpid(),'argv':sys.argv[1:],'execution':os.environ.get({}),'generation':os.environ.get({})}}\np={}\nwith open(p+'.tmp','w') as f: json.dump(record,f)\nos.replace(p+'.tmp',p)\nwhile True:\n data=os.read(0,4096)\n if not data: break\n with open({},'ab') as f: f.write(data)\n",
                python.display(),
                serde_json::to_string(crate::hooks::SESSION_SOURCE_ENV).unwrap(),
                serde_json::to_string(crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY).unwrap(),
                serde_json::to_string(&ready.to_string_lossy()).unwrap(),
                serde_json::to_string(&input.to_string_lossy()).unwrap(),
            );
            let _omp = crate::session::test_support::install_login_shell_path_command(
                root.path(),
                "omp",
                &native,
            );
            let project = root.path().join("project");
            let store = root.path().join("store");
            std::fs::create_dir(&project).unwrap();
            std::fs::create_dir(&store).unwrap();
            let transcript = store.join("original.jsonl");
            let original_transcript = format!(
                "{}\n",
                serde_json::json!({"type":"session", "id":SID, "cwd":project})
            );
            std::fs::write(&transcript, &original_transcript).unwrap();
            let mut instance = Instance::new("omp-confirmed-probe", project.to_str().unwrap());
            instance.tool = "omp".into();
            instance.command = "omp".into();
            instance.source_profile = "omp-confirmed-probe".into();
            instance.extra_args =
                format!("--session-dir {}", shell_escape(store.to_str().unwrap()));
            instance.agent_session_id = Some(SID.into());
            let binding = instance
                .asserted_resume_binding(SID, Some(&transcript))
                .unwrap();
            instance.agent_session_binding = Some(binding.clone());
            instance.resume_binding = Some(binding);
            instance.resume_intent = ResumeIntent::Use(SID.into());
            let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let session = instance.tmux_session().unwrap();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
            let profile = instance.source_profile.clone();
            let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
            let callback_observed = observed.clone();
            let born = std::rc::Rc::new(std::cell::RefCell::new(None));
            let birth_observed = born.clone();
            let _birth_observer = super::super::start::test_support::FinalizeObserver::install(
                instance.id.clone(),
                move |row, phase| {
                    if matches!(
                        phase,
                        super::super::start::test_support::FinalizePhase::Before
                    ) {
                        assert!(birth_observed.borrow().is_none());
                        *birth_observed.borrow_mut() = Some(std::sync::Arc::clone(
                            row.agent_pane
                                .physical
                                .as_ref()
                                .expect("the original birth receipt"),
                        ));
                    }
                },
            );
            let callback_born = born.clone();
            let callback_input = input.clone();
            POST_SHELL_OBSERVER.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |session| {
                    let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
                    let row = storage.load().unwrap().remove(0);
                    assert_eq!(row.resume_intent, ResumeIntent::Use(SID.into()));
                    let active = row.active_execution.as_ref().unwrap();
                    let Some(CaptureContext::Omp(metadata)) = active.capture.as_ref() else {
                        panic!("the real launch must publish OMP capture metadata");
                    };
                    assert_eq!(
                        row.omp_capture_generation.as_deref(),
                        Some(metadata.launch_id.as_str())
                    );
                    let original = std::sync::Arc::clone(
                        callback_born.borrow().as_ref().expect("birth precedes confirmation"),
                    );
                    assert_eq!(crate::tmux::test_helpers::only_pane_id(session.name()),
                        original.identity.pane_id);
                    let deadline = std::time::Instant::now() + RESUME_PROBE_MAX;
                    while !ready.exists() {
                        assert!(std::time::Instant::now() < deadline,
                            "the actual Native child must publish argv/tokens/PID before confirmation");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    let native: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&ready).unwrap()).unwrap();
                    let args = native["argv"].as_array().unwrap();
                    let expected =
                        shell_words::split(&build_resume_flags(row.resolved_agent(), SID, true)).unwrap();
                    assert!(!expected.is_empty());
                    assert!(args.windows(expected.len()).any(|words| {
                        words.iter().zip(&expected).all(|(word, expected)| word.as_str() == Some(expected.as_str()))
                    }), "{native}");
                    assert_eq!(native["execution"].as_str(), Some(active.launch_id.as_str()));
                    assert_eq!(native["generation"].as_str(), Some(metadata.launch_id.as_str()));
                    assert_ne!(active.launch_id, metadata.launch_id);
                    let pid = u32::try_from(native["pid"].as_u64().unwrap()).unwrap();
                    let birth = crate::process::process_birth_identity(pid).unwrap().unwrap();
                    assert!(crate::process::process_birth_is_live(pid, &birth).unwrap());
                    assert!(!callback_input.exists(), "confirmation must not inject Native input");
                    storage
                        .update(|rows, _| {
                            rows[0].resume_intent = ResumeIntent::Default;
                            Ok(())
                        })
                        .unwrap();
                    storage
                        .update(|rows, _| {
                            let row = rows
                                .iter_mut()
                                .find(|candidate| candidate.id == row.id)
                                .unwrap();
                            match change {
                                "repinned" => {
                                    row.resume_intent = ResumeIntent::Use(PEER_SID.into())
                                }
                                "generation" => {
                                    row.omp_capture_generation = Some("foreign-generation".into())
                                }
                                "execution" => row
                                    .active_execution
                                    .as_mut()
                                    .unwrap()
                                    .launch_id
                                    .push_str("-foreign"),
                                "confirmed" => {}
                                _ => unreachable!(),
                            }
                            Ok(())
                        })
                        .unwrap();
                    *callback_observed.borrow_mut() = Some((original, pid, birth));
                }));
            });
            let _observer = PostShellObserver;
            let outcome = instance
                .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
                .unwrap();
            assert_eq!(
                outcome,
                if change == "confirmed" {
                    StartOutcome::Resumed
                } else {
                    StartOutcome::Indeterminate {
                        cause: LaunchIndeterminateCause::OwnershipUnproven,
                    }
                },
                "{change}, witness={with_witness}"
            );
            let observed = observed.borrow();
            let (original, pid, birth) = observed
                .as_ref()
                .expect("confirmation must occur during the post-shell grace");
            assert_eq!(
                crate::tmux::test_helpers::only_pane_id(session.name()),
                original.identity.pane_id
            );
            assert!(crate::process::process_birth_is_live(*pid, birth).unwrap());
            assert!(std::sync::Arc::ptr_eq(
                instance
                    .agent_pane
                    .physical
                    .as_ref()
                    .expect("the original physical receipt remains"),
                original,
            ));
            assert_eq!(
                crate::tmux::test_helpers::pane_field(&original.identity.pane_id, "#{pane_pid}"),
                original.identity.pane_pid.unwrap().to_string(),
            );
            assert!(crate::process::process_birth_is_live(
                original.server.pid,
                &original.server.birth,
            )
            .unwrap());
            assert!(
                !input.exists(),
                "the grace result must not replay Native input"
            );
            let row = storage.load().unwrap().remove(0);
            assert_eq!(row.resume_probe_failed_sid, None);
            assert_eq!(
                row.resume_intent,
                if change == "repinned" {
                    ResumeIntent::Use(PEER_SID.into())
                } else {
                    ResumeIntent::Default
                }
            );
            assert_eq!(
                std::fs::read_to_string(&transcript).unwrap(),
                original_transcript
            );
            if change == "confirmed" {
                instance.capture_poller.stop();
                assert_eq!(instance.resume_intent, ResumeIntent::Default);
                assert_eq!(instance.agent_session_id.as_deref(), Some(SID));
                assert!(
                    instance.conversation_state().matches(&row),
                    "accepted confirmation must restore the exact local CAS baseline"
                );
                let active = instance.active_execution.clone().unwrap();
                let next_path = store.join("next.jsonl");
                std::fs::write(
                    &next_path,
                    format!(
                        "{}\n",
                        serde_json::json!({"type":"session", "id":PEER_SID, "cwd":project}),
                    ),
                )
                .unwrap();
                let mut observation =
                    crate::session::poller::SessionIdObservation::instance_sidecar(
                        PEER_SID.into(),
                        None,
                    );
                observation.scope_to(active.binding.clone());
                observation.execution = Some(active.clone());
                observation.transcript_path = Some(next_path);
                let poller = crate::session::poller::SessionPoller::new(
                    session.name().to_owned(),
                    instance.tool.clone(),
                    Some(active),
                );
                poller.inject_test_observation(&instance.id, observation);
                instance
                    .capture_poller
                    .set_handle(Some(std::sync::Arc::new(std::sync::Mutex::new(poller))));
                crate::session::sync::capture_launched_session_id_blocking(
                    &mut instance,
                    &crate::file_watch::FileWatchService::noop(),
                    std::time::Duration::ZERO,
                    false,
                );
                assert_eq!(
                    storage.load().unwrap()[0].agent_session_id.as_deref(),
                    Some(PEER_SID),
                    "the first CLI drain must persist B after A was confirmed during grace"
                );
            }
            instance.kill_clean_in(&storage).unwrap();
        }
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
    fn recovered_fork_child_skips_the_resume_policy() {
        use crate::session::instance::test_helpers::{write_sidecar, SIDECAR_TEST_FRESH_UUID};
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let profile = "recovered-fork-policy";
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "[session]\nauto_resume_on_restart = false\n").unwrap();
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.tool = "claude".to_string();
        inst.source_profile = profile.to_string();
        inst.resume_intent = ResumeIntent::Fork {
            from: "018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string(),
        };
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let dir = write_sidecar(&inst.id, SIDECAR_TEST_FRESH_UUID);

        inst.capture_then_apply_resume_policy(
            &storage,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
        )
        .unwrap();

        std::fs::remove_dir_all(&dir).ok();
        assert!(inst.resume_intent.is_default());
        assert!(!inst.force_fresh_next_launch);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(SIDECAR_TEST_FRESH_UUID)
        );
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
            generation: inst.lifecycle_generation,
            title_lock: crate::session::acquire_session_title_lock(&inst.id).unwrap(),
            lifecycle_lock: storage.acquire_instance_lifecycle_lock(&inst.id).unwrap(),
            revival: None,
            start_admission: None,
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
            inst.prepare_reserved_launch_hooks(&storage, false, reservation)
                .unwrap();
        } else {
            inst.prepare_reserved_launch_hooks(&storage, true, reservation)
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
    fn child_recovered_before_the_final_capture_survives_auto_resume_off() {
        use crate::session::instance::test_helpers::SIDECAR_TEST_FRESH_UUID;
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.resume_intent = ResumeIntent::Fork {
            from: "018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string(),
        };

        let inst = restart_with_auto_resume_off(
            temp.path(),
            "recovered-fork-restart",
            inst,
            Some(SIDECAR_TEST_FRESH_UUID),
            false,
        );

        assert!(inst.resume_intent.is_default());
        assert!(!inst.force_fresh_next_launch);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(SIDECAR_TEST_FRESH_UUID)
        );
    }

    #[test]
    #[serial]
    fn default_row_with_an_old_child_still_goes_fresh_when_auto_resume_is_off() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new("plain", "/tmp/x");
        inst.agent_session_id = Some("018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string());

        let inst =
            restart_with_auto_resume_off(temp.path(), "old-child-restart", inst, None, false);

        assert!(inst.force_fresh_next_launch);
    }

    #[test]
    #[serial]
    fn daemon_restart_keeps_a_child_recovered_on_the_outgoing_row() {
        use crate::session::instance::test_helpers::SIDECAR_TEST_FRESH_UUID;
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new("fork", "/tmp/x");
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

    #[test]
    #[serial]
    fn failed_launch_drops_the_recovered_fork_marker() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.recovered_fork_child = Some("child".to_string());
        crate::session::instance::test_helpers::seed_disk_for_sidecar_test("default", &inst);
        let storage = crate::session::storage::Storage::new_unwatched("default").unwrap();
        inst.acquire_lifecycle_reservation(
            &storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )
        .unwrap();

        inst.fail_reserved_launch(
            &storage,
            inst.lifecycle_generation,
            &anyhow::anyhow!("boom"),
            None,
            None,
        );

        assert_eq!(inst.recovered_fork_child, None);
    }
}
