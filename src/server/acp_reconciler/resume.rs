//! Resuming a single session's worker: attach to a live runner or fresh-spawn one.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::time::timeout_at;
use tokio_util::sync::CancellationToken;

use super::{is_resumable, query_flushed, AppState, ResumeOutcome};
use crate::acp::event_store::ControlKnowledge::Known;
use crate::acp::supervisor::{
    command_override_for_spawn, ResumeKind, ResumeReservation, SpawnRequest, SupervisorError,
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
    pub(super) created_at: crate::time::Timestamp,
    pub(super) native_scope: Option<crate::acp::state::NativeObservationScope>,
    pub(super) project_path: String,
    pub(super) stored_acp_session_id: Option<String>,
    pub(super) source_profile: String,
    pub(super) in_flight_turn: bool,
    pub(super) historical_control_known: bool,
    pub(super) scheduled_wake: bool,
    selection: ResumeSelection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeSelection {
    Resolved,
    ExplicitRetry,
    AwaitingChoice,
}

impl ResumeTarget {
    pub(super) fn from_instance(inst: &Instance) -> Self {
        let selection = match inst.require_resolved_acp_selection() {
            Err(crate::acp::establishment::EstablishmentRefusal::Unresolved)
                if inst.prepared_acp_retry().is_some() =>
            {
                ResumeSelection::ExplicitRetry
            }
            Err(crate::acp::establishment::EstablishmentRefusal::Unresolved) => {
                ResumeSelection::AwaitingChoice
            }
            _ => ResumeSelection::Resolved,
        };
        Self {
            id: inst.id.clone(),
            lifecycle_generation: inst.lifecycle_generation,
            created_at: inst.created_at,
            native_scope: None,
            project_path: inst.project_path.clone(),
            stored_acp_session_id: inst.acp_session_id.clone(),
            source_profile: inst.source_profile.clone(),
            in_flight_turn: false,
            historical_control_known: true,
            scheduled_wake: false,
            selection,
        }
    }

    fn spawn_kind(&self) -> ResumeKind {
        spawn_kind(self.stored_acp_session_id.is_some())
    }

    fn unavailable(
        &self,
        refusal: worker_registry::ControlAdmissionRefusal,
        origin: Option<&crate::acp::runner_lifecycle::Lease>,
    ) -> ResumeOutcome {
        self.observed_refusal(refusal, origin, false)
    }

    fn observed_refusal(
        &self,
        refusal: worker_registry::ControlAdmissionRefusal,
        origin: Option<&crate::acp::runner_lifecycle::Lease>,
        registry_observed: bool,
    ) -> ResumeOutcome {
        ResumeOutcome::Unavailable {
            scope: match origin {
                Some(lease) => lease.native_scope().ok().flatten(),
                None => self.native_scope.clone(),
            },
            refusal,
            originating_epoch: origin.map(|lease| lease.epoch()),
            registry_observed,
        }
    }

    /// Busy custody is not a stale scope. Keep any prior authority for a later tick.
    pub(super) async fn try_freeze_native_scope(
        &mut self,
        previous: Option<crate::acp::state::NativeObservationScope>,
    ) -> anyhow::Result<bool> {
        let (profile, id, created_at, generation) = (
            self.source_profile.clone(),
            self.id.clone(),
            self.created_at,
            self.lifecycle_generation,
        );
        let scope = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let storage = crate::session::Storage::open_reference(&profile)?;
            let context = crate::acp::state::NativeEventContext::capture_identity(
                &id, created_at, generation, &storage,
            )?;
            let scope = if let Some(scope) = previous.filter(|scope| scope.context == context) {
                scope
            } else {
                crate::acp::state::NativeObservationScope {
                    context,
                    choice: None,
                    fence: crate::session::NativeInputFence::capture_route(
                        storage.profile(),
                        &id,
                        created_at,
                        generation,
                        false,
                        Some(storage.bound_profile_identity()?),
                    )?,
                }
            };
            let Some(_guard) = scope.fence.try_lock_observation_matching(|_| true)? else {
                return Ok(None);
            };
            drop(_guard);
            Ok(Some(scope))
        })
        .await??;
        let Some(scope) = scope else {
            return Ok(false);
        };
        self.native_scope = Some(scope);
        Ok(true)
    }
}

fn spawn_kind(has_stored_id: bool) -> ResumeKind {
    if has_stored_id {
        ResumeKind::Spawn
    } else {
        ResumeKind::SpawnFirst
    }
}

/// What to do with the registry record of a session with no in-memory worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdoptDecision {
    /// No usable record: sweep and fresh-spawn.
    FreshSpawn,
    Attach,
    /// Build-stale worker: observe any work missed while detached, then drain it (#1754).
    AdoptStaleForDrain,
    ReplaceIncompatibleRunner,
}

