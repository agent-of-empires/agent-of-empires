//! Cross-process lifecycle reservations: the generation-stamped lock that
//! keeps two aoe processes from launching or killing the same session.

use super::*;

/// One durable ownership protocol for every session lifecycle transition.
///
/// A transition acquires the per-instance lifecycle flock, then records a
/// fresh generation under `Storage::update`. Terminal launch is the ordered
/// exception: it first takes the app-global per-session title flock so title
/// writers and launch cannot derive different tmux names. A whole-session
/// reservation stays held through hooks, external side effects, and the
/// exact-generation commit; callers may release outer flocks for reentrant hooks.
/// Targeted tool Stop retains both flocks and advances the durable generation
/// without a whole-session reservation; its original cohort journal owns recovery.
/// `status` is presentation state and never proves ownership.
///
/// Ordinary crashed reservations expire after their TTL. Pending Trash teardown
/// and terminal handoff require matching-intent recovery under a new generation.
pub use aoe_daemon_client::{LifecycleOperation, LifecycleReservation};

/// Keeps only a sandbox Launch's exact durable generation alive. The final owner
/// wakes the worker on drop; it never joins a possibly blocked storage writer.
#[derive(Clone)]
pub struct SandboxLaunchRenewal {
    _lifetime: std::sync::Arc<LaunchRenewalLifetime>,
}

struct LaunchRenewalLifetime {
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::mpsc::Sender<()>,
}

impl Drop for LaunchRenewalLifetime {
    fn drop(&mut self) {
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
        _ = self.stop.send(());
    }
}

impl SandboxLaunchRenewal {
    fn start(
        store: std::sync::Arc<dyn crate::session::SessionStore>,
        id: String,
        generation: u64,
    ) -> Result<Self> {
        let window = aoe_daemon_client::deadlines::SANDBOX_PREPARATION_WINDOW;
        let (stop, receiver) = std::sync::mpsc::channel();
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let lifetime = std::sync::Arc::new(LaunchRenewalLifetime {
            active: active.clone(),
            stop,
        });
        std::thread::Builder::new()
            .name("aoe-launch-renewal".into())
            .spawn(move || {
                while matches!(
                    receiver.recv_timeout(window / 6),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    match Self::renew(
                        store.as_ref(),
                        &id,
                        generation,
                        &active,
                        Instance::SANDBOX_PREPARATION_WINDOW,
                        Timestamp::now,
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            if active.load(std::sync::atomic::Ordering::Acquire) {
                                store.lifecycle_ownership_lost();
                            }
                            break;
                        }
                        Err(error) => {
                            store.lifecycle_ownership_lost();
                            tracing::warn!(target: "session.lifecycle", session = %id, %error,
                                "sandbox launch reservation renewal stopped");
                            break;
                        }
                    }
                }
            })
            .context("failed to start sandbox launch reservation renewal")?;
        Ok(Self {
            _lifetime: lifetime,
        })
    }

    fn renew(
        store: &dyn crate::session::SessionStore,
        id: &str,
        generation: u64,
        active: &std::sync::atomic::AtomicBool,
        window: crate::time::Duration,
        mut clock: impl FnMut() -> Timestamp,
    ) -> Result<bool> {
        if !active.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(false);
        }
        let mut renewed = false;
        store.commit_launch_renewal(&mut |rows, _| {
            if !active.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(());
            }
            let Some(row) = rows.iter_mut().find(|row| row.id == id) else {
                return Ok(());
            };
            if row.is_sandboxed()
                && row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
            {
                let reservation = row.lifecycle_reservation.as_mut().expect("owned launch");
                // Sample after storage and canonical-row waits, not at the timer tick:
                // a blocked renewer cannot resurrect an already expired lease.
                let now = clock();
                if now - reservation.at < window {
                    reservation.at = now;
                    renewed = true;
                }
            }
            Ok(())
        })?;
        Ok(renewed)
    }
}

pub(crate) fn lifecycle_busy_reason(operation: LifecycleOperation) -> String {
    if operation == LifecycleOperation::Trash {
        return "in an unfinished Trash transition; retry Trash before another lifecycle action"
            .into();
    }
    format!("busy with lifecycle operation {operation:?}")
}

pub fn lifecycle_in_progress_reason(operation: LifecycleOperation) -> String {
    if operation == LifecycleOperation::Trash {
        return "Trash is in progress or unfinished; if interrupted, retry Trash before another lifecycle action".into();
    }
    format!("lifecycle operation {operation:?} is already in progress")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleReservationError {
    Busy(LifecycleOperation),
    GenerationOverflow,
    Superseded,
}

impl std::fmt::Display for LifecycleReservationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(operation) => f.write_str(&lifecycle_in_progress_reason(*operation)),
            Self::GenerationOverflow => f.write_str("lifecycle generation overflow"),
            Self::Superseded => f.write_str("lifecycle reservation was superseded"),
        }
    }
}

impl std::error::Error for LifecycleReservationError {}

impl Instance {
    /// Ordinary crashed owners expire; generation checks fence late commits.
    pub const LIFECYCLE_RESERVATION_TTL: crate::time::Duration = crate::time::Duration::minutes(10);

    /// Sandbox Launch leases share this floor with native preparation requests.
    pub(crate) const SANDBOX_PREPARATION_WINDOW: crate::time::Duration =
        crate::time::Duration::seconds(
            aoe_daemon_client::deadlines::SANDBOX_PREPARATION_WINDOW.as_secs() as i64,
        );

    fn lifecycle_reservation_ttl(
        &self,
        holder: LifecycleOperation,
        ttl: crate::time::Duration,
    ) -> crate::time::Duration {
        if holder == LifecycleOperation::Launch && self.is_sandboxed() {
            ttl.max(Self::SANDBOX_PREPARATION_WINDOW)
        } else {
            ttl
        }
    }

    /// Whether `reservation` still excludes peers: current, within its TTL, and not
    /// a Launch whose owner provably died. A terminal handoff owns its own recovery.
    fn lifecycle_reservation_holds(
        &self,
        reservation: &LifecycleReservation,
        ttl: crate::time::Duration,
        now: Timestamp,
    ) -> bool {
        reservation.generation == self.lifecycle_generation
            && (reservation.op == LifecycleOperation::Attach && self.pending_attach_move.is_some()
                || (now - reservation.at) < self.lifecycle_reservation_ttl(reservation.op, ttl))
            && !(reservation.op == LifecycleOperation::Launch
                && self.terminal_handoff.is_none()
                && reservation
                    .owner
                    .as_ref()
                    .is_some_and(crate::process::reservation_owner_is_gone))
    }

    fn next_available_lifecycle_generation(
        &self,
        ttl: crate::time::Duration,
        now: Timestamp,
    ) -> Result<u64, LifecycleReservationError> {
        if self.terminal_handoff.is_some() {
            return Err(LifecycleReservationError::Busy(LifecycleOperation::Launch));
        }
        if self.pending_attach_move.is_some() {
            return Err(LifecycleReservationError::Busy(LifecycleOperation::Attach));
        }
        if let Some(reservation) = self
            .lifecycle_reservation
            .as_ref()
            .filter(|reservation| self.lifecycle_reservation_holds(reservation, ttl, now))
        {
            return Err(LifecycleReservationError::Busy(reservation.op));
        }
        self.lifecycle_generation
            .checked_add(1)
            .ok_or(LifecycleReservationError::GenerationOverflow)
    }

    /// Acquire exclusive durable ownership of the next lifecycle generation.
    ///
    /// Even a reservation for the same operation belongs to a peer: operation
    /// kind is not an identity. A caller that already owns a reservation must
    /// retain its returned generation and use
    /// [`Self::lifecycle_reservation_is_owned`] rather than reacquiring by kind.
    pub fn try_acquire_lifecycle_reservation(
        &mut self,
        operation: LifecycleOperation,
        ttl: crate::time::Duration,
        now: Timestamp,
    ) -> Result<u64, LifecycleReservationError> {
        if operation == LifecycleOperation::Capture && self.has_unresolved_acp_establishment() {
            return Err(LifecycleReservationError::Superseded);
        }
        if operation != LifecycleOperation::Trash && self.has_pending_trash() {
            return Err(LifecycleReservationError::Busy(LifecycleOperation::Trash));
        }
        // Stop must be able to fence a sandbox hook that outlives the request to stop it.
        // Handoffs, host launches and unrelated lifecycle work keep their existing admission.
        let supersedes_launch = operation == LifecycleOperation::Stop
            && self.is_sandboxed()
            && self.status != Status::Creating
            && self.terminal_handoff.is_none()
            && self.pending_attach_move.is_none()
            && self.lifecycle_reservation_is_owned(
                LifecycleOperation::Launch,
                self.lifecycle_generation,
            );
        let generation = if supersedes_launch {
            self.lifecycle_generation
                .checked_add(1)
                .ok_or(LifecycleReservationError::GenerationOverflow)?
        } else {
            self.next_available_lifecycle_generation(ttl, now)?
        };
        self.lifecycle_generation = generation;
        self.failed_purge = None;
        self.lifecycle_reservation = Some(LifecycleReservation {
            op: operation,
            generation,
            at: now,
            owner: None,
        });
        Ok(generation)
    }

    pub fn lifecycle_reservation_is_owned(
        &self,
        operation: LifecycleOperation,
        generation: u64,
    ) -> bool {
        self.lifecycle_generation == generation
            && matches!(
                &self.lifecycle_reservation,
                Some(reservation)
                    if reservation.op == operation && reservation.generation == generation
            )
    }

    /// Whether a failed creation still owns its durable row, so its rollback
    /// may run. Launch reservation ownership is not usable as proof: every
    /// post-launch failure releases that reservation first. The row is ours
    /// when its durable generation is the one the creation published and any
    /// reservation still present belongs to that same generation; a newer
    /// generation means another owner took it, and the rollback is refused.
    pub fn creation_rollback_is_owned(&self, generation: u64) -> bool {
        self.lifecycle_generation == generation
            && self
                .lifecycle_reservation
                .as_ref()
                .is_none_or(|reservation| reservation.generation == generation)
    }

    pub fn has_pending_trash(&self) -> bool {
        self.is_trashed()
            && self.lifecycle_reservation_is_owned(
                LifecycleOperation::Trash,
                self.lifecycle_generation,
            )
    }

    /// A returned attempt no longer owns a live lease, but unconfirmed paths remain fenced.
    pub fn retire_trash_reservation_if_owned(&mut self, generation: u64, now: Timestamp) -> bool {
        if !self.has_pending_trash()
            || !self.lifecycle_reservation_is_owned(LifecycleOperation::Trash, generation)
        {
            return false;
        }
        if let Some(reservation) = &mut self.lifecycle_reservation {
            reservation.at = reservation.at.min(now - Self::LIFECYCLE_RESERVATION_TTL);
        }
        true
    }

