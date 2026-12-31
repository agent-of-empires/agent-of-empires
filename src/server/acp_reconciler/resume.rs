//! Resuming a single session's worker: attach to a live runner or fresh-spawn one.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{is_resumable, query_flushed, AppState, ResumeOutcome};
use crate::acp::supervisor::{
    command_override_for_spawn, BroadcastSink, ResumeKind, ResumeReservation,
    ResumeReservationOutcome, SpawnRequest, Supervisor, SupervisorError,
};
use crate::process::worker_registry;
use crate::server::acp_sandbox::LaunchExclusion;
use crate::server::sandbox_login::LaunchOrigin;
use crate::server::session_service::SessionService;
use crate::session::Instance;

/// A structured view session that needs a worker, snapshotted at the tick so
/// resume tasks need not re-scan the instance list. Anything that a later pick
/// can change is re-read in `build_spawn_request`, not carried here.
#[derive(Clone)]
pub(super) struct ResumeTarget {
    pub(super) id: String,
    pub(super) lifecycle_generation: u64,
    pub(super) project_path: String,
    stored_acp_session_id: Option<String>,
    pub(super) source_profile: String,
    pub(super) in_flight_turn: bool,
    /// A turn the agent started itself, which attach must not treat as a prompt in flight.
    pub(super) agent_turn_open: bool,
    /// In-flight work, or a background finish the agent has not yet answered.
    pub(super) holds_live_work: bool,
    pub(super) scheduled_wake: bool,
}

impl ResumeTarget {
    pub(super) fn from_instance(inst: &Instance) -> Self {
        Self {
            id: inst.id.clone(),
            lifecycle_generation: inst.lifecycle_generation,
            project_path: inst.project_path.clone(),
            stored_acp_session_id: inst.acp_session_id.clone(),
            source_profile: inst.source_profile.clone(),
            in_flight_turn: false,
            agent_turn_open: false,
            holds_live_work: false,
            scheduled_wake: false,
        }
    }

    fn spawn_kind(&self) -> ResumeKind {
        ResumeKind::spawn(self.stored_acp_session_id.is_some())
    }
}

/// What to do with the registry record of a session with no in-memory worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdoptDecision {
    /// No usable record: sweep and fresh-spawn.
    FreshSpawn,
    Attach,
    RespawnStaleIdle,
    /// Build-stale worker mid-turn: adopt until the turn drains (#1754).
    AdoptStaleForDrain,
    ReplaceIncompatibleRunner,
    /// The Daemon ended before it saved the switch that started this runner: the session goes
    /// back to what its row names.
    EndUnsavedSwitch,
}

/// A build-stale runner still speaks the protocol, so its turn may drain; a
/// runner-generation mismatch cannot attach at all and is replaced at once.
fn adopt_decision(
    live: bool,
    build_current: bool,
    runner_current: bool,
    holds_live_work: bool,
    unsaved_switch: bool,
) -> AdoptDecision {
    if live && unsaved_switch {
        return AdoptDecision::EndUnsavedSwitch;
    }
    match (live, runner_current, build_current, holds_live_work) {
        (false, ..) => AdoptDecision::FreshSpawn,
        (true, false, ..) => AdoptDecision::ReplaceIncompatibleRunner,
        (true, true, true, _) => AdoptDecision::Attach,
        (true, true, false, true) => AdoptDecision::AdoptStaleForDrain,
        (true, true, false, false) => AdoptDecision::RespawnStaleIdle,
    }
}

/// Publishes the terminal of a turn orphaned by a replaced runner.
fn publish_orphaned_turn_stop<S: BroadcastSink>(
    supervisor: &Supervisor<S>,
    session_id: &str,
    decision: AdoptDecision,
    in_flight_turn: bool,
) {
    if !in_flight_turn {
        return;
    }
    let reason = if decision == AdoptDecision::ReplaceIncompatibleRunner {
        "runner_protocol_upgraded"
    } else {
        "orphaned_at_restart"
    };
    supervisor.synthesize_stopped_for_orphan(session_id, reason);
}

/// A `Monitor` watch or background command lives inside the agent process, so
/// a replacement process has lost it; the reminder gives the agent a turn to
/// re-arm it.
const MONITOR_RESTART_REMINDER: &str = "Note: this session's agent process restarted, so any background Monitor watch or background command that was running is no longer running. Re-arm or re-run it if it's still needed.";

/// Queues the re-arm reminder once a fresh process replaces the session's worker.
pub(super) async fn requeue_interrupted_monitor(state: &AppState, session_id: &str) {
    if state
        .acp_event_store
        .latest_active_monitor(session_id)
        .is_none()
    {
        return;
    }
    state
        .session_service
        .set_pending_initial_turn(
            session_id,
            MONITOR_RESTART_REMINDER.to_string(),
            vec![],
            crate::daemon::PromptOrigin::Aoe,
        )
        .await;
    tracing::debug!(target: "acp.supervisor", session = %session_id, "queued monitor re-arm reminder");
}

/// A container terminal holds `session` while it advances the launch generation, which
/// would abandon a launch admitted on the old one.
async fn admit(
    state: &AppState,
    id: &str,
    kind: ResumeKind,
    session: tokio::sync::OwnedMutexGuard<()>,
) -> Result<Option<crate::acp::supervisor::ResumeReservation>, SupervisorError> {
    let _session = session;
    match state
        .acp_supervisor
        .begin_resume(
            id,
            kind,
            crate::process::worker_registry::ResumeAuthority::Automatic,
        )
        .await?
    {
        ResumeReservationOutcome::Reserved(reservation) => Ok(Some(reservation)),
        ResumeReservationOutcome::AlreadyPresent => Ok(None),
    }
}