/// Run only after admission proved absence or the exact predecessor was retired.
async fn close_orphaned_turn(
    service: &SessionService,
    lease: &crate::acp::runner_lifecycle::Lease,
    decision: AdoptDecision,
) -> Result<(), SupervisorError> {
    let id = lease.session_id();
    #[cfg(test)]
    tests::pause_before_orphan_probe(id).await;
    let reason = if decision == AdoptDecision::ReplaceIncompatibleRunner {
        "runner_protocol_upgraded"
    } else {
        "orphaned_at_restart"
    };
    let Some(Ok((head, turn, park))) = query_flushed(
        &service.acp_supervisor,
        &service.acp_event_store,
        id,
        "orphaned turn",
        |store, id| -> anyhow::Result<_> {
            let head = store.highest_seq(id)?;
            let turn = store.has_open_turn(id)?;
            let park = store.rate_limit_park(id)?;
            anyhow::ensure!(
                store.highest_seq(id)? == head,
                "orphaned turn changed during observation"
            );
            Ok((head, turn, park))
        },
    )
    .await
    else {
        return Err(SupervisorError::EventStoreUnavailable(id.to_owned()));
    };
    service.acp_supervisor.validate_reserved_resume(lease)?;
    if turn != Known(false)
        && !matches!(park, Known(Some(_)))
        && !service
            .acp_supervisor
            .publish_stopped_if_seq(id, reason, head)
    {
        return Err(SupervisorError::EventStoreUnavailable(id.to_owned()));
    }
    Ok(())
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

async fn admit(
    state: &AppState,
    id: &str,
    kind: ResumeKind,
    predecessor: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    legacy: Option<&worker_registry::AttestedV5Runner>,
) -> Result<Option<crate::acp::supervisor::ResumeReservation>, SupervisorError> {
    let outcome = match predecessor {
        Some(predecessor) => {
            state
                .acp_supervisor
                .begin_governed_replacement(id, kind, predecessor, legacy)
                .await?
        }
        None => {
            state
                .acp_supervisor
                .begin_resume(
                    id,
                    kind,
                    crate::process::worker_registry::ResumeAuthority::Automatic,
                )
                .await?
        }
    };
    Ok(outcome)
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

pub(super) fn may_replace_v5(refusal: &worker_registry::ControlAdmissionRefusal) -> bool {
    use worker_registry::ControlRefusalReason;
    matches!(
        refusal.reason,
        ControlRefusalReason::ProtocolIncompatible | ControlRefusalReason::ProtocolUnknown
    ) && refusal.declared_protocol.is_none_or(|version| version == 5)
}

/// Old journal frames can rule out retirement. They never qualify a prompt for delivery.
async fn legacy_idle_frontier(
    state: &AppState,
    target: &ResumeTarget,
    record: &worker_registry::WorkerRecord,
) -> Option<u64> {
    let sid = target.stored_acp_session_id.as_deref()?;
    if sid.is_empty()
        || record.stored_acp_session_id.as_deref() != Some(sid)
        || record.source_profile.as_deref() != Some(target.source_profile.as_str())
        || !state.instances.read().await.iter().any(|row| {
            row.id == target.id
                && row.created_at == target.created_at
                && row.lifecycle_generation == target.lifecycle_generation
                && row.source_profile == target.source_profile
                && row.acp_session_id.as_deref() == Some(sid)
                && row.status == crate::session::Status::Idle
                && row.pending_initial_turn.is_none()
        })
    {
        return None;
    }
    let started_at = i64::try_from(record.started_at).ok()?.checked_mul(1000)?;
    query_flushed(
        &state.acp_supervisor,
        &state.acp_event_store,
        &target.id,
        "legacy idle frontier",
        move |store, id| -> anyhow::Result<_> {
            let Some(probe) = store.terminal_repair_probe(id) else {
                return Ok(None);
            };
            let completed = matches!(&probe.substantive,
                crate::acp::Event::Stopped { reason, .. }
                    if matches!(reason.as_str(), "end_turn" | "prompt_complete" | "agent_idle" | "inferred_prompt_complete"));
            let idle = completed
                && probe.substantive_at_ms >= started_at
                && store.holds_live_work(id)? != Known(true)
                && !matches!(store.rate_limit_park(id)?, Known(Some(_)))
                && store.unresolved_approval_nonces(id).is_empty()
                && store.unresolved_elicitation_nonces(id).is_empty()
                && store.highest_seq(id)? == probe.latest_seq;
            Ok(idle.then_some(probe.latest_seq))
        },
    )
    .await?
    .ok()?
}

pub(super) async fn resume_one(state: Arc<AppState>, mut target: ResumeTarget) -> ResumeOutcome {
    if target.selection == ResumeSelection::ExplicitRetry {
        return ResumeOutcome::NeedsConversationChoice;
    }
    let id = target.id.clone();
    let in_flight_turn = target.in_flight_turn;
    if target.native_scope.is_none() {
        match target.try_freeze_native_scope(None).await {
            Ok(true) => {}
            Ok(false) => return ResumeOutcome::AdmissionDeferred,
            Err(_) => return ResumeOutcome::Retry,
        }
    }

    let probe_id = id.clone();
    let mut legacy = None;
    let record = match tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let registry =
            worker_registry::try_registry_lock(&probe_id)?.ok_or(worker_registry::RegistryBusy)?;
        let admission = registry.control_admission();
        let legacy = match &admission {
            Err(refusal) if may_replace_v5(refusal) => registry.record()?,
            _ => None,
        };
        Ok((admission, legacy))
    })
    .await
    {
        Ok(Ok((Ok(record), _))) => record,
        Ok(Ok((Err(refusal), candidate))) => {
            if let Some(record) = candidate {
                if let Some(frontier) = legacy_idle_frontier(&state, &target, &record).await {
                    if let Ok(attested) = worker_registry::AttestedV5Runner::observe(record).await {
                        let record = attested.record().clone();
                        legacy = Some((attested, frontier));
                        Some(record)
                    } else {
                        return target.observed_refusal(refusal, None, true);
                    }
                } else {
                    return target.observed_refusal(refusal, None, true);
                }
            } else {
                tracing::warn!(target: "acp.supervisor", session = %id, ?refusal,
                    "resume: retained runtime admission refused");
                return target.observed_refusal(refusal, None, true);
            }
        }
        Ok(Err(error)) if error.is::<worker_registry::RegistryBusy>() => {
            return ResumeOutcome::RegistryBusy;
        }
        Ok(Err(_)) => return ResumeOutcome::Retry,
        Err(error) => {
            tracing::warn!(target: "acp.supervisor", session = %id, %error,
                "resume: retained runtime admission probe failed");
            return ResumeOutcome::Retry;
        }
    };
    let decision = match &record {
        _ if legacy.is_some() => AdoptDecision::ReplaceIncompatibleRunner,
        Some(record) if worker_registry::retained_process_may_be_alive(record) => {
            if !worker_registry::is_runner_current(record) {
                return target.unavailable(
                    worker_registry::ControlAdmissionRefusal::from_record(
                        record,
                        worker_registry::ControlRefusalReason::ProtocolIncompatible,
                    ),
                    None,
                );
            }
            if worker_registry::is_build_current(record) {
                AdoptDecision::Attach
            } else {
                // Even a complete journal can miss work started while detached.
                // Attach and replay before deciding whether the stale build can retire.
                AdoptDecision::AdoptStaleForDrain
            }
        }
        _ => AdoptDecision::FreshSpawn,
    };
    let kind = match decision {
        AdoptDecision::Attach | AdoptDecision::AdoptStaleForDrain => ResumeKind::Attach,
        _ if target.selection != ResumeSelection::Resolved => {
            return ResumeOutcome::NeedsConversationChoice;
        }
        _ => target.spawn_kind(),
    };
    let predecessor = record
        .as_ref()
        .filter(|_| decision == AdoptDecision::ReplaceIncompatibleRunner)
        .map(crate::acp::runner_lifecycle::RunnerIdentity::from_record);
    // Take the lease before launch preparation so a stop landing from here on is honored.
    let mut reservation = match admit(
        &state,
        &id,
        kind,
        predecessor,
        legacy.as_ref().map(|(attested, _)| attested),
    )
    .await
    {
        Ok(Some(reservation)) => reservation,
        Ok(None) => return ResumeOutcome::SpawnFinished,
        Err(error) if error.is_registry_busy() => return ResumeOutcome::RegistryBusy,
        Err(SupervisorError::Acp(
            crate::acp::acp_client::AcpError::RetainedRuntimeUnavailable(refusal),
        )) => return target.observed_refusal(*refusal, None, true),
        Err(error @ SupervisorError::CapacityFull { .. }) => {
            return ResumeOutcome::CapacityDeferred {
                message: error.to_string(),
                source_profile: target.source_profile,
                lifecycle_generation: target.lifecycle_generation,
            };
        }
        Err(error) => return refused_admission(&id, "resume", error),
    };
    reservation.expected_lifecycle_generation = Some(target.lifecycle_generation);
    let mut originating_lease = reservation.lease().clone();
    // The snapshot may predate an archive, snooze, trash or stop.
    if resume_target_for_session(&state.session_service, &id)
        .await
        .filter(|fresh| {
            fresh.lifecycle_generation == target.lifecycle_generation
                && fresh.created_at == target.created_at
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
                let attach_deadline = reservation.admission_deadline();
                let attach = attach_retained_target(&state.session_service, &target, reservation);
                match timeout_at(attach_deadline, attach).await {
                    Ok(Ok(())) => {
                        // The live runner proves the accepted birth; no new process was created.
                        let completed_id = id.clone();
                        let generation = target.lifecycle_generation;
                        let completed = tokio::task::spawn_blocking(move || {
                            crate::session::initial_launch::complete(&completed_id, generation)
                        })
                        .await;
                        if !matches!(completed, Ok(Ok(()))) {
                            tracing::warn!(target: "acp.supervisor", session = %id,
                                "could not consume the attached worker first-start approval: {completed:?}");
                        }
                        // Mark only an attached worker so a stale live turn can drain.
                        // An old build kept for `sandbox.required` is flagged too, to be replaced
                        // once the setting allows it.
                        if !worker_registry::is_build_current(&record) {
                            state.acp_supervisor.mark_build_respawn_pending(&id);
                        }
                        // A daemon may have marked this exact runner for reload but died before
                        // retiring it. Its MCP set may have changed while no daemon was watching.
                        state.acp_supervisor.recover_unfinished_mcp_reload(&id);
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
                    Ok(Err(error)) if error.is_registry_busy() => {
                        return ResumeOutcome::RegistryBusy;
                    }
                    Ok(Err(SupervisorError::SpawnCancelled(_))) => {
                        return ResumeOutcome::SpawnFinished;
                    }
                    Ok(Err(SupervisorError::Acp(
                        crate::acp::acp_client::AcpError::RetainedRuntimeUnavailable(refusal),
                    ))) => return target.unavailable(*refusal, Some(&originating_lease)),
                    Ok(Err(SupervisorError::Acp(
                        crate::acp::acp_client::AcpError::AttachTimedOut
                        | crate::acp::acp_client::AcpError::AttachInterrupted,
                    )))
                    | Err(_) => {
                        tracing::debug!(target: "acp.supervisor", session = %id,
                            "retained attach interrupted; preserving the original runner");
                        return ResumeOutcome::AttachInterrupted {
                            scope: target.native_scope,
                            refusal: worker_registry::ControlAdmissionRefusal::from_record(
                                &record,
                                worker_registry::ControlRefusalReason::OwnershipUnconfirmed,
                            ),
                        };
                    }
                    Ok(Err(e)) => {
                        if worker_registry::retained_process_may_be_alive(&record) {
                            return target.unavailable(
                                worker_registry::ControlAdmissionRefusal::from_record(
                                    &record,
                                    worker_registry::ControlRefusalReason::OwnershipUnconfirmed,
                                ),
                                Some(&originating_lease),
                            );
                        }
                        if target.selection != ResumeSelection::Resolved {
                            return ResumeOutcome::NeedsConversationChoice;
                        }
                        tracing::warn!(target: "acp.supervisor", session = %id,
                            "dead runner attachment failed; following existing retirement policy: {e}");
                        if let Err(error) =
                            worker_registry::terminate_record_and_wait(record, ()).await
                        {
                            return if error.is::<worker_registry::RegistryBusy>() {
                                ResumeOutcome::RegistryBusy
                            } else {
                                ResumeOutcome::Retry
                            };
                        }
                    }
                }
                // The failed attach released its lease; the spawn needs one that counts toward capacity.
                reservation = match admit(&state, &id, target.spawn_kind(), None, None).await {
                    Ok(Some(reservation)) => reservation,
                    Ok(None) => return ResumeOutcome::SpawnFinished,
                    Err(error) if error.is_registry_busy() => return ResumeOutcome::RegistryBusy,
                    Err(SupervisorError::Acp(
                        crate::acp::acp_client::AcpError::RetainedRuntimeUnavailable(refusal),
                    )) => return target.observed_refusal(*refusal, None, true),
                    Err(error @ SupervisorError::CapacityFull { .. }) => {
                        return ResumeOutcome::CapacityDeferred {
                            message: error.to_string(),
                            source_profile: target.source_profile,
                            lifecycle_generation: target.lifecycle_generation,
                        };
                    }
                    Err(error) => return refused_admission(&id, "fallback spawn", error),
                };
                reservation.expected_lifecycle_generation = Some(target.lifecycle_generation);
                originating_lease = reservation.lease().clone();
            }
            AdoptDecision::ReplaceIncompatibleRunner => {
                if let Some((_, frontier)) = &legacy {
                    if legacy_idle_frontier(&state, &target, &record).await != Some(*frontier)
                        || state
                            .acp_supervisor
                            .validate_reserved_resume(reservation.lease())
                            .is_err()
                        || worker_registry::stop_requested(&id)
                    {
                        return ResumeOutcome::Retry;
                    }
                }
                tracing::info!(
                    target: "acp.supervisor",
                    session = %id,
                    old_runner_version = record.runner_version,
                    new_runner_version = worker_registry::RUNNER_VERSION,
                    "replacing incompatible structured view runner"
                );
                if let Err(error) = worker_registry::terminate_record_and_wait(record, ()).await {
                    return if error.is::<worker_registry::RegistryBusy>() {
                        ResumeOutcome::RegistryBusy
                    } else {
                        ResumeOutcome::Retry
                    };
                }
            }
            // Admission and exact retirement still have to prove the route is absent.
            AdoptDecision::FreshSpawn => {
                if let Err(error) = worker_registry::terminate_record_and_wait(record, ()).await {
                    return if error.is::<worker_registry::RegistryBusy>() {
                        ResumeOutcome::RegistryBusy
                    } else {
                        ResumeOutcome::Retry
                    };
                }
            }
        }
    }

    if let Err(error) =
        close_orphaned_turn(&state.session_service, reservation.lease(), decision).await
    {
        tracing::debug!(target: "acp.supervisor", session = %id, %error, "orphan terminal not committed");
        return ResumeOutcome::Retry;
    }
    requeue_interrupted_monitor(&state, &id).await;
    let req = match prepare_launch(
        &state.session_service,
        &target,
        LaunchOrigin::Unattended,
        reservation.cancellation(),
        reservation.lease(),
        None,
    )
    .await
    {
        Ok(req) => req,
        Err(PrepFailure::Reported | PrepFailure::Cancelled) => return ResumeOutcome::SpawnFinished,
        Err(PrepFailure::Raced) => return ResumeOutcome::Retry,
    };
    let agent = req.agent.clone();
    match state.acp_supervisor.spawn_inner(req, reservation).await {
        Err(error) if error.is_registry_busy() => return ResumeOutcome::RegistryBusy,
        Err(SupervisorError::Acp(
            crate::acp::acp_client::AcpError::RetainedRuntimeUnavailable(refusal),
        )) => return target.unavailable(*refusal, Some(&originating_lease)),
        Err(e @ SupervisorError::CapacityFull { .. }) => {
            return ResumeOutcome::CapacityDeferred {
                message: e.to_string(),
                source_profile: target.source_profile,
                lifecycle_generation: target.lifecycle_generation,
            };
        }
        Err(SupervisorError::TeardownPending(_)) => return ResumeOutcome::Retry,
        // The supervisor already parked the session; a startup error would bury it.
        Err(SupervisorError::Acp(crate::acp::acp_client::AcpError::RateLimited(_))) | Ok(()) => {}
        Err(e) => report_spawn_failure(&state.session_service, &target, &agent, &e).await,
    }
    ResumeOutcome::SpawnFinished
}