    pub fn has_fresh_lifecycle_reservation(&self, now: Timestamp) -> bool {
        self.lifecycle_reservation
            .as_ref()
            .is_some_and(|reservation| {
                self.lifecycle_reservation_holds(reservation, Self::LIFECYCLE_RESERVATION_TTL, now)
            })
    }

    pub fn has_fresh_launch_reservation(&self, now: Timestamp) -> bool {
        self.has_fresh_lifecycle_reservation(now)
            && self
                .lifecycle_reservation
                .as_ref()
                .is_some_and(|reservation| reservation.op == LifecycleOperation::Launch)
    }

    pub fn release_lifecycle_reservation_if_owned(
        &mut self,
        operation: LifecycleOperation,
        generation: u64,
    ) -> bool {
        if self.lifecycle_reservation_is_owned(operation, generation) {
            self.lifecycle_reservation = None;
            true
        } else {
            false
        }
    }

    /// Consume an exact native stop observation after original execution retirement.
    /// The caller validates the structured target and compares its observed registry stop token.
    pub fn resume_structured_after_retirement(
        &mut self,
        observed_generation: u64,
    ) -> Result<u64, LifecycleReservationError> {
        if self.lifecycle_generation != observed_generation {
            return Err(LifecycleReservationError::Superseded);
        }
        let stopped =
            if self.lifecycle_reservation_is_owned(LifecycleOperation::Stop, observed_generation) {
                self.lifecycle_reservation.take()
            } else {
                None
            };
        let generation = match self.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Self::LIFECYCLE_RESERVATION_TTL,
            Timestamp::now(),
        ) {
            Ok(generation) => generation,
            Err(error) => {
                if let Some(stopped) = stopped {
                    self.lifecycle_reservation = Some(stopped);
                }
                return Err(error);
            }
        };
        self.status = Status::Idle;
        self.idle_dormant_since = None;
        self.set_idle_entry(None);
        self.last_error.clear();
        self.last_error_evidence = None;
        self.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
        Ok(generation)
    }

    /// Clear a crashed owner's reservation. The generation is
    /// deliberately retained as the monotonic cache/result revision.
    pub fn clear_expired_lifecycle_reservation(
        &mut self,
        ttl: crate::time::Duration,
        now: Timestamp,
    ) -> bool {
        if self.terminal_handoff.is_some() || self.has_pending_trash() {
            return false;
        }
        if matches!(
            &self.lifecycle_reservation,
            Some(reservation)
                if reservation.generation == self.lifecycle_generation
                    && !self.lifecycle_reservation_holds(reservation, ttl, now)
        ) {
            self.lifecycle_reservation = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn commit_lifecycle_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        restart: bool,
        expected: Option<&ConversationState>,
    ) -> Result<()> {
        let committed = storage.update(|instances, _groups| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id) else {
                return Ok(false);
            };
            if !stored.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation) {
                return Ok(false);
            }
            anyhow::ensure!(
                expected.is_none_or(|expected| expected.matches_launch_observation(stored)),
                LaunchIndeterminateCause::OwnershipUnproven
            );
            stored.status = self.status;
            stored.set_idle_entry(self.idle_entered_at);
            stored.last_accessed_at = self.last_accessed_at;
            stored.sandbox_info = self.sandbox_info.clone();
            stored.capture_started_at = self.capture_started_at;
            stored.launch_executable = self.launch_executable.clone();
            stored
                .launch_declaration
                .clone_from(&self.launch_declaration);
            stored
                .host_terminal_takeover_owner
                .clone_from(&self.host_terminal_takeover_owner);
            stored
                .launched_startup_turns
                .clone_from(&self.launched_startup_turns);
            stored.active_execution = self.active_execution.clone();
            stored.sandbox_launch.clone_from(&self.sandbox_launch);
            if restart && stored.agent_session_id == self.agent_session_id {
                stored.resume_probe_failed_sid = self.resume_probe_failed_sid.clone();
            }
            stored.first_launch_names_agent = false;
            stored.unproven_native_birth_generation = None;
            stored.native_birth_checkpoint = None;
            stored.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
            Ok(true)
        })?;
        anyhow::ensure!(committed, LifecycleReservationError::Superseded);
        self.lifecycle_reservation = None;
        self.unproven_native_birth_generation = None;
        self.native_birth_checkpoint = None;
        self.first_launch_names_agent = false;
        Ok(())
    }

    pub(super) fn release_indeterminate_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        probe: &resume::LaunchProbe,
        sandbox_prior: Option<&resume::LaunchSandboxSnapshot>,
    ) -> Result<()> {
        let birth_proven = probe.probe_birth()?;
        let (status, unproven_birth) = storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.id)
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                LifecycleReservationError::Superseded
            );
            self.apply_indeterminate_launch(
                row,
                generation,
                &probe.expected,
                sandbox_prior,
                birth_proven,
            );
            Ok((row.status, row.unproven_native_birth_generation))
        })?;
        self.lifecycle_reservation = None;
        self.unproven_native_birth_generation = unproven_birth;
        self.status = status;
        Ok(())
    }

    pub fn restore_refused_restart_fields(
        &mut self,
        before: &Instance,
        admitted: &Instance,
        refused_status: Status,
    ) -> bool {
        if self.created_at != admitted.created_at
            || self.lifecycle_generation != admitted.lifecycle_generation
            || self.lifecycle_reservation.is_some()
        {
            return false;
        }

        // Tool and conversation settings share one namespace. Restore the group
        // only if no writer changed any of it since restart admission.
        macro_rules! restore_group {
            ($($field:ident),+ $(,)?) => {
                if $(self.$field == admitted.$field)&&+ {
                    $(self.$field.clone_from(&before.$field);)+
                }
            };
        }
        restore_group!(
            tool,
            account_pinned,
            detect_as,
            agent_session_id,
            agent_session_binding,
            pi_session_path,
            acp_session_id,
            acp_establishment,
            prior_tool_session_ids,
            resume_intent,
            resume_binding,
            acp_load_session_capable,
            resume_probe_failed_sid,
            active_execution,
            unwritten_pin,
            launch_declaration,
            sandbox_launch,
            acp_effort,
            acp_model_config,
            agent_model,
            agent_provider,
            import_pending,
            fork_pending,
            agent_name,
        );
        restore_group!(command);
        restore_group!(extra_args);
        restore_group!(last_accessed_at);
        restore_group!(archived_at);
        restore_group!(ignored_at);
        restore_group!(snoozed_until);
        if self.status == refused_status {
            self.status = before.status;
            restore_group!(idle_entered_at, idle_dormant_since);
        }
        true
    }

    /// [`Self::restore_refused_restart_fields`] for a failed account copy, keeping the launch's
    /// status. The launch may have captured a newer id of the old account, which holds that
    /// group back, so the account fields then return without the ids.
    pub fn restore_failed_carry_fields(&mut self, before: &Instance, admitted: &Instance) -> bool {
        if !self.restore_refused_restart_fields(before, admitted, Status::Starting) {
            return false;
        }
        if self.tool == admitted.tool && self.agent_name == admitted.agent_name {
            self.tool.clone_from(&before.tool);
            self.detect_as.clone_from(&before.detect_as);
            self.agent_name.clone_from(&before.agent_name);
            self.account_pinned = before.account_pinned;
            self.prior_tool_session_ids
                .clone_from(&before.prior_tool_session_ids);
            self.resume_probe_failed_sid
                .clone_from(&before.resume_probe_failed_sid);
            self.acp_load_session_capable = before.acp_load_session_capable;
        }
        true
    }

    pub(super) fn apply_indeterminate_launch(
        &self,
        row: &mut Instance,
        generation: u64,
        expected: &ConversationState,
        sandbox_prior: Option<&resume::LaunchSandboxSnapshot>,
        birth_proven: bool,
    ) {
        if expected.matches_launch_observation(row) {
            if birth_proven && row.unproven_native_birth_generation == Some(generation) {
                row.unproven_native_birth_generation = None;
                row.native_birth_checkpoint = None;
            }
            row.capture_started_at = self.capture_started_at;
            row.launch_executable.clone_from(&self.launch_executable);
            row.launch_declaration.clone_from(&self.launch_declaration);
            row.sandbox_launch.clone_from(&self.sandbox_launch);
            row.host_terminal_takeover_owner
                .clone_from(&self.host_terminal_takeover_owner);
            row.launched_startup_turns
                .clone_from(&self.launched_startup_turns);
            if let (Some(prior), Some(current), Some(stored)) = (
                sandbox_prior,
                self.sandbox_info.as_ref(),
                row.sandbox_info.as_mut(),
            ) {
                if stored.enabled
                    && current.enabled
                    && stored.container_name == prior.container_name
                    && stored.container_id == prior.container_id
                    && stored.container_workdir == prior.workdir
                    && current.container_name == prior.container_name
                    && (prior.container_id.is_none() || current.container_id == prior.container_id)
                {
                    stored
                        .container_workdir
                        .clone_from(&current.container_workdir);
                }
            }
        }
        if row.status == Status::Creating {
            row.status = Status::Starting;
        }
        row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
    }

    /// Settle a created launch only while its generation remains current.
    /// Readiness must not replace runtime activity admitted during the handshake.
    pub fn commit_created_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        status: Status,
    ) -> Result<()> {
        let idle = status == Status::Idle;
        let mut committed = false;
        let mut mutation = |instances: &mut Vec<Instance>,
                            _groups: &mut Vec<crate::session::Group>| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id) else {
                return Ok(());
            };
            if stored.lifecycle_generation != generation {
                return Ok(());
            }
            stored.status = status;
            stored.set_idle_entry(self.idle_entered_at.filter(|_| idle));
            stored.last_accessed_at = self.last_accessed_at;
            stored.sandbox_info = self.sandbox_info.clone();
            stored.capture_started_at = self.capture_started_at;
            stored.active_execution = self.active_execution.clone();
            stored.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
            committed = true;
            Ok(())
        };
        if idle {
            storage.commit_launch_ready(&mut mutation)?;
        } else {
            storage.commit(&mut mutation)?;
        }
        anyhow::ensure!(committed, LifecycleReservationError::Superseded);
        self.lifecycle_reservation = None;
        self.status = status;
        self.set_idle_entry(self.idle_entered_at.filter(|_| idle));
        Ok(())
    }

    /// Settle a created launch that no longer owns a reservation, keeping a
    /// failure to commit from masking the refusal that caused it.
    fn stamp_created_launch_status(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        status: Status,
    ) {
        if let Err(error) = self.commit_created_launch(storage, generation, status) {
            tracing::warn!(
                target: "session.store",
                session = %self.id,
                "could not settle a created launch as {status:?}: {error:#}"
            );
        }
    }

    /// Whether the row still carries the generation a creation published.
    fn creation_generation_is_current(
        &self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<bool> {
        Ok(storage
            .load()?
            .iter()
            .find(|instance| instance.id == self.id)
            .is_some_and(|stored| stored.lifecycle_generation == generation))
    }

    /// Invalidate old auxiliary continuations without claiming whole-session ownership.
    /// The caller retains title and lifecycle flocks through the resource effect.
    pub fn advance_auxiliary_generation_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<u64> {
        storage.check_available()?;
        let now = Timestamp::now();
        let (generation, establishment) = storage.update(|instances, _groups| {
            let stored = instances
                .iter_mut()
                .find(|instance| instance.id == self.id)
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                stored.lifecycle_generation == self.lifecycle_generation
                    && stored.title == self.title
                    && stored.source_profile == self.source_profile
                    && self.source_profile == storage.storage().profile(),
                LifecycleReservationError::Superseded
            );
            stored.ensure_startable()?;
            anyhow::ensure!(
                !matches!(stored.status, Status::Creating | Status::Deleting),
                LifecycleReservationError::Superseded
            );
            let generation =
                stored.next_available_lifecycle_generation(Self::LIFECYCLE_RESERVATION_TTL, now)?;
            stored.lifecycle_generation = generation;
            stored.rebase_acp_generation(storage.storage())?;
            // Availability above rejects every fresh current-generation owner.
            // Only an expired or already-inert marker can be discarded here.
            stored.lifecycle_reservation = None;
            Ok((generation, stored.acp_establishment.clone()))
        })?;
        self.lifecycle_generation = generation;
        self.acp_establishment = establishment;
        self.lifecycle_reservation = None;
        Ok(generation)
    }

    pub fn acquire_lifecycle_reservation(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        operation: LifecycleOperation,
        status: Option<Status>,
    ) -> Result<u64> {
        let now = Timestamp::now();
        let mut acquired = None;
        storage.update(|instances, _groups| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id) else {
                return Ok(());
            };
            let generation = stored
                .try_acquire_lifecycle_reservation(operation, Self::LIFECYCLE_RESERVATION_TTL, now)
                .map_err(|error| match error {
                    LifecycleReservationError::Busy(holder) => anyhow::Error::new(error).context(
                        format!("session {} is {}", self.id, lifecycle_busy_reason(holder)),
                    ),
                    LifecycleReservationError::GenerationOverflow => anyhow::Error::new(error)
                        .context(format!("session {} lifecycle generation overflow", self.id)),
                    LifecycleReservationError::Superseded => anyhow::Error::new(error),
                })?;
            if let Some(status) = status {
                stored.status = status;
                if status != Status::Idle {
                    stored.set_idle_entry(None);
                }
            }
            stored.rebase_acp_generation(storage.storage())?;
            acquired = Some((
                generation,
                stored.lifecycle_reservation.clone(),
                stored.acp_establishment.clone(),
            ));
            Ok(())
        })?;
        let Some((generation, reservation, establishment)) = acquired else {
            anyhow::bail!("session {} no longer exists", self.id);
        };
        self.lifecycle_generation = generation;
        self.failed_purge = None;
        self.acp_establishment = establishment;
        self.lifecycle_reservation = reservation;
        if let Some(status) = status {
            self.status = status;
            if status != Status::Idle {
                self.set_idle_entry(None);
            }
        }
        Ok(generation)
    }

    /// Retain this guard from acquisition through hooks, store copies and the final commit.
    /// Host launches and non-Launch operations keep their ordinary, non-renewing TTL.
    pub fn hold_sandbox_launch_reservation(
        &self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<Option<SandboxLaunchRenewal>> {
        anyhow::ensure!(
            self.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
            LifecycleReservationError::Superseded
        );
        storage.lifecycle_lease_started(&self.id, generation, self.is_sandboxed());
        if !self.is_sandboxed() {
            return Ok(None);
        }
        let renewal = SandboxLaunchRenewal::start(
            storage.lifecycle_renewal_store()?,
            self.id.clone(),
            generation,
        )?;
        Ok(Some(renewal))
    }

    pub fn finish_lifecycle_status(
        &mut self,
        operation: LifecycleOperation,
        generation: u64,
        status: Status,
    ) -> bool {
        if !self.release_lifecycle_reservation_if_owned(operation, generation) {
            return false;
        }
        self.status = status;
        if status != Status::Idle {
            self.set_idle_entry(None);
        }
        true
    }

    pub(super) fn commit_lifecycle_status(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        operation: LifecycleOperation,
        generation: u64,
        status: Status,
    ) -> Result<()> {
        let committed = storage.update(|instances, _groups| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id) else {
                return Ok(false);
            };
            Ok(stored.finish_lifecycle_status(operation, generation, status))
        })?;
        anyhow::ensure!(committed, LifecycleReservationError::Superseded);
        self.lifecycle_reservation = None;
        self.status = status;
        if status != Status::Idle {
            self.set_idle_entry(None);
        }
        Ok(())
    }

    pub fn release_lifecycle_reservation(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        operation: LifecycleOperation,
    ) -> Result<()> {
        let generation = self.lifecycle_generation;
        let released = storage.update(|instances, _groups| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id) else {
                return Ok(false);
            };
            Ok(stored.release_lifecycle_reservation_if_owned(operation, generation))
        })?;
        anyhow::ensure!(
            released,
            "session {} disappeared or lost its lifecycle reservation before release",
            self.id
        );
        self.lifecycle_reservation = None;
        Ok(())
    }

    /// Reacquire launch locks after user hooks, preserving the global
    /// title-before-lifecycle order and failing the reservation consistently.
    pub fn reacquire_launch_locks_after_hooks(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        hook_result: Result<()>,
    ) -> Result<(
        crate::session::storage::StorageFlock,
        crate::session::storage::StorageFlock,
    )> {
        let title_lock = match crate::session::storage::acquire_session_title_lock(&self.id)
            .context("failed to reacquire instance title lock after hooks")
        {
            Ok(lock) => lock,
            Err(error) => {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        };
        let lifecycle_lock = match storage
            .storage()
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to reacquire instance lifecycle lock after hooks")
        {
            Ok(lock) => lock,
            Err(error) => {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                return Err(error);
            }
        };
        if let Err(error) = self.reconcile_from_store(storage) {
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        // The hooks ran without the lifecycle lock, so a peer may have archived or trashed the
        // row meanwhile. The reconcile above reread it under the lock we just took back.
        if let Err(blocked) = self.ensure_startable() {
            return Err(self.release_blocked_launch(storage, generation, blocked.into()));
        }
        // Advisory cancellation may have preceded a failed Stop commit. Only
        // durable ownership, not that signal or its hook error, proves supersession.
        self.ensure_reservation_current_or_fail(storage, generation)?;
        if let Err(error) = hook_result {
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        // Without an owner the reservation only expires, so this never fails a launch.
        if let Err(error) = crate::process::reservation_owner(std::process::id())
            .and_then(|owner| self.set_launch_owner(storage, generation, Some(owner)))
        {
            tracing::debug!(target: "session.lifecycle", session = %self.id, %error,
                "launch owner not recorded");
        }
        Ok((title_lock, lifecycle_lock))
    }

    /// Name the process whose death frees this launch, or `None` before user hooks
    /// run: they outlive a killed owner, so a peer must not start beside them.
    pub(super) fn set_launch_owner(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        owner: Option<crate::process::ReservationOwner>,
    ) -> Result<()> {
        // With nothing to clear, a store that refuses writes must not fail the hooks.
        if owner.is_none()
            && !storage.load()?.iter().any(|row| {
                row.id == self.id
                    && row
                        .lifecycle_reservation
                        .as_ref()
                        .is_some_and(|reservation| reservation.owner.is_some())
            })
        {
            return Ok(());
        }
        self.lifecycle_reservation = storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.id)
                .filter(|row| {
                    row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
                })
                .ok_or(LifecycleReservationError::Superseded)?;
            if let Some(reservation) = &mut row.lifecycle_reservation {
                reservation.owner = owner;
            }
            Ok(row.lifecycle_reservation.clone())
        })?;
        Ok(())
    }

    /// Reacquire the launch locks after the ACP handshake, for a creation
    /// whose reservation its registration window already released.
    ///
    /// The handshake is a wait, not a durable effect, and it is fenced by the
    /// supervisor instead: `acp::supervisor::launch::admit_durable_launch`
    /// re-reads the row under this same lifecycle lock before and after the
    /// handshake and retires the runner when a peer took it meanwhile. What
    /// this adds is the settle, which must not stamp a status onto a row a
    /// peer now owns, hence the generation the creation published in place of
    /// the reservation it gave up.
    pub fn reacquire_created_launch_locks_after_handshake(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        handshake: Result<()>,
    ) -> Result<(
        crate::session::storage::StorageFlock,
        crate::session::storage::StorageFlock,
    )> {
        let title_lock = match crate::session::storage::acquire_session_title_lock(&self.id) {
            Ok(lock) => lock,
            Err(error) => {
                self.stamp_created_launch_status(storage, generation, Status::Error);
                return Err(error).context("failed to reacquire instance title lock after hooks");
            }
        };
        let lifecycle_lock = match storage.storage().acquire_instance_lifecycle_lock(&self.id) {
            Ok(lock) => lock,
            Err(error) => {
                self.stamp_created_launch_status(storage, generation, Status::Error);
                return Err(error)
                    .context("failed to reacquire instance lifecycle lock after hooks");
            }
        };
        // The supervisor's admission ran without these flocks, so reread the
        // row under the one just taken back before deciding anything from it.
        if let Err(error) = self.reconcile_from_store(storage) {
            self.stamp_created_launch_status(storage, generation, Status::Error);
            return Err(error);
        }
        // A structured launch owns no pane, so a refusal settles as stopped
        // where `release_blocked_launch` would have kept a live pane idle.
        if let Err(blocked) = self.ensure_startable() {
            self.stamp_created_launch_status(storage, generation, Status::Stopped);
            return Err(blocked.into());
        }
        if let Err(error) = handshake {
            self.stamp_created_launch_status(storage, generation, Status::Error);
            return Err(error);
        }
        anyhow::ensure!(
            self.creation_generation_is_current(storage, generation)?,
            LifecycleReservationError::Superseded
        );
        Ok((title_lock, lifecycle_lock))
    }

    /// Release a refused launch without stamping a launch error.
    pub(super) fn release_blocked_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        refusal: anyhow::Error,
    ) -> anyhow::Error {
        let live_pane = self
            .tmux_session()
            .is_ok_and(|session| session.exists() && !session.is_pane_dead());
        let status = if live_pane {
            Status::Idle
        } else {
            Status::Stopped
        };
        // The commit releases only a reservation this launch still owns.
        if let Err(error) =
            self.commit_lifecycle_status(storage, LifecycleOperation::Launch, generation, status)
        {
            if !error.is::<LifecycleReservationError>() {
                tracing::warn!(
                    target: "session.store",
                    session = %self.id,
                    "could not release the launch reservation of a refused start: {error:#}"
                );
                return refusal
                    .context(crate::session::storage::RefusedLaunchRelease { generation, status });
            }
        }
        refusal
    }

    fn lifecycle_reservation_is_current(
        &self,
        storage: &dyn crate::session::SessionStore,
        operation: LifecycleOperation,
        generation: u64,
    ) -> Result<bool> {
        Ok(storage
            .load()?
            .iter()
            .find(|instance| instance.id == self.id)
            .is_some_and(|stored| stored.lifecycle_reservation_is_owned(operation, generation)))
    }

    fn reservation_is_current(
        &self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<bool> {
        self.lifecycle_reservation_is_current(storage, LifecycleOperation::Launch, generation)
    }

    fn ensure_reservation_current(
        &self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<()> {
        if self.reservation_is_current(storage, generation)? {
            return Ok(());
        }
        Err(LifecycleReservationError::Superseded.into())
    }

    fn ensure_reservation_current_or_fail(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<()> {
        match self.ensure_reservation_current(storage, generation) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.fail_reserved_launch(storage, generation, &error, None, None);
                Err(error)
            }
        }
    }

    pub(super) fn fail_reserved_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
        error: &anyhow::Error,
        cleanup: Option<&super::resume::LaunchProbe>,
        prior: Option<&ConversationState>,
    ) {
        let Ok(rows) = storage.load() else {
            return;
        };
        let Some(row) = rows.iter().find(|row| row.id == self.id) else {
            return;
        };
        if !row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation) {
            return;
        }
        self.recovered_fork_child = None;
        let cleanup = cleanup.filter(|probe| {
            !error.is::<super::kill::RuntimeRemovedCleanupFailed>()
                && !error.is::<crate::session::NativeStoreUnavailable>()
                && !error.is::<crate::session::SessionCommitApplied>()
                && (probe.expected.matches_launch_observation(row)
                    || prior.is_some_and(|prior| prior.matches(row)))
        });
        let scope_failure = cleanup.and_then(|probe| self.clean_failed_launch_runtime(probe).err());
        self.last_error_evidence = None;
        self.last_error.set(
            if let Some(failure) =
                error.downcast_ref::<crate::session::conversation_carry::CarryFailed>()
            {
                tracing::warn!(target: "session.store", session = %self.id, error = %format_args!("{error:#}"), "account copy failed");
                failure.to_string()
            } else if let Some(refusal) =
                error.downcast_ref::<crate::session::conversation_carry::ForkCopyRefusal>()
            {
                tracing::warn!(target: "session.store", session = %self.id, error = %format_args!("{error:#}"), "fork copy failed");
                refusal.to_string()
            } else if let Some(refusal) = error.downcast_ref::<ManagedResumeRefused>() {
                tracing::warn!(
                    target: "session.store",
                    session = %self.id,
                    cause = refusal.0.as_str(),
                    error = %format_args!("{error:#}"),
                    "managed resume refused"
                );
                let message = refusal.0.message();
                if let Some(scope) = scope_failure.as_ref() {
                    tracing::warn!(
                        target: "session.store",
                        session = %self.id,
                        error = %format_args!("{scope:#}"),
                        "scope retirement remains unproven after managed resume refusal"
                    );
                    format!("{message}\nScope retirement remains unproven.")
                } else {
                    message.into()
                }
            } else if let Some(failure) =
                error.downcast_ref::<crate::migrations::SandboxMigrationError>()
            {
                tracing::warn!(target: "session.store", session = %self.id, error = %format_args!("{error:#}"), "sandbox migration did not complete");
                let message = failure.api_code().sandbox_migration_message().unwrap();
                match scope_failure {
                    Some(_) => format!("{message}\nScope retirement remains unproven."),
                    None => message.into(),
                }
            } else {
                match scope_failure {
                    Some(scope) => {
                        format!("{error:#}; scope retirement remains unproven: {scope:#}")
                    }
                    None => format!("{error:#}"),
                }
            },
        );
        if let Err(commit_error) = self.commit_lifecycle_status(
            storage,
            LifecycleOperation::Launch,
            generation,
            Status::Error,
        ) {
            tracing::warn!(target: "session.lifecycle", session = %self.id, error = %commit_error,
                "launch-failure status commit failed"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn host_launch_hold_binds_without_requesting_a_renewal_store() -> Result<()> {
        use crate::session::{SessionMutation, SessionStore, Storage};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        struct HostStore {
            storage: Storage,
            renewal_requests: AtomicUsize,
        }
        impl SessionStore for HostStore {
            fn storage(&self) -> &Storage {
                &self.storage
            }
            fn load(&self) -> Result<Vec<Instance>> {
                self.storage.load()
            }
            fn try_load(&self) -> Result<Option<Vec<Instance>>> {
                self.storage.try_load()
            }
            fn check_available(&self) -> Result<()> {
                self.storage.check_available()
            }
            fn configuration(
                &self,
                profile: Option<&str>,
            ) -> Result<crate::session::config::Config> {
                self.storage.configuration(profile)
            }
            fn commit(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
                self.storage.commit(mutation)
            }
            fn managed_capture_store_is_exclusive(
                &self,
                current: &Instance,
                backend: crate::agents::SessionCaptureBackend,
                current_store: &std::path::Path,
            ) -> Result<bool> {
                self.storage
                    .managed_capture_store_is_exclusive(current, backend, current_store)
            }
            fn commit_sandbox_checkpoint(
                &self,
                checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<
                    '_,
                >,
            ) -> Result<()> {
                self.storage.commit_sandbox_checkpoint(checkpoint)
            }
            fn migrate_sandbox_store(
                &self,
                id: &str,
                runtime: &crate::containers::ContainerRuntime,
            ) -> Result<()> {
                self.storage.migrate_sandbox_store(id, runtime)
            }
            fn lifecycle_renewal_store(&self) -> Result<Arc<dyn SessionStore>> {
                self.renewal_requests.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("host preparation must not request renewal custody")
            }
        }
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("host hold", "/tmp");
        row.source_profile = "default".into();
        let generation = row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            Timestamp::now(),
        )?;
        let original = row.lifecycle_reservation.clone();
        let storage = Storage::new_unwatched("default")?;
        storage.update(|rows, _| {
            *rows = vec![row.clone()];
            Ok(())
        })?;
        let store = HostStore {
            storage,
            renewal_requests: AtomicUsize::new(0),
        };
        assert!(
            row.hold_sandbox_launch_reservation(&store, generation)?
                .is_none(),
            "production host acquisition returns no renewal guard"
        );
        assert_eq!(store.renewal_requests.load(Ordering::SeqCst), 0);
        assert_eq!(store.load()?[0].lifecycle_reservation, original);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn cancelled_hook_reports_superseded_only_when_durable_launch_ownership_changed() -> Result<()>
    {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default")?;
        for superseded in [false, true] {
            let mut row = Instance::new("cancelled hook", "/tmp");
            row.source_profile = "default".into();
            let generation = row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )?;
            storage.update(|rows, _| {
                *rows = vec![row.clone()];
                Ok(())
            })?;
            if superseded {
                storage.update(|rows, _| {
                    rows[0].release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation,
                    );
                    rows[0].try_acquire_lifecycle_reservation(
                        LifecycleOperation::Stop,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        Timestamp::now(),
                    )?;
                    rows[0].status = Status::Stopped;
                    Ok(())
                })?;
            }
            let hook_error = anyhow::Error::new(crate::containers::error::DockerError::Cancelled(
                "preparation fixture".into(),
            ));
            let error = row
                .reacquire_launch_locks_after_hooks(&storage, generation, Err(hook_error))
                .err()
                .expect("cancelled hooks cannot finish launch");
            assert_eq!(
                error.downcast_ref::<LifecycleReservationError>()
                    == Some(&LifecycleReservationError::Superseded),
                superseded
            );
            if superseded {
                let current = storage.load()?.remove(0);
                assert_eq!(current.lifecycle_generation, generation + 1);
                assert_eq!(current.status, Status::Stopped);
            } else {
                assert!(
                    error.is::<crate::containers::error::DockerError>(),
                    "advisory cancellation alone is not durable supersession"
                );
            }
        }
        Ok(())
    }

    fn sandbox_renewal_fixture() -> Result<(crate::session::Storage, Instance, u64, Timestamp)> {
        let storage = crate::session::Storage::new_unwatched("default")?;
        let mut row = Instance::new("renewed launch", "/tmp");
        row.source_profile = "default".into();
        row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "image": "test-image", "container_name": "renewed-launch"
        }))?);
        let now = Timestamp::now();
        let generation = row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            now,
        )?;
        storage.update(|rows, _| {
            *rows = vec![row.clone()];
            Ok(())
        })?;
        Ok((storage, row, generation, now))
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_launch_renewal_outlives_original_window_until_last_work_owner_drops() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let (storage, row, generation, now) = sandbox_renewal_fixture()?;
        let owned = crate::session::SessionStore::lifecycle_renewal_store(&storage)?;
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (stop, receiver) = std::sync::mpsc::channel();
        let first = SandboxLaunchRenewal {
            _lifetime: std::sync::Arc::new(LaunchRenewalLifetime {
                active: active.clone(),
                stop,
            }),
        };
        let work = first.clone();
        drop(first);
        let window = crate::time::Duration::milliseconds(60);
        // Inject time across two original windows, as hooks and then a durable copy run.
        for step in 1..=12 {
            assert!(SandboxLaunchRenewal::renew(
                owned.as_ref(),
                &row.id,
                generation,
                &active,
                window,
                || now + crate::time::Duration::milliseconds(step * 10),
            )?);
        }
        let last = storage.load()?.remove(0).lifecycle_reservation.unwrap();
        assert_eq!(last.at, now + window * 2);
        storage.update(|rows, _| {
            let stored = &mut rows[0];
            stored.merge_from_tui(&row);
            stored.merge_post_start(&row);
            let mut edited = row.clone();
            edited.pinned_at = Some(now);
            stored.merge_user_action_diff(&row, &edited);
            assert_eq!(
                stored.try_acquire_lifecycle_reservation(
                    LifecycleOperation::Capture,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    now + Instance::SANDBOX_PREPARATION_WINDOW,
                ),
                Err(LifecycleReservationError::Busy(LifecycleOperation::Launch)),
                "stale metadata edits must not roll the renewed lease back to its original expiry"
            );
            Ok(())
        })?;
        drop(work);
        assert_eq!(receiver.try_recv(), Ok(()));
        assert!(!SandboxLaunchRenewal::renew(
            owned.as_ref(),
            &row.id,
            generation,
            &active,
            window,
            || last.at + crate::time::Duration::milliseconds(10),
        )?);
        assert_eq!(
            storage.load()?[0].lifecycle_reservation.as_ref(),
            Some(&last)
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_launch_renewal_writes_while_launch_owns_outer_locks() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let (storage, row, generation, now) = sandbox_renewal_fixture()?;
        let owned = crate::session::SessionStore::lifecycle_renewal_store(&storage)?;
        let title = crate::session::acquire_session_title_lock(&row.id)?;
        let lifecycle = storage.acquire_instance_lifecycle_lock(&row.id)?;
        // Image work retains this shared transition while hooks release it entirely.
        let transition = storage.acquire_write_transition()?;
        let (written, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let outcome = SandboxLaunchRenewal::renew(
                owned.as_ref(),
                &row.id,
                generation,
                &std::sync::atomic::AtomicBool::new(true),
                crate::time::Duration::milliseconds(60),
                || now + crate::time::Duration::milliseconds(10),
            );
            _ = written.send(outcome);
        });
        let outcome = result.recv_timeout(std::time::Duration::from_secs(1));
        // Release before asserting/joining so an accidental lifecycle-lock wait cannot wedge CI.
        drop(transition);
        drop(lifecycle);
        drop(title);
        worker.join().expect("renewal worker panicked");
        assert!(outcome.context("renewal waited for its own launch's outer locks")??);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_launch_renewal_cannot_revive_after_silence_supersession_or_stop() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let window = crate::time::Duration::milliseconds(60);
        for (supersedes, released) in [
            (None, false),
            (Some(LifecycleOperation::Launch), false),
            (Some(LifecycleOperation::Stop), false),
            (Some(LifecycleOperation::Stop), true),
        ] {
            let (storage, row, generation, now) = sandbox_renewal_fixture()?;
            let active = std::sync::atomic::AtomicBool::new(true);
            let at = if let Some(operation) = supersedes {
                storage.update(|rows, _| {
                    let row = &mut rows[0];
                    // Stop supersedes the live lease; a new launch can acquire only after release.
                    if operation == LifecycleOperation::Launch {
                        row.release_lifecycle_reservation_if_owned(
                            LifecycleOperation::Launch,
                            generation,
                        );
                    }
                    let next = row.try_acquire_lifecycle_reservation(
                        operation,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        now + window / 6,
                    )?;
                    if released {
                        row.release_lifecycle_reservation_if_owned(operation, next);
                    }
                    Ok(())
                })?;
                now + window / 3
            } else {
                now + window
            };
            let before = storage.load()?.remove(0);
            assert!(!SandboxLaunchRenewal::renew(
                &storage,
                &row.id,
                generation,
                &active,
                window,
                || at,
            )?);
            let after = storage.load()?.remove(0);
            assert_eq!(after.lifecycle_generation, before.lifecycle_generation);
            assert_eq!(after.lifecycle_reservation, before.lifecycle_reservation);
            if supersedes.is_none() {
                // A genuinely silent owner can be recovered; later renewals still cannot return it.
                let recovered_at = now + Instance::SANDBOX_PREPARATION_WINDOW;
                storage.update(|rows, _| {
                    let recovered = &mut rows[0];
                    assert!(recovered.clear_expired_lifecycle_reservation(
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        recovered_at,
                    ));
                    recovered.try_acquire_lifecycle_reservation(
                        LifecycleOperation::Launch,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        recovered_at,
                    )?;
                    Ok(())
                })?;
                assert!(!SandboxLaunchRenewal::renew(
                    &storage,
                    &row.id,
                    generation,
                    &active,
                    window,
                    || recovered_at + window / 6,
                )?);
                assert!(storage.load()?[0]
                    .lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation + 1));
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_launch_renewal_delayed_past_expiry_samples_clock_under_transaction() -> Result<()> {
        use crate::session::{SessionMutation, SessionStore, Storage};
        use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
        use std::sync::{mpsc, Arc, Mutex};

        // This store gates inside the real locked storage mutation. Advancing
        // the injected clock needs no sleep and cannot race the expiry check.
        struct GatedStore {
            storage: Storage,
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl SessionStore for GatedStore {
            fn storage(&self) -> &Storage {
                &self.storage
            }
            fn load(&self) -> Result<Vec<Instance>> {
                self.storage.load()
            }
            fn try_load(&self) -> Result<Option<Vec<Instance>>> {
                self.storage.try_load()
            }
            fn check_available(&self) -> Result<()> {
                self.storage.check_available()
            }
            fn configuration(
                &self,
                profile: Option<&str>,
            ) -> Result<crate::session::config::Config> {
                self.storage.configuration(profile)
            }
            fn commit(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
                self.storage.commit(mutation)
            }
            fn managed_capture_store_is_exclusive(
                &self,
                current: &Instance,
                backend: crate::agents::SessionCaptureBackend,
                current_store: &std::path::Path,
            ) -> Result<bool> {
                self.storage
                    .managed_capture_store_is_exclusive(current, backend, current_store)
            }
            fn commit_sandbox_checkpoint(
                &self,
                checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<
                    '_,
                >,
            ) -> Result<()> {
                self.storage.commit_sandbox_checkpoint(checkpoint)
            }
            fn migrate_sandbox_store(
                &self,
                id: &str,
                runtime: &crate::containers::ContainerRuntime,
            ) -> Result<()> {
                self.storage.migrate_sandbox_store(id, runtime)
            }
            fn commit_launch_renewal(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
                self.storage.commit_launch_renewal(&mut |rows, groups| {
                    self.entered.send(())?;
                    self.release.lock().unwrap().recv()?;
                    mutation(rows, groups)
                })
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        let (storage, row, generation, now) = sandbox_renewal_fixture()?;
        let window = crate::time::Duration::milliseconds(60);
        let elapsed = Arc::new(AtomicI64::new(10));
        let (entered, waiting) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let gated = GatedStore {
            storage,
            entered,
            release: Mutex::new(released),
        };
        let id = row.id.clone();
        let clock = elapsed.clone();
        let worker = std::thread::spawn(move || {
            let renewed = SandboxLaunchRenewal::renew(
                &gated,
                &id,
                generation,
                &AtomicBool::new(true),
                window,
                || now + crate::time::Duration::milliseconds(clock.load(Ordering::SeqCst)),
            );
            (gated, renewed)
        });
        let entered = waiting.recv_timeout(std::time::Duration::from_secs(1));
        elapsed.store(61, Ordering::SeqCst);
        // Always release and join before asserting, including on a broken implementation.
        let released = release.send(());
        let (gated, renewed) = worker.join().expect("renewal worker panicked");
        entered.context("renewal did not reach its locked transaction")?;
        released?;
        assert!(!renewed?, "the lease expired while renewal waited");
        let retained = gated.storage.load()?.remove(0);
        assert_eq!(retained.lifecycle_generation, generation);
        assert_eq!(retained.lifecycle_reservation, row.lifecycle_reservation);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_launch_renewal_refuses_a_replaced_storage_root() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let (storage, row, generation, now) = sandbox_renewal_fixture()?;
        let owned = crate::session::SessionStore::lifecycle_renewal_store(&storage)?;
        let root = storage.sessions_path().parent().unwrap();
        std::fs::rename(root, root.with_file_name("retained-default"))?;
        std::fs::create_dir(root)?;
        let replacement = crate::session::Storage::new_unwatched("default")?;
        replacement.update(|rows, _| {
            *rows = vec![row.clone()];
            Ok(())
        })?;
        assert!(SandboxLaunchRenewal::renew(
            owned.as_ref(),
            &row.id,
            generation,
            &std::sync::atomic::AtomicBool::new(true),
            crate::time::Duration::milliseconds(60),
            || now + crate::time::Duration::milliseconds(10),
        )
        .is_err());
        assert_eq!(
            replacement.load()?[0].lifecycle_reservation,
            row.lifecycle_reservation
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_launch_renewal_refuses_an_undecodable_row_ordinary_writes_quarantine() -> Result<()>
    {
        let _home = crate::session::test_support::isolate_app_dir();
        let (storage, row, generation, now) = sandbox_renewal_fixture()?;
        let owned = crate::session::SessionStore::lifecycle_renewal_store(&storage)?;
        let path = storage.sessions_path();
        let mut rows: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(path)?)?;
        rows.push(serde_json::json!({ "title": "undecodable" }));
        let bytes = serde_json::to_vec_pretty(&rows)?;
        std::fs::write(path, &bytes)?;
        let renew = || {
            SandboxLaunchRenewal::renew(
                owned.as_ref(),
                &row.id,
                generation,
                &std::sync::atomic::AtomicBool::new(true),
                crate::time::Duration::milliseconds(60),
                || now + crate::time::Duration::milliseconds(10),
            )
        };
        assert!(renew().is_err());
        assert_eq!(std::fs::read(path)?, bytes);
        crate::session::SessionStore::commit(&storage, &mut |_, _| Ok(()))?;
        assert!(path.with_file_name("sessions.corrupt.jsonl").exists());
        assert!(renew()?);
        Ok(())
    }

    #[test]
    fn sandbox_stop_supersession_preserves_unrelated_reservation_ttls() -> Result<()> {
        let now = Timestamp::now();
        for (sandboxed, operation) in [
            (false, LifecycleOperation::Launch),
            (true, LifecycleOperation::Stop),
            (true, LifecycleOperation::Capture),
            (true, LifecycleOperation::Launch),
        ] {
            let mut row = Instance::new("unrelated lease", "/tmp");
            if sandboxed && operation == LifecycleOperation::Launch {
                // Creation cancellation remains the creation service's own protocol.
                row.status = Status::Creating;
            }
            if sandboxed {
                row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "test-image", "container_name": "unrelated"
                }))?);
            }
            row.try_acquire_lifecycle_reservation(
                operation,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            )?;
            assert_eq!(
                row.try_acquire_lifecycle_reservation(
                    LifecycleOperation::Stop,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    now,
                ),
                Err(LifecycleReservationError::Busy(operation))
            );
            assert_eq!(
                row.has_fresh_lifecycle_reservation(now + Instance::LIFECYCLE_RESERVATION_TTL),
                sandboxed && operation == LifecycleOperation::Launch,
            );
        }
        Ok(())
    }

    #[test]
    fn refused_restart_restores_the_last_launch() {
        let mut before = Instance::new("pinned", "/tmp");
        before.unwritten_pin = Some(UnwrittenPin {
            session_id: "sid".into(),
            launch_id: "launch-1".into(),
        });
        before.launch_declaration = Some(LaunchDeclaration {
            plugin: "aoe.capture".into(),
            command: "claude".into(),
        });
        let admitted = Instance::new("pinned", "/tmp");
        let mut row = admitted.clone();
        assert!(row.restore_refused_restart_fields(&before, &admitted, Status::Starting));
        assert_eq!(row.unwritten_pin, before.unwritten_pin);
        assert_eq!(row.launch_declaration, before.launch_declaration);

        // A failed copy gets its account back although a capture holds the group.
        let mut admitted = admitted;
        admitted.tool = "b".into();
        let mut row = admitted.clone();
        row.agent_session_id = Some("captured".into());
        assert!(row.restore_failed_carry_fields(&before, &admitted));
        assert_eq!(row.tool, before.tool);
        assert_eq!(row.agent_session_id.as_deref(), Some("captured"));
    }

    #[test]
    #[serial_test::serial]
    fn refused_launch_release_retries_only_its_owned_reservation() -> Result<()> {
        use crate::session::SessionStore;

        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default")?;
        for superseded in [false, true] {
            let mut row = Instance::new("refused send", "/tmp");
            row.source_profile = "default".into();
            let generation = row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )?;
            storage.update(|rows, _| {
                *rows = vec![row.clone()];
                Ok(())
            })?;
            let refusal = {
                let _fault = storage.fail_writes_for_test();
                row.release_blocked_launch(&storage, generation, anyhow::anyhow!("input refused"))
            };
            let debt = refusal
                .downcast_ref::<crate::session::storage::RefusedLaunchRelease>()
                .expect("preserve release debt on write failure");
            assert!(storage.load()?[0]
                .lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation));
            if superseded {
                storage.update(|rows, _| {
                    let row = &mut rows[0];
                    assert!(row.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation
                    ));
                    row.try_acquire_lifecycle_reservation(
                        LifecycleOperation::Stop,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        Timestamp::now(),
                    )?;
                    Ok(())
                })?;
            }
            storage.release_lifecycle_reservation(
                &row.id,
                crate::session::LifecycleRelease::RefusedLaunch(debt.status),
                debt.generation,
                None,
            )?;
            let current = &storage.load()?[0];
            if superseded {
                assert!(current
                    .lifecycle_reservation_is_owned(LifecycleOperation::Stop, generation + 1));
            } else {
                assert!(current.lifecycle_reservation.is_none());
                assert_eq!(current.status, Status::Stopped);
            }
        }
        Ok(())
    }

    #[test]
    fn sandbox_preparation_reservation_outlives_ordinary_recovery_without_blocking_it() {
        let now = Timestamp::now();
        let acquired = now - crate::time::Duration::minutes(11);
        for (sandboxed, operation) in [
            (true, LifecycleOperation::Launch),
            (false, LifecycleOperation::Launch),
            (true, LifecycleOperation::Stop),
            (true, LifecycleOperation::Purge),
        ] {
            let mut owner = Instance::new("preparing", "/tmp/preparing");
            owner.sandbox_info = sandboxed.then(|| {
                serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "test-image", "container_name": "preparing"
                }))
                .unwrap()
            });
            let generation = owner
                .try_acquire_lifecycle_reservation(
                    operation,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    acquired,
                )
                .unwrap();
            let protected = sandboxed && operation == LifecycleOperation::Launch;
            assert_eq!(owner.has_fresh_lifecycle_reservation(now), protected);
            let mut cleanup = owner.clone();
            assert_eq!(
                cleanup
                    .clear_expired_lifecycle_reservation(Instance::LIFECYCLE_RESERVATION_TTL, now),
                !protected
            );
            for contender in [
                LifecycleOperation::Launch,
                LifecycleOperation::Capture,
                LifecycleOperation::Stop,
                LifecycleOperation::Purge,
                LifecycleOperation::Restore,
                LifecycleOperation::Trash,
            ] {
                let mut next = owner.clone();
                let outcome = next.try_acquire_lifecycle_reservation(
                    contender,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    now,
                );
                if protected && contender != LifecycleOperation::Stop {
                    assert_eq!(
                        outcome,
                        Err(LifecycleReservationError::Busy(LifecycleOperation::Launch))
                    );
                    assert_eq!(next.lifecycle_reservation, owner.lifecycle_reservation);
                    assert_eq!(next.lifecycle_generation, generation);
                } else {
                    assert_eq!(outcome.unwrap(), generation + 1);
                    assert!(!next.release_lifecycle_reservation_if_owned(operation, generation));
                }
            }
            if protected {
                owner.sandbox_store_generation = 2;
                assert!(owner.has_fresh_lifecycle_reservation(now));
                let expired = acquired + crate::time::Duration::minutes(30);
                assert!(!owner.has_fresh_lifecycle_reservation(expired));
                let longer = crate::time::Duration::minutes(31);
                assert!(!owner.clear_expired_lifecycle_reservation(longer, expired));
                assert_eq!(
                    owner.try_acquire_lifecycle_reservation(
                        LifecycleOperation::Capture,
                        longer,
                        expired,
                    ),
                    Err(LifecycleReservationError::Busy(LifecycleOperation::Launch))
                );
                assert!(owner.clear_expired_lifecycle_reservation(
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    expired
                ));
                let next = owner
                    .try_acquire_lifecycle_reservation(
                        LifecycleOperation::Stop,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        expired,
                    )
                    .unwrap();
                assert_eq!(next, generation + 1);
                assert!(!owner.finish_lifecycle_status(
                    LifecycleOperation::Launch,
                    generation,
                    Status::Idle
                ));
                assert!(owner.lifecycle_reservation_is_owned(LifecycleOperation::Stop, next));
            }
        }
    }

    fn failed_launch_birth(
        row: &Instance,
    ) -> (
        crate::tmux::test_helpers::TmuxTestSession,
        super::super::resume::LaunchProbe,
    ) {
        let session = row.tmux_session().unwrap();
        let cleanup = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
        session
            .create_with_size(
                &row.project_path,
                Some("sleep 60"),
                None,
                &row.source_profile,
            )
            .expect("managed rollback fixture must really create its pane");
        let observed = row
            .capture_revival_target()
            .unwrap()
            .expect("managed rollback fixture must have physical birth evidence");
        assert_eq!(observed.state, crate::tmux::utils::PaneProbe::Alive);
        let probe = super::super::resume::LaunchProbe {
            tmux_session: session.name().to_owned(),
            pane: Some(observed.pane),
            expected: row.conversation_state(),
        };
        (cleanup, probe)
    }

    #[test]
    fn observed_native_resume_is_generation_owned_and_preserves_failed_reservations() {
        for case in ["resume", "superseded", "overflow", "busy"] {
            let mut row = Instance::new(case, "/tmp/native-resume");
            row.runtime = crate::session::View::Structured;
            row.status = Status::Stopped;
            row.mark_idle_dormant();
            row.lifecycle_generation = if case == "overflow" { u64::MAX } else { 7 };
            row.lifecycle_reservation = Some(LifecycleReservation {
                op: if case == "busy" {
                    LifecycleOperation::Capture
                } else {
                    LifecycleOperation::Stop
                },
                generation: row.lifecycle_generation,
                at: Timestamp::now(),
                owner: None,
            });
            let before = serde_json::to_value(&row).unwrap();
            let observed = if case == "superseded" {
                6
            } else {
                row.lifecycle_generation
            };
            let result = row.resume_structured_after_retirement(observed);
            if case == "resume" {
                assert_eq!(result.unwrap(), 8);
                assert_eq!(row.status, Status::Idle);
                assert!(!row.is_idle_dormant());
                assert!(row.lifecycle_reservation.is_none());
            } else {
                assert!(result.is_err(), "{case}");
                assert_eq!(serde_json::to_value(&row).unwrap(), before, "{case}");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn auxiliary_generation_preserves_state_and_rejects_stale_identity() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("auxiliary-generation").unwrap();
        for marker in [None, Some(false), Some(true)] {
            let mut row = Instance::new("auxiliary", "/tmp/test");
            row.source_profile = storage.profile().into();
            row.lifecycle_generation = 7;
            row.status = Status::Idle;
            row.idle_entered_at = Some(Timestamp::now() - crate::time::Duration::minutes(5));
            row.lifecycle_reservation = marker.map(|inert| LifecycleReservation {
                op: LifecycleOperation::Stop,
                generation: if inert { 6 } else { 7 },
                at: if inert {
                    Timestamp::now()
                } else {
                    Timestamp::now()
                        - Instance::LIFECYCLE_RESERVATION_TTL
                        - crate::time::Duration::seconds(1)
                },
                owner: None,
            });
            storage
                .update(|rows, _| {
                    *rows = vec![row.clone()];
                    Ok(())
                })
                .unwrap();
            let mut expected = serde_json::to_value(&row).unwrap();
            expected["lifecycle_generation"] = 8.into();
            expected
                .as_object_mut()
                .unwrap()
                .remove("lifecycle_reservation");
            let mut stale = row.clone();
            assert_eq!(row.advance_auxiliary_generation_in(&storage).unwrap(), 8);
            assert!(row.lifecycle_reservation.is_none());
            assert_eq!(serde_json::to_value(&row).unwrap(), expected);
            let committed = storage.load().unwrap().remove(0);
            assert_eq!(serde_json::to_value(&committed).unwrap(), expected);
            let bytes = std::fs::read(storage.sessions_path()).unwrap();
            assert_eq!(
                stale
                    .advance_auxiliary_generation_in(&storage)
                    .unwrap_err()
                    .downcast_ref::<LifecycleReservationError>(),
                Some(&LifecycleReservationError::Superseded)
            );
            for mismatch in ["title", "profile", "missing"] {
                stale = committed.clone();
                match mismatch {
                    "title" => stale.title.push_str("-peer"),
                    "profile" => stale.source_profile = "other".into(),
                    _ => stale.id.push_str("-missing"),
                }
                assert_eq!(
                    stale
                        .advance_auxiliary_generation_in(&storage)
                        .unwrap_err()
                        .downcast_ref::<LifecycleReservationError>(),
                    Some(&LifecycleReservationError::Superseded)
                );
                assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), bytes);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn auxiliary_generation_failed_write_leaves_local_and_durable_generation_unchanged() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("auxiliary-write-failure").unwrap();
        let mut row = Instance::new("write failure", "/tmp/test");
        row.source_profile = storage.profile().into();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let before = serde_json::to_value(&row).unwrap();
        let bytes = std::fs::read(storage.sessions_path()).unwrap();
        let _failure = storage.fail_writes_for_test();
        assert!(row
            .advance_auxiliary_generation_in(&storage)
            .unwrap_err()
            .to_string()
            .contains("injected sessions write failure"));
        assert_eq!(serde_json::to_value(&row).unwrap(), before);
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), bytes);
    }

    #[test]
    #[serial_test::serial]
    fn launch_revalidation_does_not_adopt_a_peer_generation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("hook-ownership").unwrap();
        for hook_failed in [false, true] {
            let mut instance = Instance::new("hook-owner", "/tmp/test");
            instance.source_profile = storage.profile().into();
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
            storage
                .update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == instance.id).unwrap();
                    row.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation,
                    );
                    row.try_acquire_lifecycle_reservation(
                        LifecycleOperation::Launch,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        Timestamp::now(),
                    )?;
                    row.title = "peer-owned".into();
                    Ok(())
                })
                .unwrap();
            let peer = std::fs::read(storage.sessions_path()).unwrap();
            let hook_result = if hook_failed {
                Err(anyhow::anyhow!("hook failed"))
            } else {
                Ok(())
            };
            assert!(instance
                .reacquire_launch_locks_after_hooks(&storage, generation, hook_result)
                .is_err());
            assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), peer);
        }
    }

    #[test]
    #[serial_test::serial]
    fn indeterminate_release_retries_probe_errors_but_not_missing_receipts() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        for with_receipt in [false, true] {
            let profile = if with_receipt {
                "transient-probe-error"
            } else {
                "missing-receipt"
            };
            let mut instance = Instance::new(profile, root.path().to_str().unwrap());
            instance.source_profile = profile.into();
            let storage = crate::session::Storage::new_unwatched(profile).unwrap();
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
            instance.unproven_native_birth_generation = Some(generation);
            storage
                .update(|rows, _| {
                    rows[0].unproven_native_birth_generation = Some(generation);
                    Ok(())
                })
                .unwrap();
            let session = instance.tmux_session().unwrap();
            let guard = with_receipt
                .then(|| crate::tmux::test_helpers::TmuxTestSession::from_name(session.name()));
            let receipt = guard.as_ref().map(|_| {
                session
                    .create_with_size_env_and_container_env(
                        root.path().to_str().unwrap(),
                        Some("exec sleep 60"),
                        None,
                        profile,
                        &[],
                        &[],
                        None,
                    )
                    .unwrap()
                    .expect("real pane receipt")
            });
            let pane_id = receipt
                .as_ref()
                .map(|receipt| receipt.identity.pane_id.clone());
            let probe = resume::LaunchProbe {
                tmux_session: session.name().to_owned(),
                pane: receipt.map(std::sync::Arc::new),
                expected: instance.conversation_state(),
            };
            if with_receipt {
                let observer =
                    crate::tmux::utils::owned_probe_test_support::Observer::install(|output| {
                        output.stdout.clear();
                    });
                assert!(instance
                    .release_indeterminate_launch(&storage, generation, &probe, None)
                    .is_err());
                let row = storage.load().unwrap().remove(0);
                assert!(row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation));
                assert_eq!(row.unproven_native_birth_generation, Some(generation));
                drop(observer);
            }

            instance
                .release_indeterminate_launch(&storage, generation, &probe, None)
                .unwrap();

            let expected = (!with_receipt).then_some(generation);
            assert_eq!(instance.unproven_native_birth_generation, expected);
            let row = storage.load().unwrap().remove(0);
            assert_eq!(row.unproven_native_birth_generation, expected);
            assert!(row.lifecycle_reservation.is_none());
            if let Some(pane_id) = pane_id {
                assert_eq!(crate::tmux::first_pane_id(session.name()), Some(pane_id));
                assert!(session.exists_live() && !session.is_pane_dead());
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn indeterminate_creation_release_preserves_concurrent_status_and_generation() {
        for status in [
            Status::Creating,
            Status::Starting,
            Status::Idle,
            Status::Running,
            Status::Waiting,
            Status::Error,
            Status::Stopped,
        ] {
            for superseded in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let _app = crate::session::test_support::isolate_app_dir_at(root.path());
                let mut instance = Instance::new(
                    "indeterminate-create-release",
                    root.path().to_str().unwrap(),
                );
                instance.source_profile = "indeterminate-create-release".into();
                let executable = root.path().join("current-agent");
                instance.launch_executable = Some(root.path().join("prior-agent"));
                let storage =
                    crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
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
                        Some(Status::Creating),
                    )
                    .unwrap();
                let probe = resume::LaunchProbe {
                    tmux_session: String::new(),
                    pane: None,
                    expected: instance.conversation_state(),
                };
                instance.launch_executable = Some(executable.clone());
                let sandbox_launch =
                    crate::session::test_support::sandbox_launch_record(root.path(), "launch-1");
                instance.sandbox_launch = Some(sandbox_launch.clone());
                storage
                    .update(|rows, _| {
                        rows[0].status = status;
                        if superseded {
                            rows[0].lifecycle_generation += 1;
                        }
                        Ok(())
                    })
                    .unwrap();
                let result =
                    instance.release_indeterminate_launch(&storage, generation, &probe, None);
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(
                    stored.launch_executable,
                    Some(if superseded {
                        root.path().join("prior-agent")
                    } else {
                        executable
                    }),
                    "only the owned generation may publish its launch executable"
                );
                assert_eq!(
                    stored.sandbox_launch,
                    (!superseded).then_some(sandbox_launch)
                );
                if superseded {
                    assert!(result.unwrap_err().is::<LifecycleReservationError>());
                    assert_eq!(stored.status, status);
                    assert_eq!(stored.lifecycle_generation, generation + 1);
                    assert!(stored.lifecycle_reservation.is_some());
                } else {
                    result.unwrap();
                    assert_eq!(
                        stored.status,
                        if status == Status::Creating {
                            Status::Starting
                        } else {
                            status
                        }
                    );
                    assert_eq!(instance.status, stored.status);
                    assert_eq!(stored.lifecycle_generation, generation);
                    assert!(stored.lifecycle_reservation.is_none());
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn failed_launch_releases_reservation_after_status_drift() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "lifecycle-fail-drift";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let mut inst = Instance::new("drift", "/tmp/test");
        inst.source_profile = profile.to_string();
        inst.status = Status::Idle;
        storage
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();

        inst.acquire_lifecycle_reservation(
            &storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )
        .unwrap();
        let reserved_gen = inst.lifecycle_generation;

        // A same-generation passive status patch changes presentation state
        // without changing ownership while prepare_launch runs unlocked.
        storage
            .update(|instances, _groups| {
                let stored = instances.iter_mut().find(|i| i.id == inst.id).unwrap();
                assert_eq!(stored.lifecycle_generation, reserved_gen);
                assert!(stored.lifecycle_reservation.is_some());
                stored.status = Status::Stopped;
                Ok(())
            })
            .unwrap();

        inst.ensure_reservation_current_or_fail(&storage, reserved_gen)
            .unwrap();
        let error = anyhow::anyhow!("launch failed after status drift");
        inst.fail_reserved_launch(&storage, reserved_gen, &error, None, None);

        let leftover = storage
            .update(|instances, _groups| {
                Ok(instances
                    .iter()
                    .find(|instance| instance.id == inst.id)
                    .and_then(|instance| instance.lifecycle_reservation.clone()))
            })
            .unwrap();
        assert!(
            leftover.is_none(),
            "a failed launch must clear its reservation even after a same-generation status drift"
        );
    }

    /// A rolled-back launch sweeps the session's scope while its reservation
    /// still excludes a replacement. A rollback that keeps the pane, one whose
    /// reservation a peer took over, and a restart's pane teardown do not.
    #[test]
    #[serial_test::serial]
    fn a_rolled_back_launch_releases_its_scope_under_the_reservation() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "lifecycle-rollback-scope";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        crate::tmux::test_helpers::require_tmux!();
        let _socket = crate::session::test_support::EnvGuard::unset(&["TMUX", "TMUX_PANE"])
            .and_set("AOE_TMUX_SOCKET", temp.path().join("tmux.sock"));
        let held_at_release = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&held_at_release);
        let _probe = crate::process::systemd::release_probe::install(move |id| {
            let held = crate::session::storage::Storage::new_unwatched(profile)
                .unwrap()
                .load()
                .unwrap()
                .into_iter()
                .find(|instance| instance.id == id)
                .and_then(|instance| instance.lifecycle_reservation)
                .map(|reservation| reservation.op);
            seen.borrow_mut().push((id.to_string(), held));
        });
        let reserved = |id: &str| {
            let mut inst = Instance::new(id, temp.path().to_str().unwrap());
            inst.source_profile = profile.to_string();
            storage
                .update(|instances, _groups| {
                    instances.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            inst.acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
            inst
        };
        let error = anyhow::anyhow!("pinned launch exited");

        let mut rolled_back = reserved("rolled-back");
        let (_rollback_cleanup, rollback_birth) = failed_launch_birth(&rolled_back);
        rolled_back.fail_reserved_launch(
            &storage,
            rolled_back.lifecycle_generation,
            &error,
            Some(&rollback_birth),
            None,
        );
        assert_eq!(
            *held_at_release.borrow(),
            [(rolled_back.id.clone(), Some(LifecycleOperation::Launch))]
        );
        let disk = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|instance| instance.id == rolled_back.id)
            .unwrap();
        assert_eq!(disk.status, Status::Error);
        assert!(disk.lifecycle_reservation.is_none());
        held_at_release.borrow_mut().clear();

        let mut kept_pane = reserved("kept-pane");
        kept_pane.fail_reserved_launch(
            &storage,
            kept_pane.lifecycle_generation,
            &error,
            None,
            None,
        );
        let restarted = reserved("restarted");
        restarted.kill_clean_locked().unwrap();
        let mut superseded = reserved("superseded");
        let (_superseded_cleanup, superseded_birth) = failed_launch_birth(&superseded);
        storage
            .update(|instances, _groups| {
                let stored = instances
                    .iter_mut()
                    .find(|instance| instance.id == superseded.id)
                    .unwrap();
                stored.lifecycle_generation += 1;
                Ok(())
            })
            .unwrap();
        superseded.fail_reserved_launch(
            &storage,
            superseded.lifecycle_generation,
            &error,
            Some(&superseded_birth),
            None,
        );
        assert_eq!(
            &superseded.capture_revival_target().unwrap().unwrap().pane,
            superseded_birth.pane.as_ref().unwrap(),
            "a superseding durable generation must preserve the captured physical producer"
        );
        assert!(held_at_release.borrow().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn lifecycle_launch_commit_keeps_reserved_generation_and_rejects_stale_or_overflowed_tokens() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let storage =
            crate::session::storage::Storage::new_unwatched("lifecycle-launch-commit").unwrap();
        let mut committed = Instance::new("committed", "/tmp/test");
        committed.tool = "prime-agent".into();
        let mut stale = Instance::new("stale", "/tmp/test");
        let mut overflow = Instance::new("overflow", "/tmp/test");
        overflow.lifecycle_generation = u64::MAX;
        storage
            .update(|instances, _groups| {
                instances.extend([committed.clone(), stale.clone(), overflow.clone()]);
                Ok(())
            })
            .unwrap();

        committed
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
        let reserved_generation = committed.lifecycle_generation;
        let capture_floor = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_234_567);
        committed.status = Status::Running;
        committed.capture_started_at = Some(capture_floor);
        committed.record_launch_declaration(Some(LaunchDeclaration {
            plugin: "agent-of-empires.prime-agent".into(),
            command: "prime-fixture".into(),
        }));
        committed.record_launch_declaration(None);
        committed.launch_executable = Some("/opt/agent/bin/prime-agent".into());
        committed.launched_startup_turns = Some(crate::session::capture::LaunchedTurns {
            command: Vec::new(),
            extra_args: vec!["review this patch".into()],
        });
        let sandbox_launch =
            crate::session::test_support::sandbox_launch_record(temp.path(), "launch-1");
        committed.sandbox_launch = Some(sandbox_launch.clone());
        committed
            .commit_lifecycle_launch(&storage, reserved_generation, false, None)
            .unwrap();
        let disk = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == committed.id)
            .unwrap();
        assert_eq!(committed.lifecycle_generation, reserved_generation);
        assert_eq!(disk.lifecycle_generation, committed.lifecycle_generation);
        assert_eq!(disk.status, Status::Running);
        assert_eq!(disk.capture_started_at, Some(capture_floor));
        assert!(disk.launch_declaration.is_none());
        assert_eq!(disk.sandbox_launch, Some(sandbox_launch));
        assert_eq!(
            disk.host_terminal_takeover_owner.as_deref(),
            Some("agent-of-empires.prime-agent")
        );
        assert_eq!(
            disk.launch_executable.as_deref(),
            Some(std::path::Path::new("/opt/agent/bin/prime-agent"))
        );
        assert_eq!(
            disk.launched_startup_turns,
            committed.launched_startup_turns
        );

        stale
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
        let stale_token = stale.lifecycle_generation;
        stale.status = Status::Running;
        stale.capture_started_at =
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(9_999_999));
        storage
            .update(|instances, _groups| {
                let peer = instances
                    .iter_mut()
                    .find(|candidate| candidate.id == stale.id)
                    .unwrap();
                peer.lifecycle_generation = stale_token + 1;
                peer.status = Status::Stopped;
                peer.capture_started_at = Some(capture_floor);
                Ok(())
            })
            .unwrap();
        let error = stale
            .commit_lifecycle_launch(&storage, stale_token, false, None)
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LifecycleReservationError>(),
            Some(LifecycleReservationError::Superseded)
        ));
        let disk = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == stale.id)
            .unwrap();
        assert_eq!(stale.lifecycle_generation, stale_token);
        assert_eq!(disk.lifecycle_generation, stale_token + 1);
        assert_eq!(disk.status, Status::Stopped);
        assert_eq!(
            disk.capture_started_at,
            Some(capture_floor),
            "a stale launch token must not overwrite the winning floor"
        );

        assert!(matches!(
            overflow
                .acquire_lifecycle_reservation(
                    &storage,
                    LifecycleOperation::Launch,
                    Some(Status::Starting)
                )
                .unwrap_err()
                .downcast_ref::<LifecycleReservationError>(),
            Some(LifecycleReservationError::GenerationOverflow)
        ));
        let disk = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == overflow.id)
            .unwrap();
        assert_eq!(overflow.lifecycle_generation, u64::MAX);
        assert_eq!(overflow.status, Status::Idle);
        assert_eq!(disk.lifecycle_generation, u64::MAX);
        assert_eq!(disk.status, Status::Idle);
    }

    #[test]
    fn lifecycle_reservation_roundtrips_and_legacy_rows_default_to_none() {
        let fresh = Instance::new("s", "/tmp/x");
        let fresh_json = serde_json::to_string(&fresh).expect("serialize fresh");
        assert!(!fresh_json.contains("lifecycle_reservation"));
        let parsed: Instance = serde_json::from_str(&fresh_json).expect("parse fresh");
        assert_eq!(parsed.lifecycle_reservation, None);

        let mut instance = Instance::new("s", "/tmp/x");
        let now = Timestamp::now();
        let generation = instance
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Purge,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            )
            .expect("free row grants the lease");
        let json = serde_json::to_string(&instance).expect("serialize");
        let back: Instance = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(
            back.lifecycle_reservation,
            Some(LifecycleReservation {
                op: LifecycleOperation::Purge,
                generation,
                at: now,
                owner: None,
            })
        );
    }

    /// #4275: only a Launch owner proven dead frees its session before the TTL.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn only_a_provably_dead_launch_owner_frees_its_reservation_early() {
        use crate::process::{reservation_owner, ReservationOwner};
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let dead = reservation_owner(child.id()).unwrap();
        let held = |op, owner: Option<ReservationOwner>| {
            let now = Timestamp::now();
            let ttl = Instance::LIFECYCLE_RESERVATION_TTL;
            let mut row = Instance::new("owned", "/tmp/owned");
            row.try_acquire_lifecycle_reservation(op, ttl, now).unwrap();
            row.lifecycle_reservation.as_mut().unwrap().owner = owner;
            let fresh = row.has_fresh_lifecycle_reservation(now);
            assert_eq!(
                row.clone().clear_expired_lifecycle_reservation(ttl, now),
                !fresh
            );
            let next = row.try_acquire_lifecycle_reservation(LifecycleOperation::Launch, ttl, now);
            assert_eq!(next.is_err(), fresh);
            fresh
        };
        let launch = LifecycleOperation::Launch;
        assert!(held(launch, Some(dead.clone())), "running");
        child.kill().unwrap();
        child.wait().unwrap();

        let with = |edit: fn(&mut ReservationOwner)| {
            let mut owner = dead.clone();
            edit(&mut owner);
            Some(owner)
        };
        assert!(!held(launch, Some(dead.clone())), "dead");
        // Both processes can start in the same clock tick, so the birth is set too.
        assert!(
            !held(
                launch,
                with(|owner| {
                    owner.pid = std::process::id();
                    owner.birth.start_id = "other".into();
                })
            ),
            "reused PID"
        );
        assert!(held(launch, None), "no owner");
        assert!(
            held(launch, with(|owner| owner.birth.boot_id = "other".into())),
            "other boot or machine"
        );
        assert!(
            held(
                launch,
                with(|owner| owner.pid_namespace = Some("pid:[1]".into()))
            ),
            "other PID namespace"
        );
        assert!(held(LifecycleOperation::Stop, Some(dead.clone())), "Stop");
    }

    #[test]
    #[serial_test::serial]
    fn launch_names_its_owner_only_while_no_user_hook_runs() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("launch-owner").unwrap();
        let mut instance = Instance::new("launch-owner", "/tmp/test");
        instance.tool = "bash".into();
        instance.source_profile = storage.profile().into();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let owner_pid = || {
            let reservation = storage.load().unwrap().remove(0).lifecycle_reservation;
            reservation.unwrap().owner.map(|owner| owner.pid)
        };
        let generation = instance
            .acquire_lifecycle_reservation(&storage, LifecycleOperation::Launch, None)
            .unwrap();
        assert_eq!(owner_pid(), None);
        drop(
            instance
                .reacquire_launch_locks_after_hooks(&storage, generation, Ok(()))
                .unwrap(),
        );
        assert_eq!(owner_pid(), Some(std::process::id()));
        instance
            .run_agent_launch_hooks(true, &storage, None, generation)
            .unwrap();
        assert_eq!(owner_pid(), None);
    }

    #[test]
    fn lifecycle_reservation_excludes_peers_and_uses_generation_as_identity() {
        let now = Timestamp::now();
        let mut instance = Instance::new("s", "/tmp/x");
        let generation = instance
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Purge,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            )
            .expect("first operation acquires");

        for contender in [
            LifecycleOperation::Launch,
            LifecycleOperation::Stop,
            LifecycleOperation::Purge,
            LifecycleOperation::Restore,
            LifecycleOperation::Trash,
        ] {
            assert_eq!(
                instance.try_acquire_lifecycle_reservation(
                    contender,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    now + crate::time::Duration::seconds(1),
                ),
                Err(LifecycleReservationError::Busy(LifecycleOperation::Purge)),
                "{contender:?} must not replace a live peer reservation",
            );
        }
        assert!(!instance
            .release_lifecycle_reservation_if_owned(LifecycleOperation::Purge, generation + 1,));
        assert!(instance.lifecycle_reservation_is_owned(LifecycleOperation::Purge, generation));
        assert!(
            instance.release_lifecycle_reservation_if_owned(LifecycleOperation::Purge, generation)
        );
    }

    #[test]
    fn unfinished_trash_survives_expiry_and_blocks_other_lifecycles() {
        let now = Timestamp::now();
        let ttl = Instance::LIFECYCLE_RESERVATION_TTL;
        for (trashed, current) in [(true, true), (true, false), (false, true)] {
            let mut row = Instance::new("unfinished trash", "/tmp/unfinished-trash");
            row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Trash,
                ttl,
                now - ttl - crate::time::Duration::seconds(1),
            )
            .unwrap();
            if trashed {
                row.trash();
            }
            if !current {
                row.lifecycle_generation += 1;
            }
            let pending = trashed && current;
            for operation in [
                LifecycleOperation::Launch,
                LifecycleOperation::Capture,
                LifecycleOperation::Stop,
                LifecycleOperation::Restore,
                LifecycleOperation::Purge,
            ] {
                let mut contender = row.clone();
                let before = serde_json::to_value(&contender).unwrap();
                let result = contender.try_acquire_lifecycle_reservation(operation, ttl, now);
                if pending {
                    assert_eq!(
                        result,
                        Err(LifecycleReservationError::Busy(LifecycleOperation::Trash))
                    );
                    assert_eq!(serde_json::to_value(&contender).unwrap(), before);
                } else {
                    assert_eq!(result, Ok(row.lifecycle_generation + 1));
                }
            }
            let mut cleared = row.clone();
            assert_eq!(
                cleared.clear_expired_lifecycle_reservation(ttl, now),
                current && !trashed
            );
            if pending {
                assert_eq!(
                    serde_json::to_value(&cleared).unwrap(),
                    serde_json::to_value(&row).unwrap()
                );
            }
            let generation = row.lifecycle_generation;
            assert_eq!(
                row.try_acquire_lifecycle_reservation(LifecycleOperation::Trash, ttl, now),
                Ok(generation + 1)
            );
        }
    }

    #[test]
    fn expired_lifecycle_reservation_is_recoverable_without_reusing_generation() {
        let ttl = Instance::LIFECYCLE_RESERVATION_TTL;
        let now = Timestamp::now();
        let mut instance = Instance::new("s", "/tmp/x");
        let old_generation = instance
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Purge,
                ttl,
                now - ttl - crate::time::Duration::seconds(1),
            )
            .expect("first operation acquires");
        let new_generation = instance
            .try_acquire_lifecycle_reservation(LifecycleOperation::Restore, ttl, now)
            .expect("expired lease can be replaced");

        assert!(new_generation > old_generation);
        assert!(!instance
            .release_lifecycle_reservation_if_owned(LifecycleOperation::Purge, old_generation,));
        assert!(
            instance.lifecycle_reservation_is_owned(LifecycleOperation::Restore, new_generation,)
        );
    }
}