/// Record why admission did not produce a spawn, and whether reconciliation
/// should re-arm the session and keep or refund the attempt's budget charge.
fn refused_admission(id: &str, what: &str, error: SupervisorError) -> ResumeOutcome {
    match &error {
        SupervisorError::SpawnCancelled(_)
        | SupervisorError::PurgeInProgress(_)
        | SupervisorError::TeardownPending(_) => {
            tracing::debug!(target: "acp.supervisor", session = %id, "{what} not admitted: {error}");
        }
        _ => {
            tracing::warn!(target: "acp.supervisor", session = %id, "{what} not admitted: {error}");
        }
    }
    match error {
        SupervisorError::PurgeInProgress(_) => ResumeOutcome::AdmissionDeferred,
        SupervisorError::TeardownPending(_) => ResumeOutcome::Retry,
        _ => ResumeOutcome::SpawnFinished,
    }
}

pub(super) async fn resume_one(state: Arc<AppState>, target: ResumeTarget) -> ResumeOutcome {
    let id = target.id.clone();
    let in_flight_turn = target.in_flight_turn;

    // Taken before the record is read, which its holder may change.
    let session = state.instance_lock(&id).await.lock_owned().await;
    // Take the lease before any preparation so a stop landing from here on is honored.
    let record = worker_registry::load(&id).unwrap_or_else(|error| {
        tracing::warn!(target: "acp.supervisor", session = %id, %error, "resume: worker record unreadable, treating as absent");
        None
    });
    let (sandboxed, names) = {
        let instances = state.instances.read().await;
        let row = instances.iter().find(|i| i.id == id);
        (
            row.is_some_and(Instance::is_sandboxed),
            row.map(worker_registry::SwitchedFrom::of),
        )
    };
    let decision = record.as_ref().map_or(AdoptDecision::FreshSpawn, |r| {
        adopt_decision(
            worker_registry::is_record_live(r),
            // A worker whose replacement `sandbox.required` would refuse stays on its old build.
            worker_registry::is_build_current(r)
                || crate::session::config::enforce_sandbox(sandboxed).is_err(),
            worker_registry::is_runner_current(r),
            target.holds_live_work,
            r.switched_from.is_some() && r.switched_from == names,
        )
    });
    let kind = match decision {
        AdoptDecision::Attach | AdoptDecision::AdoptStaleForDrain => ResumeKind::Attach,
        _ => target.spawn_kind(),
    };
    let mut reservation = match admit(&state, &id, kind, session).await {
        Ok(Some(reservation)) => reservation,
        Ok(None) => return ResumeOutcome::SpawnFinished,
        Err(error @ SupervisorError::CapacityFull { .. }) => {
            return ResumeOutcome::CapacityDeferred {
                message: error.to_string(),
                source_profile: target.source_profile,
                lifecycle_generation: target.lifecycle_generation,
            }
        }
        Err(error) => return refused_admission(&id, "resume", error),
    };
    reservation.expected_lifecycle_generation = Some(target.lifecycle_generation);
    // The snapshot may predate an archive, snooze, trash or stop.
    if resume_target_for_session(&state.session_service, &id)
        .await
        .filter(|fresh| {
            fresh.lifecycle_generation == target.lifecycle_generation
                && fresh.source_profile == target.source_profile
        })
        .is_none()
    {
        tracing::debug!(target: "acp.supervisor", session = %id, "session left the resume set after the snapshot; not resuming");
        return ResumeOutcome::Retry;
    }

    if let Some(record) = record {
        match decision {
            AdoptDecision::Attach | AdoptDecision::AdoptStaleForDrain => {
                if decision == AdoptDecision::AdoptStaleForDrain {
                    tracing::info!(
                        target: "acp.supervisor",
                        session = %id,
                        old_build = %record.build_version,
                        new_build = crate::build_info::build_version(),
                        "adopting build-stale structured view worker to drain in-flight turn before respawn"
                    );
                }
                let sandbox = {
                    let instances = state.instances.read().await;
                    instances.iter().find(|i| i.id == id).and_then(|i| {
                        let config_path = i.repo_config_path().to_path_buf();
                        i.sandbox_info
                            .clone()
                            .map(|info| (info, config_path, i.tool.clone()))
                    })
                };
                let attach = state.acp_supervisor.attach_inner(
                    id.clone(),
                    PathBuf::from(&target.project_path),
                    vec![],
                    in_flight_turn,
                    sandbox,
                    reservation,
                );
                match timeout(Duration::from_secs(3), attach).await {
                    Ok(Ok(())) => {
                        // Flagged only once attached: a failed attach respawns on the current binary.
                        // An old build kept for `sandbox.required` is flagged too, to be replaced
                        // once the setting allows it.
                        if !worker_registry::is_build_current(&record) {
                            state.acp_supervisor.mark_build_respawn_pending(&id);
                        }
                        // Its MCP set may have changed while no daemon was watching.
                        state.acp_supervisor.note_mcp_changed();
                        tracing::info!(
                            target: "acp.supervisor",
                            session = %id,
                            pid = record.pid,
                            in_flight_turn,
                            "reattached to existing structured view runner"
                        );
                        if in_flight_turn {
                            seed_in_flight_status(&state, &id).await;
                        }
                        return ResumeOutcome::Attached;
                    }
                    Ok(Err(SupervisorError::SpawnCancelled(_))) => {
                        return ResumeOutcome::SpawnFinished
                    }
                    Ok(Err(SupervisorError::Acp(
                        crate::acp::acp_client::AcpError::AttachTimedOut,
                    ))) => {
                        return ResumeOutcome::Retry;
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(target: "acp.supervisor", session = %id, "attach failed; terminating the worker and falling back to fresh spawn: {e}");
                        if worker_registry::terminate_record_and_wait(record, ())
                            .await
                            .is_err()
                        {
                            return ResumeOutcome::Retry;
                        }
                    }
                    Err(_) => {
                        tracing::warn!(target: "acp.supervisor", session = %id, "attach timed out after 3s; preserving the runner for another attachment attempt");
                        return ResumeOutcome::Retry;
                    }
                }
                // The failed attach released its lease; the spawn needs one that counts toward capacity.
                let session = state.instance_lock(&id).await.lock_owned().await;
                reservation = match admit(&state, &id, target.spawn_kind(), session).await {
                    Ok(Some(reservation)) => reservation,
                    Ok(None) => return ResumeOutcome::SpawnFinished,
                    Err(error @ SupervisorError::CapacityFull { .. }) => {
                        return ResumeOutcome::CapacityDeferred {
                            message: error.to_string(),
                            source_profile: target.source_profile,
                            lifecycle_generation: target.lifecycle_generation,
                        }
                    }
                    Err(error) => return refused_admission(&id, "fallback spawn", error),
                };
                reservation.expected_lifecycle_generation = Some(target.lifecycle_generation);
            }
            AdoptDecision::ReplaceIncompatibleRunner => {
                tracing::info!(
                    target: "acp.supervisor",
                    session = %id,
                    old_runner_version = record.runner_version,
                    new_runner_version = worker_registry::RUNNER_VERSION,
                    "replacing incompatible structured view runner"
                );
                if worker_registry::terminate_record_and_wait(record, ())
                    .await
                    .is_err()
                {
                    return ResumeOutcome::Retry;
                }
            }
            AdoptDecision::EndUnsavedSwitch => {
                tracing::warn!(
                    target: "acp.supervisor",
                    session = %id,
                    pid = record.pid,
                    "a switch of agent or provider was cut off before it was saved; stopping its agent"
                );
                if worker_registry::terminate_record_and_wait(record, ())
                    .await
                    .is_err()
                {
                    return ResumeOutcome::Retry;
                }
            }
            AdoptDecision::RespawnStaleIdle => {
                tracing::info!(
                    target: "acp.supervisor",
                    session = %id,
                    old_build = %record.build_version,
                    new_build = crate::build_info::build_version(),
                    "respawning idle build-stale structured view worker on current binary"
                );
                if worker_registry::terminate_record_and_wait(record, ())
                    .await
                    .is_err()
                {
                    return ResumeOutcome::Retry;
                }
            }
            // A dead record can still hold a live pid whose socket vanished.
            AdoptDecision::FreshSpawn => {
                if worker_registry::terminate_record_and_wait(record, ())
                    .await
                    .is_err()
                {
                    return ResumeOutcome::Retry;
                }
            }
        }
    }

    publish_orphaned_turn_stop(
        &state.acp_supervisor,
        &id,
        decision,
        in_flight_turn || target.agent_turn_open,
    );
    requeue_interrupted_monitor(&state, &id).await;
    let req = match prepare_launch(
        &state.session_service,
        &target,
        LaunchOrigin::Unattended,
        &reservation,
    )
    .await
    {
        Ok(req) => req,
        Err(PrepFailure::Reported | PrepFailure::Cancelled) => return ResumeOutcome::SpawnFinished,
        Err(PrepFailure::Raced) => return ResumeOutcome::Retry,
    };
    let agent = req.agent.clone();
    match state.acp_supervisor.spawn_inner(req, reservation).await {
        Err(e @ SupervisorError::CapacityFull { .. }) => {
            return ResumeOutcome::CapacityDeferred {
                message: e.to_string(),
                source_profile: target.source_profile,
                lifecycle_generation: target.lifecycle_generation,
            }
        }
        Err(SupervisorError::TeardownPending(_)) => return ResumeOutcome::Retry,
        // The supervisor already parked the session; a startup error would bury it.
        Err(SupervisorError::Acp(crate::acp::acp_client::AcpError::RateLimited(_))) | Ok(()) => {}
        Err(e) => report_spawn_failure(&state.session_service, &target, &agent, &e).await,
    }
    ResumeOutcome::SpawnFinished
}