pub(crate) async fn seed_in_flight_status(state: &AppState, id: &str) {
    crate::server::acp_events::seed_owned_acp_status(state, id).await;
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
        SupervisorError::AlreadyRunning(_)
            | SupervisorError::SpawnCancelled(_)
            | SupervisorError::RegistryBusy
            | SupervisorError::Acp(crate::acp::acp_client::AcpError::RegistryBusy)
    ) {
        return;
    }
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(refusal) = current.downcast_ref::<crate::session::initial_launch::Refused>() {
            if let Ok(state) = service.native_state() {
                crate::server::session_spawn::refuse_initial_launch(
                    &state,
                    &target.id,
                    &target.source_profile,
                    target.lifecycle_generation,
                    anyhow::anyhow!(refusal.to_string()),
                )
                .await;
            }
            return;
        }
        cause = current.source();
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
    cancellation: &CancellationToken,
    lease: &crate::acp::runner_lifecycle::Lease,
    approval: Option<&crate::session::initial_launch::ExactApproval>,
) -> Result<SpawnRequest, PrepFailure> {
    let prepared = build_spawn_request(service, target, origin, cancellation, approval).await;
    if prepared.is_err() {
        service.acp_supervisor.reap_failed_launch(lease).await;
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
    approval: Option<&crate::session::initial_launch::ExactApproval>,
) -> Result<SpawnRequest, PrepFailure> {
    let state = service.native_state().map_err(|_| PrepFailure::Raced)?;
    let exclusion =
        LaunchExclusion::acquire_cancellable(state.clone(), &target.id, false, cancelled)
            .await
            .ok_or(PrepFailure::Cancelled)?
            .map_err(|_| PrepFailure::Raced)?;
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
    let epoch = state.runtime.epoch().to_owned();
    let request_approval = approval.cloned();
    let prepared = tokio::task::spawn_blocking(move || {
        let mut instance = instance;
        if let Some(approval) = request_approval {
            approval.with_birth(&instance.id, |_| Ok(()))?;
            instance.clear_initial_plugins();
        } else {
            crate::server::session_spawn::bind_initial_plugins_for_launch(&mut instance, &epoch)?;
        }
        let agent = crate::server::session_spawn::spawn_defaults_agent(&instance).0;
        Ok::<_, anyhow::Error>((instance, agent))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let (instance, agent) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            drop(exclusion);
            crate::server::session_spawn::refuse_initial_launch(
                &state,
                &target.id,
                &target.source_profile,
                target.lifecycle_generation,
                error,
            )
            .await;
            return Err(PrepFailure::Reported);
        }
    };
    let config_path = instance.repo_config_path().to_path_buf();
    let tool = instance.tool.clone();
    let agent_command_override = command_override_for_spawn(&tool, &instance.command);
    let yolo_mode = instance.yolo_mode;
    let registry = crate::acp::AgentRegistry::with_snapshot(&instance.launch_plugins());
    let sandbox_continuation = if instance.is_sandboxed()
        && seed_history_replay
        && target.stored_acp_session_id.as_deref().is_some_and(|id| {
            instance.agent_session_id.as_deref() == Some(id)
                && instance.acp_transcript_cli_resumable(&registry, &agent)
        }) {
        crate::acp::supervisor::SandboxContinuation::ImportTerminal
    } else {
        crate::acp::supervisor::SandboxContinuation::Persisted
    };
    let (native, exclusion) = crate::server::session_store::NativeSessionStore::open_for_launch(
        state.clone(),
        &instance,
        exclusion,
    )
    .await
    .map_err(|_| PrepFailure::Raced)?;
    let account = super::launch_account(&instance);
    let ensured = crate::server::acp_sandbox::ensure_container_for_session(
        native.clone(),
        instance,
        exclusion,
    )
    .await;
    let approval_check = match approval {
        Some(approval) => approval.clone().with_birth(&target.id, |_| Ok(())),
        None => crate::session::initial_launch::check(
            &target.id,
            target.lifecycle_generation,
            Some(state.runtime.epoch()),
        ),
    };
    if let Err(error) = approval_check {
        drop(ensured);
        crate::server::session_spawn::refuse_initial_launch(
            &state,
            &target.id,
            &target.source_profile,
            target.lifecycle_generation,
            error,
        )
        .await;
        return Err(PrepFailure::Reported);
    }
    let (sandbox_info, _exclusion) = match ensured {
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

    Ok(SpawnRequest {
        launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
            establishment: None,
            store: native,
            generation: target.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
            native_scope: None,
        }),
        expected_lifecycle_generation: target.lifecycle_generation,
        session_id: target.id.clone(),
        agent,
        tool,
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
        sandbox_continuation,
        sandbox_info,
        workspace_info,
        source_profile: Some(target.source_profile.clone()),
        yolo_mode,
        acp_mode_id,
        agent_command_override,
        seed_history_replay,
        prior_conversation,
        claude_store_pin,
        proxy: None,
        account,
        minted_host_env: None,
    })
}

fn retained_attach_turn_probe(
    id: &str,
    result: Option<anyhow::Result<crate::acp::event_store::ControlKnowledge<bool>>>,
) -> Result<bool, SupervisorError> {
    match result {
        Some(Ok(knowledge)) => Ok(knowledge == Known(true)),
        Some(Err(error)) => {
            tracing::warn!(target: "acp.supervisor", session = %id, %error, "retained main-turn adoption query refused");
            match error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code)
            {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    // Nothing reached the runner. Use the existing bounded
                    // same-owner retry, not a sticky ownership refusal.
                    Err(crate::acp::acp_client::AcpError::AttachInterrupted.into())
                }
                _ => Err(SupervisorError::NativeStoreUnavailable),
            }
        }
        None => Err(SupervisorError::NativeStoreUnavailable),
    }
}

async fn attach_retained_target(
    service: &Arc<SessionService>,
    target: &ResumeTarget,
    reservation: ResumeReservation,
) -> Result<(), SupervisorError> {
    let sandbox = {
        let instances = service.instances.read().await;
        let row = instances
            .iter()
            .find(|row| {
                row.id == target.id
                    && is_resumable(row)
                    && row.source_profile == target.source_profile
                    && row.created_at == target.created_at
                    && row.lifecycle_generation == target.lifecycle_generation
            })
            .ok_or_else(|| SupervisorError::SpawnCancelled(target.id.clone()))?;
        let config_path = row.repo_config_path().to_path_buf();
        row.sandbox_info.clone().map(|info| (info, config_path))
    };
    // Attached workers resume their background tailers independently in
    // install_worker. Only an actual main turn owns a cached prompt completion.
    let probe = super::query_store(
        &service.acp_event_store,
        &target.id,
        "retained main-turn adoption",
        |store, id| store.has_in_flight_main_turn(id),
    )
    .await;
    let in_flight_turn = retained_attach_turn_probe(&target.id, probe)?;
    service
        .acp_supervisor
        .attach_inner(
            target.id.clone(),
            PathBuf::from(&target.project_path),
            vec![],
            in_flight_turn,
            sandbox,
            reservation,
        )
        .await
}