pub(crate) async fn seed_in_flight_status(state: &Arc<AppState>, id: &str) {
    crate::server::acp_events::seed_boot_status(state, id).await;
    let fold = state.session_service.fold_control_state(id).await;
    if fold.last_seq == 0 {
        return;
    }
    let Some(newest) = crate::server::acp_events::status_evidence_seq(
        &state.retry_starting,
        &state.session_service,
        id,
        fold.last_seq,
    )
    .await
    else {
        crate::server::acp_events::recover_missed_retry_assignment(state, id).await;
        return;
    };
    let mut instances = state.instances.write().await;
    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
        if !crate::server::acp_events::retired_before_retry(
            &state.retry_starting,
            inst,
            newest,
            state.acp_supervisor.retired_through(&inst.id),
        ) {
            let old_status = inst.status;
            crate::server::acp_events::apply_status_seed(
                inst,
                fold.sidebar_status(),
                &state.status_tx,
            );
            crate::server::acp_events::settle_retry_starting(
                &state.retry_starting,
                inst,
                old_status,
            );
        }
    }
}

/// Publishes a startup error for a real spawn failure of a still-present session.
async fn report_spawn_failure(
    service: &SessionService,
    target: &ResumeTarget,
    agent: &str,
    error: &SupervisorError,
) {
    if matches!(
        error,
        SupervisorError::AlreadyRunning(_) | SupervisorError::SpawnCancelled(_)
    ) {
        return;
    }
    let message = format!("Failed to start structured view agent {agent:?}: {error}");
    tracing::warn!(target: "acp.supervisor", session = %target.id, agent = %agent,
        "structured view spawn failed: {message}");
    let Ok(state) = service.native_state() else {
        return;
    };
    crate::server::api::publish_startup_error_with_cause_if_current(
        &state,
        &target.id,
        &target.source_profile,
        target.lifecycle_generation,
        message,
        error.startup_cause(),
        target.scheduled_wake,
    )
    .await;
}

/// Why `build_spawn_request` produced no request.
#[derive(Debug)]
enum PrepFailure {
    /// A startup error was published; retrying would repeat it.
    Reported,
    /// The row changed under the tick; the next tick re-evaluates it.
    Raced,
    /// A stop cancelled the launch.
    Cancelled,
}

/// Builds the request of an admitted launch. A failed or cancelled one starts to settle its
/// lease right away, because a purge waits for that while it holds the launch guards.
async fn prepare_launch(
    service: &Arc<SessionService>,
    target: &ResumeTarget,
    origin: LaunchOrigin,
    reservation: &ResumeReservation,
) -> Result<SpawnRequest, PrepFailure> {
    let prepared = build_spawn_request(
        service,
        target,
        origin,
        reservation.cancellation(),
        Some(reservation.lease()),
    )
    .await;
    if prepared.is_err() {
        service
            .acp_supervisor
            .reap_failed_launch(reservation.lease())
            .await;
    }
    prepared
}

/// Builds a fresh-spawn request; on sandbox failure publishes a startup error and returns `Err`.
/// A launch refused for the sandbox login also holds the session under `origin`.
async fn build_spawn_request(
    service: &Arc<SessionService>,
    target: &ResumeTarget,
    origin: LaunchOrigin,
    cancelled: &CancellationToken,
    lease: Option<&crate::acp::runner_lifecycle::Lease>,
) -> Result<SpawnRequest, PrepFailure> {
    let state = service.native_state().map_err(|_| PrepFailure::Raced)?;
    let exclusion =
        LaunchExclusion::acquire_cancellable(state.clone(), &target.id, false, cancelled)
            .await
            .ok_or(PrepFailure::Cancelled)?
            .map_err(|_| PrepFailure::Raced)?;
    let exclusion = match lease {
        Some(lease) => exclusion.holding(lease.clone()),
        None => exclusion,
    };
    let supervisor = &service.acp_supervisor;

    // Re-read under the session lock, for two reasons. A worktree rename holds
    // it across the move, so a snapshotted path could be stale (#2260); and the
    // persisted selectors can be re-picked after the tick snapshotted
    // this target, which the handshake then re-asserts at the agent.
    let (
        cwd,
        seed_history_replay,
        fork_from,
        acp_mode_id,
        acp_effort,
        acp_model_config,
        agent_model,
        agent_provider,
        claude_store_pin,
        instance,
        prior_conversation,
        workspace_info,
    ) = {
        let instances = service.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == target.id) else {
            return Err(PrepFailure::Raced);
        };
        if inst.terminal_handoff.is_some()
            || !inst.launch_is_finalized()
            || inst.lifecycle_generation != target.lifecycle_generation
            || inst.source_profile != target.source_profile
        {
            return Err(PrepFailure::Raced);
        }
        (
            PathBuf::from(&inst.project_path),
            inst.import_pending == Some(true),
            inst.fork_pending.clone(),
            inst.acp_mode_id.clone(),
            inst.acp_effort.clone(),
            inst.acp_model_config.clone(),
            inst.agent_model.clone(),
            inst.agent_provider.clone(),
            inst.selected_claude_store_pin(),
            inst.clone(),
            // A view switch may have recorded the terminal conversation without seeing it.
            target
                .stored_acp_session_id
                .as_ref()
                .is_none_or(|stored| inst.agent_session_id.as_ref() == Some(stored))
                && (inst.agent_session_id.is_some() || inst.pi_session_path.is_some()),
            inst.workspace_info.clone(),
        )
    };
    let config_path = instance.repo_config_path().to_path_buf();
    // From the same read as `account`: a wake can have moved the session to another account
    // since the target was taken.
    let tool = instance.tool.clone();
    let command = instance.command.clone();
    let yolo_mode = instance.yolo_mode;
    let agent = supervisor
        .pick_agent_for_tool(
            &tool,
            instance.agent_name.as_deref(),
            &target.source_profile,
            &config_path,
        )
        .await;
    let (native, exclusion) = crate::server::session_store::NativeSessionStore::open_for_launch(
        state.clone(),
        &instance,
        exclusion,
    )
    .await
    .map_err(|_| PrepFailure::Raced)?;
    let account = super::launch_account(&instance);
    let ensured = crate::server::acp_sandbox::ensure_container_for_session_with_request_env(
        native.clone(),
        instance,
        exclusion,
        Some(agent.clone()),
        Vec::new(),
    )
    .await;
    let (sandbox_info, exclusion) = match ensured {
        Ok(info) => info,
        // A stop that won during preparation is a cancellation, whatever the preparation returned.
        Err(_) if cancelled.is_cancelled() => return Err(PrepFailure::Cancelled),
        Err(e) => {
            if let Some(blocked) = e.downcast_ref::<crate::session::SandboxLoginRequired>() {
                tracing::warn!(target: "acp.supervisor", session = %target.id, "resume launch held: {blocked}");
                service.sandbox_login.hold(&target.id, origin, blocked);
                supervisor.publish_login_required(&target.id, blocked);
                return Err(PrepFailure::Reported);
            }
            if target.scheduled_wake
                && (e.is::<crate::session::LifecycleReservationError>()
                    || e.is::<crate::session::SessionGone>()
                    || e.is::<crate::session::StartBlocked>())
            {
                return Err(PrepFailure::Raced);
            }
            let message = format!(
                "sandbox container ensure failed: {}",
                crate::server::acp_sandbox::launch_error_text(&e)
            );
            tracing::warn!(target: "acp.supervisor", session = %target.id, "reconciler container ensure failed: {e:#}");
            // The failed start gave the guards up, so this waits for them again.
            let publish = crate::server::api::publish_startup_error_with_cause_if_current(
                &state,
                &target.id,
                &target.source_profile,
                target.lifecycle_generation,
                message,
                crate::acp::state::StartupCause::of_launch_error(&e),
                target.scheduled_wake,
            );
            let published = cancelled
                .run_until_cancelled(publish)
                .await
                .ok_or(PrepFailure::Cancelled)?;
            return Err(if published {
                PrepFailure::Reported
            } else {
                PrepFailure::Raced
            });
        }
    };

    // Another worker took the session, so the container was not prepared for this lease.
    if exclusion.occupied() {
        return Err(PrepFailure::Raced);
    }

    Ok(SpawnRequest {
        launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
            store: native,
            generation: target.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        }),
        expected_lifecycle_generation: target.lifecycle_generation,
        session_id: target.id.clone(),
        agent,
        tool: tool.clone(),
        cwd,
        config_path,
        additional_dirs: vec![],
        provider_env: vec![],
        provider: agent_provider,
        model: agent_model,
        // `acp_effort` only holds a user-set effort, so presence is its provenance.
        effort_explicit: acp_effort.is_some(),
        effort: acp_effort,
        model_config: acp_model_config,
        stored_acp_session_id: target.stored_acp_session_id.clone(),
        fork_from,
        sandbox_continuation: crate::acp::supervisor::SandboxContinuation::Persisted,
        sandbox_info,
        workspace_info,
        source_profile: Some(target.source_profile.clone()),
        yolo_mode,
        acp_mode_id,
        agent_command_override: command_override_for_spawn(&tool, &command),
        seed_history_replay,
        prior_conversation,
        claude_store_pin,
        proxy: None,
        account,
        minted_host_env: None,
    })
}