async fn probe_resume_record(
    id: &str,
) -> Result<Option<worker_registry::WorkerRecord>, SupervisorError> {
    // Match resume reservation's lock bound. A retained runner can still be
    // publishing its state; lock contention says nothing about its ownership.
    let unavailable = |refusal| {
        SupervisorError::Acp(
            crate::acp::acp_client::AcpError::RetainedRuntimeUnavailable(Box::new(refusal)),
        )
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let registry = worker_registry::registry_lock_until(id, deadline)
        .await
        .map_err(|error| {
            if error.is::<worker_registry::RegistryBusy>() {
                SupervisorError::RegistryBusy
            } else {
                unavailable(worker_registry::ControlAdmissionRefusal::unconfirmed(None))
            }
        })?;
    registry.control_admission().map_err(unavailable)
}

pub(crate) async fn ensure_rate_limit_worker(
    state: &Arc<AppState>,
    id: &str,
    authority: worker_registry::ResumeAuthority,
    retained_only: bool,
) -> Result<(), SupervisorError> {
    if !state.acp_supervisor.is_running(id).await {
        let target = resume_target_for_session(&state.session_service, id)
            .await
            .ok_or_else(|| SupervisorError::SpawnCancelled(id.to_owned()))?;
        let record = probe_resume_record(id).await?;
        if record
            .as_ref()
            .is_some_and(worker_registry::retained_process_may_be_alive)
        {
            if let Some(mut reservation) = state
                .acp_supervisor
                .begin_resume(id, ResumeKind::Attach, authority)
                .await?
            {
                reservation.expected_lifecycle_generation = Some(target.lifecycle_generation);
                let deadline = reservation.admission_deadline();
                timeout_at(
                    deadline,
                    attach_retained_target(&state.session_service, &target, reservation),
                )
                .await
                .map_err(|_| {
                    SupervisorError::Acp(crate::acp::acp_client::AcpError::AttachTimedOut)
                })??;
            }
        } else {
            if retained_only {
                return Err(SupervisorError::ControlStateUnavailable);
            }
            let origin = if authority == worker_registry::ResumeAuthority::Explicit {
                crate::server::sandbox_login::LaunchOrigin::Interactive
            } else {
                crate::server::sandbox_login::LaunchOrigin::Unattended
            };
            match trigger_resume_background(&state.session_service, id, authority, origin, None)
                .await?
            {
                ResumeTrigger::NotFound => {
                    return Err(SupervisorError::UnknownSession(id.to_owned()));
                }
                ResumeTrigger::Started | ResumeTrigger::AlreadyResuming => {}
            }
        }
    }
    state.acp_supervisor.wait_until_ready(id).await
}

async fn resume_target_for_session(service: &SessionService, id: &str) -> Option<ResumeTarget> {
    let instances = service.instances.read().await;
    instances
        .iter()
        .find(|i| i.id == id && is_resumable(i))
        .map(ResumeTarget::from_instance)
}

pub(crate) enum ResumeTrigger {
    /// A detached resume holds the lease, or an admitted Start was re-armed for the reconciler.
    Started,
    AlreadyResuming,
    NotFound,
}

/// Reserves retained attachment or a new launch for `id` in a detached task
/// that survives the originating request (#1748).
///
/// Nothing may hold `instance_lock` while awaiting worker readiness: the
/// detached spawn takes it in `build_spawn_request` (#3172, #3621).
pub(crate) async fn trigger_resume_background(
    service: &Arc<SessionService>,
    id: &str,
    authority: crate::process::worker_registry::ResumeAuthority,
    origin: LaunchOrigin,
    reservation: Option<crate::acp::supervisor::ResumeReservation>,
) -> Result<ResumeTrigger, SupervisorError> {
    trigger_resume_observing(service, id, authority, origin, reservation, None, None).await
}

/// A failed orphan probe is retryable only if reconciliation can select the same row.
async fn requeue_admitted_start(
    service: &SessionService,
    target: ResumeTarget,
    reservation: ResumeReservation,
) -> bool {
    let supervisor = service.acp_supervisor.clone();
    let journal = service.acp_event_store.clone();
    tokio::task::spawn_blocking(move || {
        // A failed append can spend a sequence without persisting it. If the frontiers
        // disagree, another conditional close cannot settle this turn yet.
        if journal
            .highest_seq(&target.id)
            .is_ok_and(|head| head != supervisor.latest_seq(&target.id))
        {
            return Ok(false);
        }
        let storage = crate::session::Storage::open_reference(&target.source_profile)?;
        let Some(_lifecycle) = storage.try_acquire_instance_lifecycle_lock(&target.id)? else {
            return Ok(false);
        };
        let eligible = storage.load_instances_complete()?.into_iter().any(|row| {
            row.id == target.id
                && row.created_at == target.created_at
                && row.lifecycle_generation == target.lifecycle_generation
                && row.acp_session_id == target.stored_acp_session_id
                && row.status != crate::session::Status::Stopped
                && is_resumable(&row)
                && row.require_resolved_acp_selection().is_ok()
        });
        Ok::<_, anyhow::Error>(eligible && supervisor.requeue_unborn_resume(reservation))
    })
    .await
    .is_ok_and(|result| matches!(result, Ok(true)))
}

/// [`trigger_resume_background`] admitting against a stop intent the caller already
/// observed (`Some`), so a newer stop is refused instead of cleared.
pub(crate) async fn trigger_resume_observing(
    service: &Arc<SessionService>,
    id: &str,
    authority: crate::process::worker_registry::ResumeAuthority,
    origin: LaunchOrigin,
    reservation: Option<crate::acp::supervisor::ResumeReservation>,
    observed_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
    stop_refused: Option<tokio::sync::oneshot::Sender<SupervisorError>>,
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
    // A broken journal differs from readable but unqualified history.
    let Some(Ok(_)) = query_flushed(
        &service.acp_supervisor,
        &service.acp_event_store,
        id,
        "open turn",
        |s, id| s.has_open_turn(id),
    )
    .await
    else {
        return Err(SupervisorError::EventStoreUnavailable(id.to_string()));
    };
    let has_stored_id = service
        .instances
        .read()
        .await
        .iter()
        .any(|i| i.id == id && i.acp_session_id.is_some());
    // Lifecycle Start hands us its reservation without a readiness/error waiter. Prompt wake
    // can also carry a reservation, but already waits for readiness and receives late errors.
    let admitted_start = authority == worker_registry::ResumeAuthority::Explicit
        && stop_refused.is_none()
        && reservation
            .as_ref()
            .is_some_and(|reservation| !reservation.lease().is_borrowed_attach());
    let mut reservation = match reservation {
        Some(reservation) => {
            service
                .acp_supervisor
                .validate_reserved_resume(reservation.lease())?;
            reservation
        }
        None => {
            let record = probe_resume_record(id).await?;
            let kind = if record
                .as_ref()
                .is_some_and(worker_registry::retained_process_may_be_alive)
            {
                ResumeKind::Attach
            } else {
                spawn_kind(has_stored_id)
            };
            match service
                .acp_supervisor
                .begin_resume_observing(id, kind, authority, observed_stop)
                .await?
            {
                Some(reservation) => reservation,
                None => return Ok(ResumeTrigger::AlreadyResuming),
            }
        }
    };
    let Some(target) = resume_target_for_session(service, id).await else {
        return Ok(ResumeTrigger::NotFound);
    };
    let generation = reservation
        .expected_lifecycle_generation
        .get_or_insert(target.lifecycle_generation);
    if admitted_start && *generation != target.lifecycle_generation {
        return Err(SupervisorError::Superseded(id.to_owned()));
    }
    let (orphan_done, orphan_result) = if admitted_start {
        let (reply, result) = tokio::sync::oneshot::channel();
        (Some(reply), Some(result))
    } else {
        (None, None)
    };
    let service = Arc::clone(service);
    crate::task_util::spawn_supervised(
        "acp.prompt_wake_resume",
        crate::task_util::PanicPolicy::Log,
        async move {
            if reservation.lease().is_borrowed_attach() {
                let deadline = reservation.admission_deadline();
                let attached = timeout_at(
                    deadline,
                    attach_retained_target(&service, &target, reservation),
                )
                .await
                .map_err(|_| SupervisorError::Acp(crate::acp::acp_client::AcpError::AttachTimedOut))
                .and_then(|result| result);
                match attached {
                    Err(error @ SupervisorError::StopSuperseded(_)) => {
                        if let Some(reply) = stop_refused {
                            _ = reply.send(error);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(target: "acp.supervisor", session = %target.id, %error,
                            "explicit input could not attach the retained actor; preserving its owner");
                    }
                    Ok(()) => {}
                }
                return;
            }
            if let Err(error) =
                close_orphaned_turn(&service, reservation.lease(), AdoptDecision::FreshSpawn).await
            {
                tracing::debug!(target: "acp.supervisor", session = %target.id, %error,
                    "reserved resume did not settle the prior turn");
                if let Some(reply) = orphan_done {
                    // A prepared explicit choice cannot be picked by unattended reconciliation.
                    // Return the probe error to Start instead of replacing that choice or losing it.
                    let requeued = if reservation.initial_approval.is_none()
                        && matches!(error, SupervisorError::EventStoreUnavailable(_))
                        && target.selection == ResumeSelection::Resolved
                    {
                        requeue_admitted_start(&service, target, reservation).await
                    } else {
                        drop(reservation);
                        false
                    };
                    _ = reply.send(if requeued { Ok(()) } else { Err(error) });
                } else if let Some(reply) = stop_refused {
                    _ = reply.send(error);
                }
                return;
            }
            if let Some(reply) = orphan_done {
                _ = reply.send(Ok(()));
            }
            let req = match prepare_launch(
                &service,
                &target,
                origin,
                reservation.cancellation(),
                reservation.lease(),
                reservation.initial_approval.as_ref(),
            )
            .await
            {
                Ok(req) => req,
                Err(reason) => {
                    tracing::debug!(target: "acp.supervisor", session = %target.id, ?reason,
                        "reserved resume ended during launch preparation");
                    return;
                }
            };
            let agent = req.agent.clone();
            match service.acp_supervisor.spawn_inner(req, reservation).await {
                // The supervisor already parked the session; a startup error would bury it,
                // and a prompt into a live limit lands here by design now that one can wake a
                // parked session. Same exemption `resume_one` makes.
                Err(SupervisorError::Acp(crate::acp::acp_client::AcpError::RateLimited(_)))
                | Ok(()) => {}
                Err(error @ SupervisorError::StopSuperseded(_)) => {
                    if let Some(reply) = stop_refused {
                        _ = reply.send(error);
                    }
                }
                Err(error) => {
                    tracing::debug!(target: "acp.supervisor", session = %target.id, %error,
                        "reserved resume did not install a worker");
                    report_spawn_failure(&service, &target, &agent, &error).await;
                }
            }
        },
    );
    if let Some(orphan_result) = orphan_result {
        orphan_result
            .await
            .map_err(|_| SupervisorError::ControlStateUnavailable)??;
    }
    Ok(ResumeTrigger::Started)
}

/// Mark adopted, build-stale workers for respawn before retiring them once their turn drains.
pub(super) async fn respawn_drained_stale_workers(state: &Arc<AppState>) {
    for id in state.acp_supervisor.respawn_pending_ids() {
        let record = match worker_registry::try_registry_lock(&id) {
            Ok(Some(registry)) => match registry.record() {
                Ok(Some(record)) if !worker_registry::is_build_current(&record) => record,
                Ok(_) => {
                    // There is no stale runner to retire. Leave any durable restart marker alone.
                    state.acp_supervisor.clear_respawn_pending(&id);
                    continue;
                }
                Err(error) => {
                    tracing::warn!(target: "acp.supervisor", session = %id, %error,
                        "stale worker owner unreadable; retaining the restart mark");
                    continue;
                }
            },
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(target: "acp.supervisor", session = %id, %error,
                    "stale worker registry unavailable; retaining the restart mark");
                continue;
            }
        };
        let supervisor = &state.acp_supervisor;
        let Some(lease) = supervisor.running_lease(&id) else {
            continue;
        };
        let admissions = lease.admissions();
        let activity = supervisor.settled_seq(&id);
        let Some(started_ms) = i64::try_from(record.started_at)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1000))
        else {
            continue;
        };
        let drained = super::try_query_flushed(
            state,
            &id,
            "draining stale worker live work",
            move |store, id| {
                matches!(store.holds_live_work(id), Ok(Known(false)))
                    && matches!(store.rate_limit_park(id), Ok(Known(None)))
                    && !store.has_open_tool_call_in_epoch(id)
                    && store.try_has_unresolved_background_tasks(id) == Some(false)
                    && store.awaits_background_wake(id, started_ms) == Some(false)
                    && store.unresolved_approval_nonces(id).is_empty()
                    && store.unresolved_elicitation_nonces(id).is_empty()
            },
        )
        .await;
        if drained != Some(true) {
            continue;
        }
        let observed = crate::acp::supervisor::Observed {
            lease: &lease,
            admissions,
            latest_seq: activity,
        };
        let stale = crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record);
        if let Err(error) = supervisor.shutdown_stale_build(&id, observed, stale).await {
            tracing::debug!(target: "acp.supervisor", session = %id, %error,
                "stale worker retirement not admitted; keeping the restart request");
            continue;
        }
        supervisor.request_respawn(&id);
        supervisor.clear_respawn_pending(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::test_state;
    use super::*;
    use std::time::Duration;

    type OrphanProbeGate = (
        String,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );
    static ORPHAN_PROBE_GATE: std::sync::Mutex<Option<OrphanProbeGate>> =
        std::sync::Mutex::new(None);

    pub(super) async fn pause_before_orphan_probe(id: &str) {
        let gate = {
            let mut slot = ORPHAN_PROBE_GATE.lock().unwrap();
            if slot.as_ref().is_some_and(|(target, _, _)| target == id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, entered, release)) = gate {
            _ = entered.send(());
            _ = release.await;
        }
    }

    /// A legacy turn end cannot settle a Retry without a current native owner.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_seed_without_owned_evidence_leaves_retry_starting() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("seed", "/tmp/aoe-5921-seed");
        inst.runtime = crate::session::View::Structured;
        inst.status = crate::session::Status::Error;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let stopped = || crate::acp::Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        let metadata = crate::acp::event_sender::EventMetadata::history();
        state
            .acp_event_store
            .record(&id, 1, &stopped(), &metadata)
            .unwrap();
        state.acp_supervisor.hydrate_seqs([(id.clone(), 1)]);
        crate::server::acp_events::RetryStartingGuard::begin(
            &state,
            &id,
            crate::server::acp_events::RetryOrigin::Error,
            0,
        )
        .await
        .expect("an Error row starts")
        .disarm();
        state
            .acp_event_store
            .record(&id, 2, &stopped(), &metadata)
            .unwrap();
        seed_in_flight_status(&state, &id).await;
        assert_eq!(
            state.instances.read().await[0].status,
            crate::session::Status::Starting
        );
        assert!(state.retry_starting.lock().unwrap().contains_key(&id));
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
        row.runtime = crate::session::View::Structured;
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
        moved.runtime = crate::session::View::Structured;
        moved.acp_effort = Some("high".to_string());
        let mut unpinned = Instance::new("unpinned", "/tmp/aoe-effort-respawn");
        unpinned.id = "sess-unpinned".to_string();
        unpinned.source_profile = "default".into();
        unpinned.runtime = crate::session::View::Structured;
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
            inst.runtime = crate::session::View::Structured;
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
        ws.runtime = crate::session::View::Structured;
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
        instance.runtime = crate::session::View::Structured;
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

    #[tokio::test]
    #[serial_test::serial]
    async fn admitted_start_reports_an_unreadable_open_turn_before_detaching() {
        let (_home, state, _project) = test_state("start-open-turn");
        let id = "start-open-turn";
        let supervisor = &state.acp_supervisor;
        let authority = worker_registry::ResumeAuthority::Explicit;
        let reservation = supervisor
            .reserve_spawn(id, ResumeKind::SpawnFirst, authority)
            .await
            .unwrap();
        state
            .acp_event_store
            .test_conn()
            .execute_batch("ALTER TABLE acp_events RENAME TO unavailable_events")
            .unwrap();

        let result = trigger_resume_background(
            &state.session_service,
            id,
            authority,
            LaunchOrigin::Interactive,
            Some(reservation),
        )
        .await;
        assert!(
            matches!(result, Err(SupervisorError::EventStoreUnavailable(session)) if session == id)
        );
        assert!(supervisor.current_lease(id).is_none());
        assert!(supervisor.take_respawn_requests().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn admitted_start_orphan_failure_retries_only_the_current_automatic_target() {
        use super::super::test_fixtures::Tick;
        use crate::acp::event_sender::{EventMetadata, EventScope};
        use crate::acp::supervisor::test_support::{
            attested_test_identity, request_attested_test_stop,
        };
        use crate::acp::Event;
        use crate::server::test_support as fixtures;
        use crate::session::{Status, Storage, View};

        for case in ["retry", "stop", "superseded", "explicit-only", "write"] {
            let _home = crate::session::test_support::isolate_app_dir();
            let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new("orphan close", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.agent_name = Some("claude".into());
            row.runtime = View::Structured;
            row.status = Status::Idle;
            row.acp_session_id = Some("retained-orphan-sid".into());
            fixtures::select_retained_for_test(&mut row);
            let storage = Storage::new_unwatched(&row.source_profile).unwrap();
            let establishment = (case == "explicit-only").then(|| {
                let attempt = row.arm_acp_establishment(&storage, None).unwrap();
                assert!(row.require_resolved_acp_selection().is_err());
                Arc::new(attempt)
            });
            let (started, mut launched) = tokio::sync::mpsc::unbounded_channel();
            let state = fixtures::build_test_app_state_with_launcher(
                vec![row.clone()],
                Arc::new(move |config, _| {
                    started.send(config.stored_acp_session_id).unwrap();
                    Box::pin(async {
                        Err(crate::acp::acp_client::AcpError::Spawn(
                            "after orphan close".into(),
                        ))
                    })
                }),
            );
            fixtures::seed_native_rows_for_test(&state).await;
            let id = &row.id;
            let store = &state.acp_event_store;
            let supervisor = &state.acp_supervisor;
            let metadata = EventMetadata {
                scope: EventScope::LegacyUnqualified,
                ..EventMetadata::history()
            };
            store
                .record(
                    id,
                    2,
                    &crate::acp::state::test_support::prompt("orphan"),
                    &metadata,
                )
                .unwrap();
            supervisor.hydrate_seqs([(id.clone(), 2)]);
            assert_ne!(store.has_open_turn(id).unwrap(), Known(false));
            let authority = worker_registry::ResumeAuthority::Explicit;
            let mut reservation = supervisor
                .reserve_spawn(id, ResumeKind::Spawn, authority)
                .await
                .unwrap();
            reservation.expected_lifecycle_generation = Some(row.lifecycle_generation);
            reservation.establishment = establishment;
            supervisor.note_explicit_retry(id);
            let mut tick = Tick::default();
            tick.run(&state).await;
            assert!(tick.attempted.contains(id));
            assert!(supervisor.take_explicit_retries().is_empty());
            let epoch = reservation.lease().epoch();
            let (entered, reached_probe) = tokio::sync::oneshot::channel();
            let (release, resume_probe) = tokio::sync::oneshot::channel();
            *ORPHAN_PROBE_GATE.lock().unwrap() = Some((id.clone(), entered, resume_probe));
            let service = state.session_service.clone();
            let session_id = id.clone();
            let start = tokio::spawn(async move {
                trigger_resume_background(
                    &service,
                    &session_id,
                    authority,
                    LaunchOrigin::Interactive,
                    Some(reservation),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), reached_probe)
                .await
                .expect("Start passed the open-turn preflight")
                .unwrap();

            if case == "stop" {
                request_attested_test_stop(id, attested_test_identity(4345, epoch));
            } else if case == "superseded" {
                // A peer changed the stored generation before this Daemon's cache caught up.
                storage
                    .update(|rows, _| {
                        rows[0].lifecycle_generation += 1;
                        Ok(())
                    })
                    .unwrap();
            }
            if case == "write" {
                store.test_set_writes_failing(true);
            } else {
                store
                    .test_conn()
                    .execute_batch("ALTER TABLE acp_events RENAME TO unavailable_events")
                    .unwrap();
            }
            release.send(()).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), start)
                .await
                .expect("the orphan probe settled Start")
                .unwrap();
            assert!(supervisor.current_lease(id).is_none(), "{case}");
            assert!(launched.try_recv().is_err(), "{case}");
            if case == "write" {
                assert!(supervisor.latest_seq(id) > store.highest_seq(id).unwrap());
                store.test_set_writes_failing(false);
            } else {
                store
                    .test_conn()
                    .execute_batch("ALTER TABLE unavailable_events RENAME TO acp_events")
                    .unwrap();
            }
            if case == "retry" {
                assert!(matches!(result, Ok(ResumeTrigger::Started)));
                tick.run(&state).await;
                assert_eq!(launched.try_recv().unwrap(), row.acp_session_id);
                assert!(store.replay_from(id, 0).unwrap().iter().any(|entry| {
                    matches!(entry.event.as_ref(), Event::Stopped { reason, .. }
                        if reason == "orphaned_at_restart")
                }));
            } else {
                assert!(
                    matches!(result, Err(SupervisorError::EventStoreUnavailable(_))),
                    "{case}"
                );
                assert!(supervisor.take_respawn_requests().is_empty(), "{case}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn legacy_orphan_closes_before_automatic_and_prompt_wake_load_the_same_conversation() {
        use crate::acp::{
            event_sender::{EventMetadata, EventScope},
            event_store::ControlKnowledge::Indeterminate,
            Event,
        };
        use crate::session::Status;
        for (explicit, status) in [
            (false, Status::Running),
            (true, Status::Running),
            (false, Status::Error),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new("legacy orphan", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.agent_name = Some("claude".into());
            row.runtime = crate::session::View::Structured;
            row.status = status;
            row.acp_session_id = Some("retained-v87-sid".into());
            crate::server::test_support::select_retained_for_test(&mut row);
            let (started, mut launched) = tokio::sync::mpsc::unbounded_channel();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                Arc::new(move |config, _| {
                    let started = started.clone();
                    Box::pin(async move {
                        started.send(config.stored_acp_session_id).unwrap();
                        Err(crate::acp::acp_client::AcpError::Spawn(
                            "stop at the launch boundary".into(),
                        ))
                    })
                }),
            );
            crate::server::test_support::seed_native_rows_for_test(&state).await;
            let store = &state.acp_event_store;
            let metadata = EventMetadata {
                scope: EventScope::LegacyUnqualified,
                ..EventMetadata::history()
            };
            // A retained tail without its original prefix cannot prove whether the turn ended.
            for (seq, event) in [
                (2, crate::acp::state::test_support::prompt("old input")),
                (3, crate::acp::Event::ThinkingStarted),
            ] {
                store.record(&row.id, seq, &event, &metadata).unwrap();
            }
            state.acp_supervisor.hydrate_seqs([(row.id.clone(), 3)]);
            assert_eq!(store.has_open_turn(&row.id).unwrap(), Indeterminate);
            if explicit {
                assert!(matches!(
                    trigger_resume_background(
                        &state.session_service,
                        &row.id,
                        worker_registry::ResumeAuthority::Explicit,
                        LaunchOrigin::Interactive,
                        None,
                    )
                    .await
                    .unwrap(),
                    ResumeTrigger::Started
                ));
            } else {
                let target = ResumeTarget::from_instance(&row);
                assert!(matches!(
                    resume_one(state.clone(), target).await,
                    ResumeOutcome::SpawnFinished
                ));
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), launched.recv())
                    .await
                    .unwrap(),
                Some(row.acp_session_id)
            );
            let history = store.replay_from(&row.id, 0).unwrap();
            assert!(
                matches!(history[2].event.as_ref(), Event::Stopped { reason, .. } if reason == "orphaned_at_restart")
            );
            assert_eq!(
                history
                    .iter()
                    .filter(|row| matches!(row.event.as_ref(), Event::UserPromptSent { .. }))
                    .count(),
                1
            );
            assert_eq!(store.has_open_turn(&row.id).unwrap(), Known(false));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn only_attested_idle_v5_retires_before_loading_the_retained_sid() {
        use super::super::test_fixtures::Tick;
        use crate::acp::event_sender::{EventMetadata, EventScope};
        use tokio::io::AsyncBufReadExt as _;
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            crate::test_require::skip_or_fail("python3 not available");
            return;
        }

        for (case, hello) in [
            ("idle", "matching"),
            ("busy", "matching"),
            ("approval", "matching"),
            ("never-prompted", "matching"),
            ("foreign", "different"),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new(case, project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.agent_name = Some("claude".into());
            row.runtime = crate::session::View::Structured;
            row.status = crate::session::Status::Idle;
            row.acp_session_id = Some("v87-retained".into());
            crate::server::test_support::select_retained_for_test(&mut row);
            let socket = worker_registry::socket_path_for(&row.id).unwrap();
            let control = crate::process::worker::control_socket_sibling(&socket);
            let attached = project.path().join("received-attach");
            let mut old = tokio::process::Command::new("python3")
                .arg("-u")
                .arg("-c")
                .arg(r#"
import json, socket, struct, sys
listener = socket.socket(socket.AF_UNIX)
listener.bind(sys.argv[1])
listener.listen()
print("ready", flush=True)
payload = json.dumps(dict(kind="hello", control_protocol_version=5, session_id=sys.argv[2])).encode()
while True:
    peer, _ = listener.accept()
    with peer:
        try:
            peer.sendall(struct.pack("!I", len(payload)) + payload)
            if peer.recv(1):
                open(sys.argv[3], "w").close()
        except (BrokenPipeError, ConnectionResetError):
            pass
"#)
                .arg(control)
                .arg(if hello == "matching" { &row.id } else { hello })
                .arg(&attached)
                .stdout(std::process::Stdio::piped())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut ready = tokio::io::BufReader::new(old.stdout.take().unwrap()).lines();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), ready.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .as_deref(),
                Some("ready")
            );
            let mut record = worker_registry::WorkerRecord::new(
                row.id.clone(),
                old.id().unwrap(),
                socket,
                "fixture".into(),
                "claude".into(),
                project.path().into(),
                None,
                Vec::new(),
                Vec::new(),
                row.acp_session_id.clone(),
                Some("default".into()),
            )
            .with_generation(87);
            record.control_protocol_version = None;
            worker_registry::save(&record).unwrap();
            let (started, mut launched) = tokio::sync::mpsc::unbounded_channel();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                Arc::new(move |config, session| {
                    let started = started.clone();
                    Box::pin(async move {
                        assert!(worker_registry::load_strict(&session.0).unwrap().is_none());
                        started.send(config.stored_acp_session_id).unwrap();
                        Err(crate::acp::acp_client::AcpError::Spawn(
                            "stop at the launch boundary".into(),
                        ))
                    })
                }),
            );
            crate::server::test_support::seed_native_rows_for_test(&state).await;
            let metadata = EventMetadata {
                scope: EventScope::LegacyUnqualified,
                ..EventMetadata::history()
            };
            let store = &state.acp_event_store;
            let mut head = 0;
            let mut append = |event| {
                head += 1;
                store.record(&row.id, head, &event, &metadata).unwrap();
            };
            if case == "approval" {
                append(crate::acp::Event::ApprovalRequested {
                    approval: crate::acp::permissions::build_approval(
                        crate::acp::state::ToolCall {
                            prompt: None,
                            id: "legacy-tool".into(),
                            name: "Read".into(),
                            kind: "read".into(),
                            args_preview: "{}".into(),
                            started_at: crate::time::Timestamp::now(),
                            parent_tool_call_id: None,
                            memory_recall: None,
                            tool_presentation: None,
                            diffs: Vec::new(),
                        },
                        vec![],
                    ),
                });
            }
            if case != "never-prompted" {
                append(crate::acp::state::test_support::stopped("end_turn"));
            }
            if case == "busy" {
                append(crate::acp::state::test_support::chunk("still working"));
            }
            state.acp_supervisor.hydrate_seqs([(row.id.clone(), head)]);
            let mut tick = Tick::default();
            tick.run(&state).await;

            if case == "idle" {
                assert!(!tick.resume_deferred.contains_key(&row.id));
                let loaded_sid = launched.try_recv().unwrap_or_else(|error| {
                    let events = store.replay_from(&row.id, 0).unwrap();
                    let events: Vec<_> = events.iter().map(|entry| entry.event.as_ref()).collect();
                    panic!("replacement never reached the launcher: {error}: {events:?}");
                });
                assert_eq!(loaded_sid, row.acp_session_id);
                tokio::time::timeout(Duration::from_secs(5), old.wait())
                    .await
                    .unwrap()
                    .unwrap();
            } else {
                assert!(tick.resume_deferred.contains_key(&row.id));
                assert!(old.try_wait().unwrap().is_none());
                assert!(launched.try_recv().is_err());
                old.kill().await.unwrap();
            }
            assert!(!attached.exists(), "attestation must not send Attach");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn wake_closes_the_attested_dead_owners_prompt_or_autonomous_turn() {
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::server::managed::with_managed;
        for agent_initiated in [false, true] {
            with_managed(|scope| Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(scope, "orphaned-real-turn", "claude", None).await;
                if agent_initiated {
                let run_id = uuid::Uuid::new_v4();
                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                    "params":{"version":1,"sessionId":live.sid,"runId":run_id,"source":"irc"}})).await;
                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"woken"}}
                }})).await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if matches!(live.client.next_event().await, Some(crate::acp::Event::AgentMessageChunk { text, .. }) if text == "woken") { break; }
                    }
                }).await.expect("the actual Native's autonomous turn reaches its durable projection");
                assert_eq!(live.state.acp_event_store.has_open_turn(live.id()).unwrap(), Known(true));
                } else {
                    let _request = live.start_prompt("keep going").await;
                }
                let id = live.id().to_owned();
                let owner = live.state.acp_supervisor.current_native_availability(&id)
                    .await.unwrap().owner.unwrap();
                let paused = live.client.pause_drain().await;
                live.client.prepare_retirement_checkpoint().await.unwrap();
                let guard = crate::process::test_support::RunnerProcessGuard::capture(owner.pid, owner.birth_fingerprint).unwrap();
                guard.kill().expect("retire only this fixture's captured private Native owner");
                tokio::time::timeout(Duration::from_secs(10), async {
                    while guard.executing().unwrap() { tokio::task::yield_now().await; }
                }).await.expect("the original captured owner is conclusively dead");
                let (retired, ()) = tokio::join!(live.client.retire_connection(), async {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while live.state.acp_supervisor.is_running(&id).await {
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("retirement takes custody before releasing the old drain");
                    drop(paused);
                });
                retired.expect("settle the exact dead owner without ending its orphaned turn");
                tokio::time::timeout(Duration::from_secs(10), async {
                    while live.client.next_event().await.is_some() {}
                }).await.expect("the old SDK and its ordered drain have actually retired");
                assert_eq!(live.state.acp_event_store.has_open_turn(&id).unwrap(), Known(true));
                let trigger = trigger_resume_background(&live.state.session_service, &id,
                    crate::process::worker_registry::ResumeAuthority::Explicit, crate::server::sandbox_login::LaunchOrigin::Interactive, None).await.unwrap();
                assert!(matches!(trigger, ResumeTrigger::Started));
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let closed = live.state.acp_event_store.replay_from(&id, 0).unwrap()
                            .iter().any(|stored| matches!(stored.event.as_ref(),
                                crate::acp::Event::Stopped { reason, .. } if reason == "orphaned_at_restart"));
                        if closed { break; }
                        tokio::task::yield_now().await;
                    }
                }).await.expect("wake settles the original orphan");
                assert_eq!(live.state.acp_event_store.has_open_turn(&id).unwrap(), Known(false));
            })).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn prompt_wake_defers_while_the_open_turn_is_unknown() {
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::server::managed::with_managed;
        with_managed(|scope| Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(scope, "unknown-orphaned-real-turn", "claude", None).await;
                let run_id = uuid::Uuid::new_v4();
                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                    "params":{"version":1,"sessionId":live.sid,"runId":run_id,"source":"irc"}})).await;
                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"woken"}}
                }})).await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if matches!(live.client.next_event().await, Some(crate::acp::Event::AgentMessageChunk { text, .. }) if text == "woken") { break; }
                    }
                }).await.expect("the actual Native's autonomous turn reaches its durable projection");
                assert_eq!(live.state.acp_event_store.has_open_turn(live.id()).unwrap(), Known(true),
                    "the original's real lifecycle, not content, establishes the open precondition");
                let id = live.id().to_owned();
                let owner = live.state.acp_supervisor.current_native_availability(&id)
                    .await.unwrap().owner.unwrap();
                let paused = live.client.pause_drain().await;
                live.client.prepare_retirement_checkpoint().await.unwrap();
                let guard = crate::process::test_support::RunnerProcessGuard::capture(owner.pid, owner.birth_fingerprint).unwrap();
                guard.kill().expect("retire only this fixture's captured private Native owner");
                tokio::time::timeout(Duration::from_secs(10), async {
                    while guard.executing().unwrap() { tokio::task::yield_now().await; }
                }).await.expect("the original captured owner is conclusively dead");
                let (retired, ()) = tokio::join!(live.client.retire_connection(), async {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while live.state.acp_supervisor.is_running(&id).await {
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("retirement takes custody before releasing the old drain");
                    drop(paused);
                });
                retired.expect("settle the exact dead owner without ending its orphaned turn");
                tokio::time::timeout(Duration::from_secs(10), async {
                    while live.client.next_event().await.is_some() {}
                }).await.expect("the old SDK and its ordered drain have actually retired");
                assert_eq!(live.state.acp_event_store.has_open_turn(&id).unwrap(), Known(true));
                let authority = crate::process::worker_registry::ResumeAuthority::Explicit;
                live.state.acp_event_store.test_set_unavailable(true);
                let deferred = trigger_resume_background(&live.state.session_service, &id, authority, crate::server::sandbox_login::LaunchOrigin::Interactive, None).await;
                assert!(matches!(deferred, Err(SupervisorError::EventStoreUnavailable(_))));
                assert!(!live.state.acp_supervisor.is_running(&id).await, "nothing spawned");
                live.state.acp_event_store.test_set_unavailable(false);
                let trigger = trigger_resume_background(&live.state.session_service, &id, authority, crate::server::sandbox_login::LaunchOrigin::Interactive, None).await.unwrap();
                assert!(matches!(trigger, ResumeTrigger::Started));
                tokio::time::timeout(Duration::from_secs(10), async {
                    while live.state.acp_event_store.has_open_turn(&id).unwrap() != Known(false) {
                        tokio::task::yield_now().await;
                    }
                }).await.expect("recovery closes the actual orphan rather than losing its history");
        })).await;
    }

    /// A session that left the live set after the snapshot is never spawned.
    #[tokio::test]
    #[serial_test::serial]
    async fn resume_one_rechecks_eligibility_under_the_lease() {
        let id = "s-archived-late";
        let (_home, state, _project) = test_state(id);
        let target = ResumeTarget::from_instance(&state.instances.read().await[0]);
        state.instances.write().await[0].archive();

        let outcome = resume_one(Arc::clone(&state), target).await;
        assert!(matches!(outcome, ResumeOutcome::Retry));
        assert_eq!(
            state.acp_supervisor.worker_state(id).await,
            crate::daemon::AcpWorkerState::Absent
        );
        assert!(state
            .acp_event_store
            .replay_from(id, 0)
            .expect("read retained events")
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_drained_stale_host_worker_requires_both_save_evidence_and_sandbox_policy() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "stale-required",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let turn = live.start_prompt("drain the original turn").await;
                live.finish_prompt(&turn, None).await;
                assert_eq!(
                    state.acp_event_store.holds_live_work(&id).unwrap(),
                    Known(false)
                );

                let owner = live.client.actual().connected_runner().unwrap();
                // The terminal event can reach the drain while the runner still
                // holds the registry lock for its end-of-turn update.
                let current = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        match worker_registry::load_strict(&id) {
                            Ok(record) => break record.expect("the live runner has a worker record"),
                            Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                                tracing::debug!(session = %id, %error, "retrying the stale worker fixture's registry read");
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                            Err(error) => panic!("read the live worker record: {error:#}"),
                        }
                    }
                })
                .await
                .expect("RegistryBusy persisted while reading the drained worker record");
                assert!(owner.owns_record(&current));
                let mut stale = current.clone();
                stale.build_version = format!("{}-stale", current.build_version);
                worker_registry::save(&stale).unwrap();
                state.acp_supervisor.mark_build_respawn_pending(&id);

                respawn_drained_stale_workers(&state).await;
                assert_eq!(state.acp_supervisor.respawn_pending_ids(), [id.as_str()]);
                assert_eq!(state.acp_supervisor.running_identity(&id), Some(owner));
                assert_eq!(worker_registry::peek_restart_marker(&id), None);

                live.save_claude_transcript();
                crate::session::update_config(|config| config.sandbox.required = true).unwrap();

                respawn_drained_stale_workers(&state).await;
                assert_eq!(state.acp_supervisor.respawn_pending_ids(), [id.as_str()]);
                assert_eq!(worker_registry::peek_restart_marker(&id), None);
                let next = live
                    .start_prompt("the original runner remains usable")
                    .await;
                assert_eq!(next["params"]["sessionId"], live.sid);
                live.finish_prompt(&next, None).await;

                worker_registry::save(&current).unwrap();
                respawn_drained_stale_workers(&state).await;
                assert!(state.acp_supervisor.respawn_pending_ids().is_empty());
                assert_eq!(state.acp_supervisor.running_identity(&id), Some(owner));
                assert_eq!(worker_registry::peek_restart_marker(&id), None);
            })
        })
        .await;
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
                state
                    .acp_event_store
                    .record(
                        id,
                        1,
                        &event,
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }

            requeue_interrupted_monitor(&state, id).await;

            let synthesized = state.instances.read().await[0]
                .pending_initial_turn
                .as_ref()
                .map(|t| t.synthesized);
            assert_eq!(synthesized, armed.then_some(true), "armed={armed}");
        }
    }

    #[test]
    fn retained_attach_turn_probe_distinguishes_contention_from_unreadable_history() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("turns.db");
        let locker = rusqlite::Connection::open(&db).unwrap();
        locker
            .execute_batch("CREATE TABLE turns (open INTEGER); INSERT INTO turns VALUES (1);")
            .unwrap();
        let reader = rusqlite::Connection::open(&db).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let probe = || {
            reader
                .query_row("SELECT open FROM turns", [], |row| row.get::<_, bool>(0))
                .map(Known)
                .map_err(anyhow::Error::from)
        };

        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(matches!(
            retained_attach_turn_probe("session", Some(probe())),
            Err(SupervisorError::Acp(
                crate::acp::acp_client::AcpError::AttachInterrupted
            ))
        ));
        locker.execute_batch("ROLLBACK").unwrap();
        assert!(retained_attach_turn_probe("session", Some(probe())).unwrap());

        locker.execute_batch("DROP TABLE turns").unwrap();
        assert!(matches!(
            retained_attach_turn_probe("session", Some(probe())),
            Err(SupervisorError::NativeStoreUnavailable)
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_attach_retries_the_original_until_success_or_exhaustion() {
        for exhaust in [false, true] {
            retained_attach_timeouts_preserve_original_turn(exhaust).await;
        }
    }

    async fn retained_attach_timeouts_preserve_original_turn(exhaust: bool) {
        use super::super::{test_fixtures::Tick, DeferredResume, RETAINED_ATTACH_ATTEMPTS};
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::acp::state::NativeSubjectEvent;
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        struct SuspendedOwnedRunner(crate::process::test_support::RunnerProcessGuard);
        impl Drop for SuspendedOwnedRunner {
            fn drop(&mut self) {
                self.0.resume().expect("resume original captured runner");
            }
        }
        with_managed(move |scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "reconciler-attach-timeout",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let pending = live.start_prompt("original turn remains busy").await;
                let original = live
                    .state
                    .acp_supervisor
                    .current_native_availability(&id)
                    .await
                    .unwrap();
                let owner = original.owner.unwrap();
                let record = worker_registry::load(&id).unwrap().unwrap();
                let expected_refusal = worker_registry::ControlAdmissionRefusal::from_record(
                    &record,
                    worker_registry::ControlRefusalReason::OwnershipUnconfirmed,
                );
                let methods = live.native.requests();
                live.client = scope
                    .reconcile_after(live.client, |state, id| async move {
                        let guard = crate::process::test_support::RunnerProcessGuard::capture(
                            owner.pid,
                            owner.birth_fingerprint,
                        )
                        .unwrap();
                        // Do not suspend the runner while it holds the registry lock:
                        // these ticks must reach the socket, not defer on registry contention.
                        let registry = worker_registry::registry_lock_until(
                            &id,
                            tokio::time::Instant::now() + Duration::from_secs(10),
                        )
                        .await
                        .expect("acquire the fixture's registry lock before suspension");
                        guard
                            .suspend()
                            .expect("suspend only the original captured runner");
                        let paused = SuspendedOwnedRunner(guard);
                        drop(registry);
                        let mut tick = Tick::default();
                        tokio::time::timeout(Duration::from_secs(10), tick.run(&state))
                            .await
                            .expect("actual attach handshake returns its bounded timeout");
                        assert!(!tick.attempted.contains(&id));
                        assert!(matches!(
                            tick.resume_deferred.get(&id).map(|entry| &entry.entry),
                            Some(DeferredResume::InterruptedAttach { attempts: 1, refusal, .. })
                                if *refusal == expected_refusal
                        ));
                        assert_eq!(
                            state.acp_event_store.has_in_flight_turn(&id).unwrap(),
                            Known(true)
                        );
                        let retained = worker_registry::load(&id).unwrap().unwrap();
                        assert_eq!(
                            crate::acp::runner_lifecycle::RunnerIdentity::from_record(&retained),
                            owner
                        );
                        assert_eq!(retained.scope, record.scope);
                        assert_eq!(retained.stored_acp_session_id, record.stored_acp_session_id);
                        assert!(worker_registry::is_record_live(&retained));
                        let events = state.acp_event_store.replay_from(&id, 0).unwrap();
                        assert!(!events.iter().any(|stored| matches!(
                            stored.event.as_ref(),
                            Event::Stopped { .. }
                                | Event::AgentStartupError { .. }
                                | Event::AcpConnectionUnavailable { .. }
                        )));
                        if exhaust {
                            for _ in 1..RETAINED_ATTACH_ATTEMPTS {
                                tokio::time::timeout(Duration::from_secs(10), tick.run(&state))
                                    .await
                                    .expect("each attachment is independently bounded");
                            }
                        }
                        assert!(!tick.respawn_history.contains_key(&id));
                        drop(paused);
                        if exhaust {
                            // Even a responsive original is not redialed once parked.
                            tick.run(&state).await;
                            assert!(state
                                .acp_supervisor
                                .current_native_availability(&id)
                                .await
                                .is_none());
                            let events = state.acp_event_store.replay_from(&id, 0).unwrap();
                            assert_eq!(
                                events
                                    .iter()
                                    .filter(|stored| matches!(
                                        stored.event.as_ref(),
                                        Event::AcpConnectionUnavailable { .. }
                                    ))
                                    .count(),
                                1,
                            );
                            assert!(!events.iter().any(|stored| matches!(
                                stored.event.as_ref(),
                                Event::Stopped { .. } | Event::AgentStartupError { .. }
                            )));
                            assert!(matches!(
                                trigger_resume_background(
                                    &state.session_service,
                                    &id,
                                    worker_registry::ResumeAuthority::Explicit,
                                    LaunchOrigin::Interactive,
                                    None,
                                )
                                .await
                                .unwrap(),
                                ResumeTrigger::Started
                            ));
                        }
                        tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                if !exhaust {
                                    tick.run(&state).await;
                                }
                                if state
                                    .acp_supervisor
                                    .current_native_availability(&id)
                                    .await
                                    .is_some()
                                {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        })
                        .await
                        .expect("reattach installs the same borrowed Native actor");
                        let retained = worker_registry::load(&id).unwrap().unwrap();
                        assert_eq!(
                            crate::acp::runner_lifecycle::RunnerIdentity::from_record(&retained),
                            owner
                        );
                    })
                    .await;
                live.client.ready().await;
                live.state = live.client.app_state();
                assert_eq!(
                    live.state
                        .acp_supervisor
                        .current_native_availability(&id)
                        .await
                        .unwrap()
                        .owner,
                    Some(owner)
                );
                assert_eq!(live.native.requests(), methods);
                if exhaust {
                    // The observer subscribed before the retry loop. Consume its one
                    // expected refusal before checking for errors from the prompt.
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let event = live
                                .client
                                .next_event()
                                .await
                                .expect("managed drain stays alive");
                            match event {
                                Event::AcpConnectionUnavailable {
                                    native_subject: Some(subject),
                                    ..
                                } if subject.owner == Some(owner)
                                    && subject.kind
                                        == NativeSubjectEvent::AdmissionRefusal(expected_refusal) =>
                                {
                                    break;
                                }
                                Event::AcpConnectionUnavailable { .. }
                                | Event::AgentStartupError { .. }
                                | Event::Stopped { .. } => {
                                    panic!(
                                        "unexpected event before the retained attach refusal: {event:?}"
                                    );
                                }
                                _ => {}
                            }
                        }
                    })
                    .await
                    .expect("exhausted attach publishes its exact retained refusal");
                }
                live.finish_prompt(&pending, None).await;
                let reasons = live.state.acp_event_store.replay_from(&id, 0).unwrap();
                let reasons = reasons
                    .iter()
                    .filter_map(|stored| match stored.event.as_ref() {
                        Event::Stopped { reason, .. } => Some(reason.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(reasons, ["prompt_complete"]);
                assert_eq!(
                    live.state.acp_event_store.has_in_flight_turn(&id).unwrap(),
                    Known(false)
                );
            })
        })
        .await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retained_prompt_completion_does_not_close_an_agent_turn_on_reattach() {
        use super::super::test_fixtures::Tick;
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        with_managed(|scope| Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(scope, "retained-agent-work", "claude", None).await;
            let id = live.id().to_owned();
            let request = live.start_prompt("go").await;
            live.finish_prompt(&request, None).await;
            let run_id = uuid::Uuid::new_v4();
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                "params":{"version":1,"sessionId":live.sid,"runId":run_id,"source":"irc"}})).await;
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"woken"}}
            }})).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if matches!(live.client.next_event().await, Some(Event::AgentMessageChunk { text, .. }) if text == "woken") { break; }
                }
            }).await.expect("the original Native opens autonomous work after its prompt completes");
            assert_eq!(live.state.acp_event_store.holds_live_work(&id).unwrap(), Known(true));
            let admitted = live.state.acp_event_store.replay_from(&id, 0).unwrap();
            let start = admitted.iter().find(|stored| stored.metadata.native_autonomous.as_ref()
                .is_some_and(|autonomous| autonomous.identity.run_id == run_id)).expect("durable original start");
            assert!(matches!(start.event.as_ref(), Event::ThinkingStarted));
            assert!(start.metadata.operation.is_none() && start.metadata.native_prompt_id.is_none());
            assert_eq!(start.metadata.scope, crate::acp::event_sender::EventScope::HistoryOnly);
            let owner = live.client.actual().connected_runner();
            let methods = live.native.requests();
            live.client = scope.reconcile_after(live.client, |state, id| async move {
                let mut tick = Tick::default();
                tick.run(&state).await;
                assert!(state.acp_supervisor.current_lease(&id).is_some());
            }).await;
            live.state = live.client.app_state();
            assert_eq!(live.client.actual().connected_runner(), owner);
            assert_eq!(live.native.requests(), methods);
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"after the retained completion"}}
            }})).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if matches!(live.client.next_event().await, Some(Event::AgentMessageChunk { text, .. }) if text == "after the retained completion") { break; }
                }
            }).await.expect("the same actual stream progresses beyond its retained prompt completion");
            let stops = live.state.acp_event_store.replay_from(&id, 0).unwrap().into_iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })).count();
            assert_eq!(stops, 1, "the retained completion cannot publish another turn's Stopped");
            assert_eq!(live.state.acp_event_store.holds_live_work(&id).unwrap(), Known(true));
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":live.sid,"update":{"sessionUpdate":"usage_update","used":10,"size":100,
                    "cost":{"amount":0.1,"currency":"USD"}}
            }})).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if matches!(live.client.next_event().await, Some(Event::UsageUpdated { .. })) { break; }
                }
            }).await.expect("the actual accounting frame reaches the durable stream");
            assert_eq!(live.state.acp_event_store.holds_live_work(&id).unwrap(), Known(true),
                "accounting cannot settle the independently admitted original");
            assert_eq!(live.state.acp_event_store.replay_from(&id, 0).unwrap().iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })).count(), 1);
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/end",
                "params":{"version":1,"sessionId":live.sid,"runId":run_id,"source":"irc","stopReason":"end_turn"}})).await;
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    if matches!(live.client.next_event().await, Some(Event::Stopped { reason, .. }) if reason == "agent_idle") { break; }
                }
            }).await.expect("only this autonomous original's own typed terminal releases its live-work hold");
            assert_eq!(live.state.acp_event_store.holds_live_work(&id).unwrap(), Known(false));
            let completed = live.state.acp_event_store.replay_from(&id, 0).unwrap();
            assert!(completed.windows(2).all(|pair| pair[0].seq.checked_add(1) == Some(pair[1].seq)),
                "replayed committed phases must not consume unused journal sequence candidates");
            assert_eq!(completed.iter().filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })).count(), 2);
            let terminal = completed.iter().find(|stored| stored.metadata.native_autonomous.as_ref()
                .is_some_and(|autonomous| autonomous.identity.run_id == run_id
                    && autonomous.phase == crate::acp::control_protocol::NativeAutonomousPhase::Ended))
                .expect("the original's durable correlated terminal");
            assert!(terminal.metadata.operation.is_none() && terminal.metadata.native_prompt_id.is_none());
        })).await;
    }
}