async fn resume_target_for_session(service: &SessionService, id: &str) -> Option<ResumeTarget> {
    let instances = service.instances.read().await;
    instances
        .iter()
        .find(|i| i.id == id && is_resumable(i))
        .map(ResumeTarget::from_instance)
}

pub(crate) enum ResumeTrigger {
    /// A detached resume holds the lease, so `wait_for_worker` blocks until live.
    Started,
    AlreadyResuming,
    NotFound,
}

/// Reserves a resume slot for `id`, then spawns the worker in a detached task
/// that survives the originating request (#1748).
///
/// Callers must not hold `instance_lock`: the admission takes it, and so does the
/// detached spawn in `build_spawn_request` (#3172, #3621).
pub(crate) async fn trigger_resume_background(
    service: &Arc<SessionService>,
    id: &str,
    authority: crate::process::worker_registry::ResumeAuthority,
    origin: LaunchOrigin,
) -> Result<ResumeTrigger, SupervisorError> {
    trigger_resume_observing(service, id, authority, origin, None).await
}

/// [`trigger_resume_background`] admitting against a stop intent the caller already
/// observed (`Some`), so a newer stop is refused instead of cleared.
pub(crate) async fn trigger_resume_observing(
    service: &Arc<SessionService>,
    id: &str,
    authority: crate::process::worker_registry::ResumeAuthority,
    origin: LaunchOrigin,
    observed_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
) -> Result<ResumeTrigger, SupervisorError> {
    if service
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == id && row.terminal_handoff.is_some())
    {
        return Ok(ResumeTrigger::NotFound);
    }
    // Unknown turn state defers the wake: replacing the worker without closing an
    // orphaned turn would leave the session Running.
    let Some(orphaned_turn) = query_flushed(
        &service.acp_supervisor,
        &service.acp_event_store,
        id,
        "open turn",
        |s, id| s.has_open_turn(id),
    )
    .await
    .flatten() else {
        return Err(SupervisorError::EventStoreUnavailable(id.to_string()));
    };
    // As in `admit`.
    let admission = service.instance_lock(id).await.lock_owned().await;
    let (has_stored_id, held) = {
        let instances = service.instances.read().await;
        let row = instances.iter().find(|row| row.id == id);
        (
            row.is_some_and(|row| row.acp_session_id.is_some()),
            row.is_some_and(|row| !row.launch_is_finalized()),
        )
    };
    // A terminal in its hook gives the lock up and keeps its reservation: the caller's wait
    // for a worker then answers "not ready", not "no such session".
    if held {
        return Ok(ResumeTrigger::AlreadyResuming);
    }
    let reservation = match service
        .acp_supervisor
        .begin_resume_observing(
            id,
            ResumeKind::spawn(has_stored_id),
            authority,
            observed_stop,
        )
        .await?
    {
        ResumeReservationOutcome::Reserved(r) => r,
        ResumeReservationOutcome::AlreadyPresent => return Ok(ResumeTrigger::AlreadyResuming),
    };
    let Some(target) = resume_target_for_session(service, id).await else {
        return Ok(ResumeTrigger::NotFound);
    };
    drop(admission);
    let service = Arc::clone(service);
    crate::task_util::spawn_supervised(
        "acp.prompt_wake_resume",
        crate::task_util::PanicPolicy::Log,
        async move {
            // Close a turn a dead worker left open before a new prompt lands (#3686).
            if orphaned_turn {
                service
                    .acp_supervisor
                    .synthesize_stopped_for_orphan(&target.id, "orphaned_at_restart");
            }
            let Ok(req) = prepare_launch(&service, &target, origin, &reservation).await else {
                return;
            };
            let agent = req.agent.clone();
            match service.acp_supervisor.spawn_inner(req, reservation).await {
                // The supervisor already parked the session; a startup error would bury it,
                // and a prompt into a live limit lands here by design now that one can wake a
                // parked session. Same exemption `resume_one` makes.
                Err(SupervisorError::Acp(crate::acp::acp_client::AcpError::RateLimited(_)))
                | Ok(()) => {}
                Err(e) => report_spawn_failure(&service, &target, &agent, &e).await,
            }
        },
    );
    Ok(ResumeTrigger::Started)
}

/// Mark adopted, build-stale workers for respawn before retiring them once their turn drains.
pub(super) async fn respawn_drained_stale_workers(state: &Arc<AppState>) {
    for id in state.acp_supervisor.respawn_pending_ids() {
        if !respawnable_now(state, &id).await {
            continue;
        }
        // A worker started since the mark already runs this build.
        if worker_registry::load(&id)
            .ok()
            .flatten()
            .is_some_and(|record| worker_registry::is_build_current(&record))
        {
            state.acp_supervisor.clear_respawn_pending(&id);
            continue;
        }
        tracing::info!(target: "acp.supervisor", session = %id, reason = "build_stale", "stale structured view worker drained; respawning");
        let generation = state
            .acp_supervisor
            .running_identity(&id)
            .map(|identity| identity.generation)
            .or_else(|| {
                worker_registry::load(&id)
                    .ok()
                    .flatten()
                    .map(|r| r.generation)
            });
        // With nothing naming the runner, a marker written by the stop that removed the record stands.
        if let Some(generation) = generation {
            worker_registry::mark_restart_pending(&id, generation);
        }
        if let Err(error) = worker_registry::terminate_and_wait(&id).await {
            tracing::warn!(target: "acp.supervisor", session = %id, %error, "runtime termination unproven; retaining restart marker");
            continue;
        }
        state.acp_supervisor.clear_respawn_pending(&id);
    }
}

/// Idle, not handed to a terminal, and allowed a replacement launch. A failed probe counts as
/// busy so a live turn is never killed.
pub(super) async fn respawnable_now(state: &Arc<AppState>, id: &str) -> bool {
    let row = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .find(|row| row.id == id)
            .map(|row| (row.terminal_handoff.is_some(), row.is_sandboxed()))
    };
    if row.is_some_and(|(handing_off, _)| handing_off) {
        return false;
    }
    let busy = query_flushed(
        &state.acp_supervisor,
        &state.acp_event_store,
        id,
        "draining stale worker live work",
        |s, id| s.holds_live_work(id),
    )
    .await
    .flatten()
    .unwrap_or(true);
    // Checked after the probe's wait: `sandbox.required` would refuse the replacement.
    !busy
        && !row.is_some_and(|(_, sandboxed)| {
            crate::session::config::enforce_sandbox(sandboxed).is_err()
        })
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{structured_instance, test_state};
    use super::*;

    /// The container was left to another worker, so no request spawns into it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_resume_does_not_spawn_into_another_workers_container() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("occupied", "/tmp/aoe-occupied");
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.tool = "bash".into();
        row.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test".into(),
            container_name: "aoe-occupied".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            workspace_root_identity: None,
            container_workdir: None,
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let _other = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
            .unwrap();

        let request = build_spawn_request(
            &state.session_service,
            &ResumeTarget::from_instance(&row),
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await;
        assert!(matches!(request, Err(PrepFailure::Raced)));
    }

    /// A wake can move the session to another account after the launch target was taken; the
    /// launch must run as the account it is recorded against.
    #[tokio::test]
    #[serial_test::serial]
    async fn build_spawn_request_launches_the_tool_the_row_has_now() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("moved", "/tmp/aoe-account-moved");
        row.id = "sess-account-moved".to_string();
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.tool = "claude-a".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let target = ResumeTarget::from_instance(&row);
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        state.instances.write().await[0].tool = "claude-b".into();
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows[0].tool = "claude-b".into();
                Ok(())
            })
            .unwrap();

        let request = build_spawn_request(
            &state.session_service,
            &target,
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("the launch is built");

        assert_eq!(request.tool, "claude-b");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn build_spawn_request_reads_live_session_fields() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut moved = Instance::new("renamed", "/tmp/aoe-2260-after-rename");
        moved.id = "sess-moved".to_string();
        moved.source_profile = "default".into();
        moved.view = crate::session::View::Structured;
        moved.acp_effort = Some("high".to_string());
        let mut unpinned = Instance::new("unpinned", "/tmp/aoe-effort-respawn");
        unpinned.id = "sess-unpinned".to_string();
        unpinned.source_profile = "default".into();
        unpinned.view = crate::session::View::Structured;
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![moved.clone(), unpinned.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![
            moved.clone(),
            unpinned.clone(),
        ]);

        // The snapshot predates a worktree rename (#2260).
        let mut target = ResumeTarget::from_instance(&moved);
        target.project_path = "/tmp/aoe-2260-before-rename".to_string();
        let req = build_spawn_request(
            &state.session_service,
            &target,
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(req.cwd, PathBuf::from("/tmp/aoe-2260-after-rename"));
        assert_eq!(req.effort.as_deref(), Some("high"));

        let req = build_spawn_request(
            &state.session_service,
            &ResumeTarget::from_instance(&unpinned),
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(req.effort, None);

        // The model too: a pick landing after the tick snapshotted its targets
        // must reach the worker the tick is about to start. The handshake
        // re-asserts whatever the request carries, so a snapshot read here does
        // not merely miss the pick, it pushes the replaced value at the agent.
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|i| i.id == "sess-moved")
            .expect("fixture")
            .agent_model = Some("claude-opus-5".to_string());
        let req = build_spawn_request(
            &state.session_service,
            &target,
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(req.model.as_deref(), Some("claude-opus-5"));
    }

    /// Without it, a failed load of a switched conversation starts a new one unannounced.
    #[tokio::test]
    #[serial_test::serial]
    async fn build_spawn_request_expects_the_conversation_a_view_switch_recorded() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        for (case, stored, terminal, expected) in [
            ("switched", Some("sid"), Some("sid"), true),
            ("no stored id", None, Some("sid"), true),
            ("its own conversation", Some("acp"), Some("sid"), false),
            ("structured only", Some("acp"), None, false),
        ] {
            let mut inst = Instance::new(case, "/tmp/aoe-prior-conversation");
            inst.source_profile = "default".into();
            inst.view = crate::session::View::Structured;
            inst.acp_session_id = stored.map(Into::into);
            inst.agent_session_id = terminal.map(Into::into);
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![inst.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
            let req = build_spawn_request(
                &state.session_service,
                &ResumeTarget::from_instance(&inst),
                LaunchOrigin::Unattended,
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(req.prior_conversation, expected, "{case}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn build_spawn_request_carries_the_workspace_layout() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut ws = crate::server::test_support::workspace_instance(
            "ws-resume",
            std::path::Path::new("/tmp/aoe-ws-resume"),
        );
        ws.id = "sess-ws-resume".to_string();
        ws.source_profile = "default".into();
        ws.view = crate::session::View::Structured;
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![ws.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![ws.clone()]);

        // The target snapshot carries no workspace; the request must read the live row.
        let mut target = ResumeTarget::from_instance(&ws);
        target.project_path = "/tmp/aoe-ws-resume-stale".to_string();
        let req = build_spawn_request(
            &state.session_service,
            &target,
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        crate::server::test_support::assert_carries_workspace(
            req.workspace_info.as_ref(),
            &ws,
            "build_spawn_request",
        );
    }

    /// #4127: a request is not an observation. Building one derives the route
    /// it will carry, but only a launch that attests one may write the marker,
    /// so the row keeps deriving it and a later alias declaration still reaches
    /// the next launch.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_resume_request_derives_the_route_without_persisting_a_guess() {
        let (home, state, project) = test_state("s-legacy-routing");
        let profile = "legacy-acp-routing";
        let store = home.path().join(".claude");
        let sid = "11111111-1111-4111-8111-111111111111";
        let mut instance = Instance::new("legacy", project.path().to_str().unwrap());
        instance.id = "s-legacy-routing".into();
        instance.view = crate::session::View::Structured;
        instance.source_profile = profile.into();
        instance.agent_session_id = Some(sid.into());
        instance.agent_session_binding = Some(crate::session::ConversationBinding {
            session_id: sid.into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec![store],
                configuration: Vec::new(),
                cwd: project.path().to_path_buf(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        let storage = crate::session::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                *rows = vec![instance.clone()];
                Ok(())
            })
            .unwrap();
        state.instances.write().await[0] = instance;

        let target = {
            let instances = state.instances.read().await;
            ResumeTarget::from_instance(&instances[0])
        };
        let request = build_spawn_request(
            &state.session_service,
            &target,
            LaunchOrigin::Unattended,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            request
                .claude_store_pin
                .as_ref()
                .unwrap()
                .exported_default_store,
            Some(false)
        );
        // The resume request carries the derived route, and neither the
        // in-memory row nor the persisted one is rewritten with a guess about
        // the configuration as it stands: a later alias declaration still
        // reaches the next launch.
        let marker = |row: &Instance| {
            row.agent_session_binding
                .as_ref()
                .unwrap()
                .execution
                .as_ref()
                .unwrap()
                .exported_default_store
        };
        assert_eq!(marker(&state.instances.read().await[0]), None);
        let persisted = storage.load().unwrap();
        assert_eq!(marker(&persisted[0]), None);
    }

    /// A live stale worker must never be classified dead, which would lose its PID.
    #[test]
    fn adopt_decision_truth_table() {
        use AdoptDecision::*;
        let cases = [
            ((false, false, false, false), FreshSpawn),
            ((false, true, true, true), FreshSpawn),
            ((true, true, true, false), Attach),
            ((true, true, true, true), Attach),
            ((true, false, true, false), RespawnStaleIdle),
            ((true, false, true, true), AdoptStaleForDrain),
            ((true, true, false, false), ReplaceIncompatibleRunner),
            ((true, true, false, true), ReplaceIncompatibleRunner),
            ((true, false, false, false), ReplaceIncompatibleRunner),
            ((true, false, false, true), ReplaceIncompatibleRunner),
        ];
        for ((live, build, runner, holds_live_work), expected) in cases {
            assert_eq!(
                adopt_decision(live, build, runner, holds_live_work, false),
                expected,
                "live={live} build={build} runner={runner} holds_live_work={holds_live_work}"
            );
            let unsaved = adopt_decision(live, build, runner, holds_live_work, true);
            let ends = if live { EndUnsavedSwitch } else { FreshSpawn };
            assert_eq!(unsaved, ends, "live={live} build={build} runner={runner}");
        }
    }

    /// A Daemon that ended before it saved a switch leaves its runner behind. The next one must
    /// not take that runner for the agent and provider the row still names.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_runner_of_a_switch_that_was_not_saved_is_not_reattached() {
        use super::super::test_fixtures::Tick;
        use crate::acp::supervisor::test_support::HeldAttachRunner;
        for (what, saved) in [
            ("agent", false),
            ("agent", true),
            ("provider", false),
            ("provider", true),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let id = "reconciler-unsaved-switch";
            let mut row = structured_instance(id, project.path().to_str().unwrap());
            row.agent_name = Some("claude".into());
            row.agent_provider = Some("vertex".into());
            let mut runner = HeldAttachRunner::ready(id, project.path(), 17, Some("default"));
            runner.record.switched_from = Some(worker_registry::SwitchedFrom::of(&row));
            runner.record.scope = worker_registry::ScopeOwnership::Unscoped;
            worker_registry::save(&runner.record).unwrap();
            match what {
                _ if !saved => {}
                "agent" => row.agent_name = Some("codex".into()),
                _ => row.agent_provider = Some("api".into()),
            }
            let rows = vec![row];
            crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
            let launcher = crate::server::test_support::succeeding_launcher();
            let state =
                crate::server::test_support::build_test_app_state_with_launcher(rows, launcher);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            Tick::default().run(&state).await;

            let running = state.acp_supervisor.running_identity(id);
            let reattached = running.as_ref() == Some(&runner.identity);
            assert_eq!(reattached, saved, "{what}, saved: {saved}");
            assert!(
                state.acp_supervisor.is_running(id).await,
                "{what}, saved: {saved}"
            );
            assert_eq!(
                worker_registry::is_record_executing(&runner.record),
                saved,
                "{what}, saved: {saved}"
            );
            state.acp_supervisor.detach_all().await;
        }
    }

    /// A wake that cannot read the event log defers instead of spawning past an
    /// orphaned turn; the retry after recovery closes it.
    #[tokio::test]
    #[serial_test::serial]
    async fn prompt_wake_defers_while_the_open_turn_is_unknown() {
        let id = "sess-wake-unknown";
        let (_home, state, _project) = test_state(id);
        let status = state.instances.read().await[0].status;
        state.instances.write().await[0].status = crate::session::Status::Creating;
        let held = trigger_resume_background(
            &state.session_service,
            id,
            crate::process::worker_registry::ResumeAuthority::Explicit,
            LaunchOrigin::Interactive,
        )
        .await;
        assert!(matches!(held, Ok(ResumeTrigger::AlreadyResuming)));
        state.instances.write().await[0].status = status;
        let chunk = crate::acp::Event::AgentMessageChunk {
            text: "woken".into(),
            message_id: None,
        };
        state.acp_event_store.record(id, 1, &chunk).unwrap();
        state.acp_supervisor.hydrate_seqs([(id.to_string(), 1)]);
        let authority = crate::process::worker_registry::ResumeAuthority::Explicit;

        state.acp_event_store.test_set_unavailable(true);
        let deferred = trigger_resume_background(
            &state.session_service,
            id,
            authority,
            LaunchOrigin::Interactive,
        )
        .await;
        assert!(matches!(
            deferred,
            Err(SupervisorError::EventStoreUnavailable(_))
        ));
        assert!(
            !state.acp_supervisor.is_running(id).await,
            "nothing spawned"
        );

        state.acp_event_store.test_set_unavailable(false);
        let trigger = trigger_resume_background(
            &state.session_service,
            id,
            authority,
            LaunchOrigin::Interactive,
        )
        .await
        .expect("the retry is admitted");
        assert!(matches!(trigger, ResumeTrigger::Started));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while state.acp_event_store.has_open_turn(id) != Some(false) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the orphaned turn was lost"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A session that left the live set after the snapshot is never spawned.
    #[tokio::test]
    #[serial_test::serial]
    async fn resume_one_rechecks_eligibility_under_the_lease() {
        let id = "s-archived-late";
        let (_home, state, project) = test_state(id);
        let target = ResumeTarget::from_instance(&structured_instance(
            id,
            &project.path().to_string_lossy(),
        ));
        state.instances.write().await[0].archive();

        let outcome = resume_one(Arc::clone(&state), target).await;
        assert!(matches!(outcome, ResumeOutcome::Retry));
        assert_eq!(
            state.acp_supervisor.worker_state(id).await,
            crate::daemon::AcpWorkerState::Absent
        );
        assert!(state.acp_event_store.replay_from(id, 0).is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_drained_stale_host_worker_stays_when_a_sandbox_is_required() {
        let id = "sess-stale-required";
        let (_home, state, _project) = test_state(id);
        state.acp_supervisor.mark_build_respawn_pending(id);
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        respawn_drained_stale_workers(&state).await;
        assert_eq!(state.acp_supervisor.respawn_pending_ids(), [id]);

        // Turned off after a current worker replaced the stale one: the mark goes, the worker stays.
        let mut worker = crate::acp::supervisor::test_support::save_child_record(id);
        crate::session::update_config(|config| config.sandbox.required = false).unwrap();
        respawn_drained_stale_workers(&state).await;
        assert!(state.acp_supervisor.respawn_pending_ids().is_empty());
        assert!(worker.0.try_wait().unwrap().is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn requeue_interrupted_monitor_queues_only_over_an_armed_monitor() {
        // (armed, description): `None` is how a background command arms.
        for (armed, description) in [
            (true, Some("watch for X".to_string())),
            (true, None),
            (false, None),
        ] {
            let id = "sess-monitor";
            let (_home, state, _project) = test_state(id);
            if armed {
                let event = crate::acp::state::Event::MonitorArmed {
                    description,
                    timeout_ms: None,
                    tool_call_id: None,
                };
                state.acp_event_store.record(id, 1, &event).unwrap();
            }

            requeue_interrupted_monitor(&state, id).await;

            let synthesized = state.instances.read().await[0]
                .pending_initial_turn
                .as_ref()
                .map(|t| t.synthesized);
            assert_eq!(synthesized, armed.then_some(true), "armed={armed}");
        }
    }

    /// The runner replays the completion of its last user prompt on every attach. Across the
    /// reconciler's real classification and attach, that replay must neither publish a
    /// `Stopped` for an open agent-initiated turn nor release its live-work hold; only the
    /// turn's own terminal does.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retained_prompt_completion_does_not_close_an_agent_turn_on_reattach() {
        use super::super::test_fixtures::Tick;
        use crate::acp::supervisor::test_support::{HeldAttachRunner, ObservedProcessControl};
        use crate::acp::Event;

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let id = "reconciler-agent-turn-reattach";
        let row = structured_instance(id, project.path().to_str().unwrap());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let control = Arc::new(ObservedProcessControl::default());
        let state = crate::server::test_support::build_test_app_state_impl(
            vec![row],
            vec![],
            vec![],
            None,
            false,
            |_| {},
            |supervisor| supervisor.with_process_control(control.clone()),
        );
        let mut runner =
            HeldAttachRunner::new(id, project.path(), 17, Some("default")).with_trailing_chunk();
        // A finished user prompt, then an agent-initiated turn that has not stopped.
        let seeded = [
            Event::UserPromptSent {
                text: "go".into(),
                attachments: vec![],
                prompt_id: None,
                merged_prompt_ids: Vec::new(),
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
                prompt_response: None,
            },
            Event::AgentMessageChunk {
                text: "woken".into(),
                message_id: None,
            },
        ];
        for (i, event) in seeded.iter().enumerate() {
            state
                .acp_event_store
                .record(id, i as u64 + 1, event)
                .unwrap();
        }
        state.acp_supervisor.hydrate_seqs([(id.into(), 3)]);
        let mut rx = state.acp_events_tx.subscribe();
        let first = tokio::spawn({
            let state = state.clone();
            async move {
                let mut tick = Tick::default();
                tick.run(&state).await;
                tick
            }
        });
        runner.entered().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::resume();
        let mut tick = first.await.unwrap();
        runner.disconnected().await;

        tick.run(&state).await;
        assert_eq!(
            state.acp_supervisor.running_identity(id),
            Some(runner.identity)
        );
        runner.complete_turn();
        let store = &state.acp_event_store;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !store.replay_from(id, 0).iter().any(|(_, e)| {
                matches!(e, Event::AgentMessageChunk { text, .. } if text == "after the retained completion")
            }) {
                rx.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        // The completion precedes that chunk on the same stream, so it has been handled.
        let stops = |store: &crate::acp::event_store::EventStore| {
            store
                .replay_from(id, 0)
                .iter()
                .filter(|(_, e)| matches!(e, Event::Stopped { .. }))
                .count()
        };
        assert_eq!(
            stops(store),
            1,
            "the retained completion published a Stopped"
        );
        assert_eq!(store.holds_live_work(id), Some(true));

        store
            .record(
                id,
                1000,
                &Event::Stopped {
                    reason: "agent_idle".into(),
                    initiator: None,
                    prompt_response: None,
                },
            )
            .unwrap();
        assert_eq!(store.holds_live_work(id), Some(false));
        state.acp_supervisor.detach_all().await;
    }
}
