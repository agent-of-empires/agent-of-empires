//! Worker spawn, shutdown, and agent switching.

use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::acp::event_store::ControlKnowledge::{self, Indeterminate, Known};
use crate::acp::protocol::{
    StopAcpWorkerBody, StopAcpWorkerReceipt, SwitchAgentRequest, SwitchAgentResponse,
    SwitchProviderRequest, SwitchProviderResponse,
};
use crate::acp::state::StartupCause;
use crate::acp::version_probe::{core_pins, AcpLaunches, PathLaunch};
use crate::server::acp_events::{RetryOrigin, RetryStartingGuard};
use crate::server::acp_reconciler::{
    discard_restart_continuation, prepare_restart_continuation, release_legacy_quota,
    resume_rate_limited, QuotaResume,
};
use crate::server::api::find_instance;
use crate::server::api::sessions::{
    stop_structured_with_commit, worker_stop_refused, StructuredStopTarget,
};

use super::switch_refused::{Left, SwitchRefused};
use super::*;
use crate::server::principal::{authorize, Capability, Principal};

#[derive(Debug, Deserialize)]
pub struct SpawnAcpRequest {
    /// Falls back to `Supervisor::pick_agent_for_tool`.
    pub agent: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub recovery: Option<crate::acp::establishment::EstablishmentRecoveryRequest>,
    /// Extra dirs the agent may use through fs/*; the worktree is always allowed.
    #[serde(default)]
    pub additional_dirs: Vec<PathBuf>,
    /// Filtered against the agent's allowlist.
    #[serde(default)]
    pub provider_env: Vec<EnvPair>,
}

#[derive(Debug, Deserialize)]
pub struct EnvPair {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Serialize)]
pub struct SpawnAcpResponse {
    pub session_id: String,
    pub agent: String,
    pub status: &'static str,
}

/// Only the request knows an agent or model the row does not store, so the launch is marked and
/// an automatic restart leaves it running.
fn launch_env(
    env: Vec<EnvPair>,
    picks: [(Option<&str>, Option<&str>); 2],
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = env.into_iter().map(|p| (p.key, p.value)).collect();
    let unstored = picks
        .iter()
        .any(|(requested, stored)| requested.is_some() && requested != stored)
        || env.iter().any(|(key, _)| key == "AOE_AGENT_MODEL");
    if unstored {
        env.push(("AOE_REQUEST_ONLY".into(), "1".into()));
    }
    env
}

fn not_structured_response() -> Response {
    super::super::api_error(
        StatusCode::CONFLICT,
        "not_structured",
        "Switch the session to structured view before starting an ACP worker",
    )
}

/// The resume-at instant a manual resume reports, from the session's durable
/// rate-limit park. A cap park has no schedule, so it uses the fallback.
fn rate_limit_resume_marker_resets_at(
    park: Option<&crate::acp::event_store::RateLimitPark>,
    fallback_resets_at: Timestamp,
) -> Option<Timestamp> {
    let park = park?;
    if park.cap_reached {
        return Some(fallback_resets_at);
    }
    Some(
        park.info
            .as_ref()
            .and_then(|info| info.resets_at)
            .unwrap_or(fallback_resets_at),
    )
}

pub(in crate::server::api) async fn rate_limit_resume_probe(
    state: &AppState,
    id: &str,
) -> Result<ControlKnowledge<Option<(u64, crate::time::Timestamp)>>, SupervisorError> {
    let store = Arc::clone(&state.acp_event_store);
    let id_for_probe = id.to_string();
    let park = tokio::task::spawn_blocking(move || store.rate_limit_park(&id_for_probe))
        .await
        .map_err(|_| SupervisorError::NativeStoreUnavailable)?
        .map_err(|_| SupervisorError::NativeStoreUnavailable)?;
    Ok(match park {
        Known(park) => Known(park.and_then(|park| {
            rate_limit_resume_marker_resets_at(Some(&park), crate::time::Timestamp::now())
                .map(|resets_at| (park.seq, resets_at))
        })),
        Indeterminate => Indeterminate,
    })
}

/// The memory check runs before the handler's awaits, during which a peer such as
/// `aoe session archive` or `aoe rm --purge` can shelve or remove the stored row, so
/// recheck it right before spawning.
async fn load_startable_row(
    state: &AppState,
    instance: &crate::session::Instance,
) -> Result<crate::session::Instance, Response> {
    let stored =
        crate::server::api::load_persisted_instance(state, &instance.source_profile, &instance.id)
            .await?
            .ok_or_else(session_not_found)?;
    stored
        .ensure_startable()
        .map_err(crate::server::api::start_blocked_response)?;
    Ok(stored)
}

async fn refuse_if_stored_row_shelved(
    state: &AppState,
    instance: &crate::session::Instance,
) -> Option<Response> {
    load_startable_row(state, instance).await.err()
}

pub async fn spawn_acp(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SpawnAcpRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    if req.recovery.is_some() {
        return Box::pin(restart_acp(State(state), Path(id), Ok(Json(req))))
            .await
            .into_response();
    }
    let spawn_request = match state.acp_supervisor.begin_spawn_request(&id) {
        Ok(request) => request,
        Err(error) => return supervisor_error_response("spawn cancelled", &error),
    };
    let work = state.runtime.work.clone();
    match work
        .run(
            "server.acp.spawn",
            Box::pin(spawn_acp_inner(state, id, req, spawn_request)),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn spawn_acp_inner(
    state: Arc<AppState>,
    id: String,
    req: SpawnAcpRequest,
    spawn_request: crate::acp::supervisor::PendingSpawnGuard,
) -> Response {
    // A stop must be able to cancel a launch waiting on either exclusion guard.
    let mut exclusion = tokio::select! {
        biased;
        _ = spawn_request.cancellation().cancelled() => {
            return supervisor_error_response(
                "spawn cancelled",
                &SupervisorError::spawn_cancelled(id.clone()),
            );
        }
        exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true) => {
            match exclusion {
                Ok(exclusion) => exclusion,
                Err(_) => return session_not_found(),
            }
        }
    };
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if spawn_request.cancellation().is_cancelled() {
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    if !instance.is_structured() {
        return not_structured_response();
    }
    if instance.terminal_handoff.is_some() {
        return (StatusCode::CONFLICT, "terminal handoff is pending").into_response();
    }
    if let Err(blocked) = instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if !instance.launch_is_finalized() {
        return (StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "creation_not_finalized", "message": "The structured session launch is not finalized",
        }))).into_response();
    }
    if let Some(response) = refuse_if_stored_row_shelved(&state, &instance).await {
        return response;
    }
    if matches!(
        instance.acp_establishment,
        Some(crate::acp::establishment::AcpEstablishment::Pending { .. })
    ) && state.acp_supervisor.worker_state(&id).await == crate::daemon::AcpWorkerState::Resuming
    {
        return supervisor_error_response("spawn refused", &SupervisorError::AlreadyRunning(id));
    }
    let retry = instance.prepared_acp_retry().cloned().map(Arc::new);
    if retry.is_none() {
        if let Err(refusal) = instance.require_resolved_acp_selection() {
            return supervisor_error_response("spawn refused", &refusal.into());
        }
    }
    let quota = match rate_limit_resume_probe(&state, &id).await {
        Ok(quota) => quota,
        Err(error) => return supervisor_error_response("quota history probe failed", &error),
    };
    if matches!(quota, Indeterminate) {
        let agent = pick_agent(&state, &instance, None).await;
        if req
            .agent
            .as_ref()
            .is_some_and(|requested| requested != &agent)
            || req.model.is_some()
            || req.recovery.is_some()
            || !req.additional_dirs.is_empty()
            || !req.provider_env.is_empty()
        {
            return supervisor_error_response(
                "only read-only reattachment is available with unconfirmed quota history",
                &SupervisorError::ControlStateUnavailable,
            );
        }
        drop(exclusion);
        if let Err(error) = Box::pin(crate::server::acp_reconciler::ensure_rate_limit_worker(
            &state,
            &id,
            crate::process::worker_registry::ResumeAuthority::Explicit,
            true,
        ))
        .await
        {
            return supervisor_error_response("retained attachment failed", &error);
        }
        return Json(SpawnAcpResponse {
            session_id: id,
            agent,
            status: "running",
        })
        .into_response();
    }
    if matches!(quota, Known(Some(_))) {
        let explicit = req.agent.as_deref().or(instance.agent_name.as_deref());
        let agent = pick_agent(&state, &instance, explicit).await;
        if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
            return resp;
        }
        if spawn_request.cancellation().is_cancelled() {
            return supervisor_error_response(
                "spawn cancelled",
                &SupervisorError::spawn_cancelled(id.clone()),
            );
        }
        let submission = exclusion
            .take_submission()
            .expect("launch owns prompt submission");
        drop(exclusion);
        if let Err(error) = Box::pin(resume_rate_limited(
            &state,
            &id,
            submission,
            QuotaResume::Manual,
        ))
        .await
        {
            return supervisor_error_response("quota continuation failed", &error);
        }
        return Json(SpawnAcpResponse {
            session_id: id,
            agent,
            status: "running",
        })
        .into_response();
    }
    if req.model.is_none()
        && req.additional_dirs.is_empty()
        && req.provider_env.is_empty()
        && state.acp_supervisor.is_running(&id).await
    {
        let agent = pick_agent(&state, &instance, instance.agent_name.as_deref()).await;
        if req.agent.as_ref().is_none_or(|requested| {
            requested == &agent && instance.agent_name.as_ref() == Some(requested)
        }) {
            match current_is_noop(&state, &instance, None).await {
                Ok((true, _)) => {
                    return Json(SpawnAcpResponse {
                        session_id: id,
                        agent,
                        status: "running",
                    })
                    .into_response();
                }
                Ok((false, _)) => {}
                Err(response) => return response,
            }
        }
    }

    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }

    let request_env: Vec<(String, String)> = req
        .provider_env
        .iter()
        .map(|p| (p.key.clone(), p.value.clone()))
        .collect();
    let explicit = req.agent.as_deref().or(instance.agent_name.as_deref());
    let agent = pick_agent(&state, &instance, explicit).await;
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let exclusion = match crate::server::acp_sandbox::admit_sandbox_launch(
        native,
        instance.clone(),
        exclusion,
        (Some(agent.clone()), None),
        request_env.clone(),
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(error) => return launch_error_response("sandbox login admission", &error),
    };
    let origin = retry_origin(&instance);
    let (instance, resume_reservation) = match Box::pin(
        crate::server::api::sessions::resume_structured_stop(&state, instance, None, retry.clone()),
    )
    .await
    {
        Ok(instance) => instance,
        Err(response) => return response,
    };
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let mut reservation = if let Some(reservation) = resume_reservation {
        reservation
    } else {
        match state
            .acp_supervisor
            .reserve_spawn(
                &id,
                if instance.acp_session_id.is_some() {
                    crate::acp::supervisor::ResumeKind::Spawn
                } else {
                    crate::acp::supervisor::ResumeKind::SpawnFirst
                },
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
        {
            Ok(reservation) => reservation,
            Err(error) => return supervisor_error_response("spawn failed", &error),
        }
    };
    let prepared = RetryStartingGuard::prepare(&state, &id, origin).await;
    let mut admission = crate::acp::supervisor::LaunchAdmission {
        establishment: reservation.establishment.clone().or(retry),
        store: native.clone(),
        generation: instance.lifecycle_generation,
        namespace: Some(state.profile_namespace.clone()),
        native_scope: None,
    };
    let instance = match exclusion
        .prepare_native_establishment(&state.acp_supervisor, &mut admission, &mut reservation)
        .await
    {
        Ok(row) => row,
        Err(error) => return supervisor_error_response("spawn admission failed", &error),
    };
    // The request's auth payload and the agent it selected count for the sandbox login
    // admission of this launch only: they are passed by value into the check and are never
    // stored. The admission reads the allowlist of the agent the launch below runs.
    #[cfg(test)]
    crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!("{id}#prepare")).await;
    let ensured = match preparation_fault(&id) {
        Some(fault) => Err((fault, Some(exclusion))),
        None => {
            crate::server::acp_sandbox::ensure_container_holding_exclusion(
                native.clone(),
                instance.clone(),
                exclusion,
                Some(agent.clone()),
                request_env,
            )
            .await
        }
    };
    let producer = reservation.lease().producer_id();
    // A stop that won during preparation is a cancellation, whatever the preparation returned.
    if spawn_request.cancellation().is_cancelled() {
        admission.release_unissued_selection(producer).await;
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let (sandbox_info, exclusion) = match ensured {
        Ok(info) => info,
        Err((e, exclusion)) => {
            admission.release_unissued_selection(producer).await;
            drop(reservation);
            match prepared {
                Some(prepared) => prepared.fail_preparation(&agent, &e, exclusion),
                None => publish_unreadable_config(&state, &instance, exclusion, &e).await,
            }
            return launch_error_response("sandbox container ensure", &e);
        }
    };
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
        admission.release_unissued_selection(producer).await;
        return resp;
    }
    if spawn_request.cancellation().is_cancelled() {
        admission.release_unissued_selection(producer).await;
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let agent_allowed = super::super::agent_policy().await.allows(&agent);
    if spawn_request.cancellation().is_cancelled() {
        admission.release_unissued_selection(producer).await;
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    if !agent_allowed {
        admission.release_unissued_selection(producer).await;
        return supervisor_error_response(
            "spawn failed",
            &SupervisorError::AgentNotAllowed(agent.clone()),
        );
    }
    let request = SpawnRequest {
        launch_admission: Some(admission),
        additional_dirs: req.additional_dirs,
        provider_env: launch_env(
            req.provider_env,
            [
                (req.agent.as_deref(), instance.agent_name.as_deref()),
                (req.model.as_deref(), instance.agent_model.as_deref()),
            ],
        ),
        model: req.model.or_else(|| instance.agent_model.clone()),
        ..spawn_request_for(&instance, agent.clone(), sandbox_info)
    };
    // Past every refusal: only the launch itself can fail from here.
    let starting = match prepared {
        Some(mut prepared) => {
            prepared.admit(reservation.lease().epoch()).await;
            Some(prepared)
        }
        None => RetryStartingGuard::begin(&state, &id, origin, reservation.lease().epoch()).await,
    };
    // The request owns its admitted selection; the MCP hint no longer applies.
    crate::acp::mcp_stamp::McpStamp::release_reload(&request.session_id);
    drop(exclusion);
    if let Err(e) = state.acp_supervisor.spawn_inner(request, reservation).await {
        if let Some(starting) = starting {
            starting.fail(&agent, &e);
        }
        return supervisor_error_response("spawn failed", &e);
    }
    // The worker is installed, so its own frames move the row whatever happens to this request.
    if let Some(starting) = starting {
        starting.disarm();
    }
    #[cfg(test)]
    crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!("{id}#launched")).await;
    Json(SpawnAcpResponse {
        session_id: id,
        agent,
        status: "running",
    })
    .into_response()
}

/// Stop and start the structured-view worker as one operation. Unlike a plain
/// spawn, this endpoint also cancels a launch that is stuck in
/// `session/new`/`session/load` and proves the old worker is gone before it
/// admits the replacement.
pub async fn restart_acp(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SpawnAcpRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let work = state.runtime.work.clone();
    match work
        .run(
            "server.acp.restart",
            Box::pin(restart_acp_inner(state, id, req)),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in crate::server::api) fn restart_busy_response() -> Response {
    crate::server::api::api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "registry_busy",
        SupervisorError::RegistryBusy.to_string(),
    )
}

pub(in crate::server::api) fn restart_supervisor_error_response(
    context: &str,
    error: &SupervisorError,
) -> Response {
    match error {
        SupervisorError::CapacityFull { .. } => crate::server::api::api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "worker_capacity_full",
            "Too many agents are running. Stop another session, then try again.",
        ),
        SupervisorError::AgentNotAllowed(agent) => {
            tracing::debug!(target: "http.api.acp", context, %error, "agent policy refused a restart");
            crate::server::api::api_error(
                StatusCode::FORBIDDEN,
                "agent_not_allowed",
                format!(
                    "This server does not allow the agent {agent:?}. Switch to another agent, or ask the person who runs the server to allow it."
                ),
            )
        }
        error if error.is_registry_busy() => restart_busy_response(),
        _ => supervisor_error_response(context, error),
    }
}

pub(in crate::server::api) fn restart_purge_conflict() -> Response {
    (
        StatusCode::CONFLICT,
        "purge_in_progress: permanent deletion is in progress for this session",
    )
        .into_response()
}

/// Ends the turns of carried prompts that no replacement worker received.
struct AbandonCarried {
    state: Arc<AppState>,
    id: String,
    carried: crate::acp::acp_client::CarriedPrompts,
    armed: bool,
}

impl Drop for AbandonCarried {
    fn drop(&mut self) {
        if self.armed {
            self.state
                .acp_supervisor
                .abandon_carried_prompts(&self.id, &self.carried);
        }
    }
}

async fn restart_acp_inner(state: Arc<AppState>, id: String, req: SpawnAcpRequest) -> Response {
    let restart = match state
        .acp_supervisor
        .try_begin_restart_with_reason(&id)
        .await
    {
        Ok(restart) => restart,
        Err(crate::acp::supervisor::RestartClaimConflict::Switch) => {
            return (
                StatusCode::CONFLICT,
                "switch_in_progress: an agent switch is already in progress for this session",
            )
                .into_response();
        }
        Err(crate::acp::supervisor::RestartClaimConflict::Restart) => {
            return (
                StatusCode::CONFLICT,
                crate::daemon::ApiErrorCode::RestartInProgress.header(),
                "restart_in_progress: a restart is already in progress for this session",
            )
                .into_response();
        }
        Err(crate::acp::supervisor::RestartClaimConflict::Purge) => {
            return restart_purge_conflict();
        }
    };
    let mut abandon = AbandonCarried {
        state: state.clone(),
        id: id.clone(),
        carried: restart.carried().clone(),
        armed: true,
    };
    let Some(preflight_instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if !preflight_instance.is_structured() {
        return not_structured_response();
    }
    if preflight_instance.terminal_handoff.is_some() {
        return (StatusCode::CONFLICT, "terminal handoff is pending").into_response();
    }
    if let Err(blocked) = preflight_instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if req.recovery.is_none() {
        if let Some(refused) =
            crate::server::api::refuse_host_launch(preflight_instance.is_sandboxed())
        {
            return refused;
        }
    }
    if !preflight_instance.launch_is_finalized() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "creation_not_finalized",
                "message": "The structured session launch is not finalized",
            })),
        )
            .into_response();
    }
    let stored = match load_startable_row(&state, &preflight_instance).await {
        Ok(stored) => stored,
        Err(response) => return response,
    };
    let preflight_explicit = req
        .agent
        .clone()
        .or_else(|| preflight_instance.agent_name.clone());
    let preflight_agent =
        pick_agent(&state, &preflight_instance, preflight_explicit.as_deref()).await;
    if let Err(response) =
        validate_restart_agent(&state, &preflight_instance, &preflight_agent).await
    {
        return response;
    }
    if req.recovery.is_none() {
        use crate::acp::establishment::EstablishmentRefusal;

        if stored.created_at != preflight_instance.created_at
            || stored.lifecycle_generation != preflight_instance.lifecycle_generation
        {
            return restart_retirement_error(
                "restart preflight",
                &crate::session::LifecycleReservationError::Superseded.into(),
            );
        }
        // The runner records dispatch on disk before the daemon cache sees it.
        let refusal = state
            .session_service
            .explain_acp_restart_refusal(&stored, EstablishmentRefusal::Unresolved);
        if refusal == EstablishmentRefusal::FirstStartInProgress {
            return crate::server::api::api_error(
                StatusCode::CONFLICT,
                "restart_recovery_refused",
                refusal.to_string(),
            );
        }
        if stored.prepared_acp_retry().is_none() {
            if let Err(refusal) = stored.require_resolved_acp_selection() {
                return supervisor_error_response("restart refused", &refusal.into());
            }
        }
        if stored.acp_establishment != preflight_instance.acp_establishment {
            return restart_retirement_error(
                "restart preflight",
                &crate::session::LifecycleReservationError::Superseded.into(),
            );
        }
    }
    let mut checked_recovery = if let Some(recovery) = req.recovery.as_ref() {
        match current_is_noop(&state, &preflight_instance, Some(recovery)).await {
            Ok((true, _)) => {
                return Json(SpawnAcpResponse {
                    session_id: id,
                    agent: preflight_agent,
                    status: "running",
                })
                .into_response();
            }
            Ok((false, recovery)) => recovery,
            Err(response) => return response,
        }
    } else {
        None
    };

    // Agent validation and recovery attestation may have waited while policy changed.
    if let Some(refused) = crate::server::api::refuse_host_launch(preflight_instance.is_sandboxed())
    {
        return refused;
    }
    let stop_request = state
        .acp_supervisor
        .begin_restart_stop_request(&id, &restart)
        .await;
    let was_resuming = stop_request.cancelled_launch()
        || state.acp_supervisor.worker_state(&id).await == crate::daemon::AcpWorkerState::Resuming;
    let mut establishment = None;
    // A running worker must finish its current submission before restart
    // tears it down. Hold only this barrier here; the full launch exclusion
    // also owns the instance lock and would block an external stop.
    let submission = if was_resuming {
        None
    } else {
        let Some(submission) = state
            .session_service
            .prompt_submission_for_session(&id)
            .await
        else {
            return session_not_found();
        };
        Some(submission)
    };
    // The stop request shares the installation gate, so a launch either gets
    // cancelled here or is observed as running and stopped after the barrier.
    if was_resuming {
        match retire_restart_worker(
            &state,
            &preflight_instance,
            &restart,
            checked_recovery.take(),
            Some(stop_request.terminal()),
            stop_request.cancelled_producer(),
        )
        .await
        {
            Ok(attempt) => establishment = Some(attempt),
            Err(response) => return response,
        }
    }

    if restart.is_cancelled() {
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if !instance.is_structured() {
        return not_structured_response();
    }
    if instance.terminal_handoff.is_some() {
        return (StatusCode::CONFLICT, "terminal handoff is pending").into_response();
    }
    if let Err(blocked) = instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if !instance.launch_is_finalized() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "creation_not_finalized",
                "message": "The structured session launch is not finalized",
            })),
        )
            .into_response();
    }
    let explicit = req.agent.clone().or_else(|| instance.agent_name.clone());
    let agent = pick_agent(&state, &instance, explicit.as_deref()).await;
    if instance.source_profile != preflight_instance.source_profile
        || instance.project_path != preflight_instance.project_path
        || agent != preflight_agent
    {
        return (
            StatusCode::CONFLICT,
            "session changed during restart preflight; retry the restart",
        )
            .into_response();
    }

    if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
        return resp;
    }
    if restart.is_cancelled() {
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    // Running workers are stopped only after the submission barrier is held.
    if !was_resuming {
        match retire_restart_worker(
            &state,
            &instance,
            &restart,
            checked_recovery.take(),
            None,
            None,
        )
        .await
        {
            Ok(attempt) => establishment = Some(attempt),
            Err(response) => return response,
        }
    }
    if restart.is_cancelled() {
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    if state.acp_supervisor.worker_state(&id).await != crate::daemon::AcpWorkerState::Absent {
        return (
            StatusCode::CONFLICT,
            "worker_not_stopped: the previous worker has not finished stopping; retry the restart shortly",
        )
            .into_response();
    }
    drop(stop_request);
    drop(submission);

    // Acquire the launch exclusion only after the old worker has stopped. It
    // owns the submission mutex, so taking it before the stop barrier would
    // prevent an external stop from completing while restart waits here.
    let exclusion = tokio::select! {
        biased;
        _ = restart.cancellation().cancelled() => {
            return supervisor_error_response(
                "restart cancelled by a stop request",
                &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
            );
        }
        exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true) => {
            match exclusion {
                Ok(exclusion) => exclusion,
                Err(_) => return session_not_found(),
            }
        }
    };
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if !instance.is_structured() {
        return not_structured_response();
    }
    if instance.terminal_handoff.is_some() {
        return (StatusCode::CONFLICT, "terminal handoff is pending").into_response();
    }
    if let Err(blocked) = instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if !instance.launch_is_finalized() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "creation_not_finalized",
                "message": "The structured session launch is not finalized",
            })),
        )
            .into_response();
    }
    let explicit = req.agent.clone().or_else(|| instance.agent_name.clone());
    let agent = pick_agent(&state, &instance, explicit.as_deref()).await;
    if instance.source_profile != preflight_instance.source_profile
        || instance.project_path != preflight_instance.project_path
        || agent != preflight_agent
    {
        return (
            StatusCode::CONFLICT,
            "session changed during restart preflight; retry the restart",
        )
            .into_response();
    }
    let origin = retry_origin(&instance);
    let (instance, resume_reservation) = match Box::pin(
        crate::server::api::sessions::resume_structured_stop_with_restart(
            &state,
            instance,
            None,
            Some(&restart),
            establishment.clone(),
            true,
        ),
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let establishment = resume_reservation
        .as_ref()
        .and_then(|reservation| reservation.establishment.clone())
        .or(establishment);
    if restart.is_cancelled() {
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let mut reservation = match resume_reservation {
        Some(reservation) => reservation,
        None => match state
            .acp_supervisor
            .reserve_spawn_with_restart(
                &id,
                if instance.acp_session_id.is_some() {
                    crate::acp::supervisor::ResumeKind::Spawn
                } else {
                    crate::acp::supervisor::ResumeKind::SpawnFirst
                },
                crate::process::worker_registry::ResumeAuthority::Explicit,
                Some(&restart),
                None,
            )
            .await
        {
            Ok(reservation) => reservation,
            Err(SupervisorError::PurgeInProgress(_)) => return restart_purge_conflict(),
            Err(error) => {
                return restart_supervisor_error_response("restart admission failed", &error);
            }
        },
    };
    let prepared = RetryStartingGuard::prepare(&state, &id, origin).await;
    let mut admission = crate::acp::supervisor::LaunchAdmission {
        establishment,
        store: native.clone(),
        generation: instance.lifecycle_generation,
        namespace: Some(state.profile_namespace.clone()),
        native_scope: None,
    };
    let instance = match exclusion
        .prepare_native_establishment(&state.acp_supervisor, &mut admission, &mut reservation)
        .await
    {
        Ok(row) => row,
        Err(error) => return restart_supervisor_error_response("restart admission failed", &error),
    };
    #[cfg(test)]
    crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!("{id}#prepare")).await;
    let ensured = match preparation_fault(&id) {
        Some(fault) => Err((fault, Some(exclusion))),
        None => {
            crate::server::acp_sandbox::ensure_container_holding_exclusion(
                native.clone(),
                instance.clone(),
                exclusion,
                Some(agent.clone()),
                Vec::new(),
            )
            .await
        }
    };
    let producer = reservation.lease().producer_id();
    // A stop that won during preparation is a cancellation, whatever the preparation returned.
    if restart.is_cancelled() {
        admission.release_unissued_selection(producer).await;
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let (sandbox_info, exclusion) = match ensured {
        Ok(info) => info,
        Err((error, exclusion)) => {
            admission.release_unissued_selection(producer).await;
            drop(reservation);
            match prepared {
                Some(prepared) => prepared.fail_preparation(&agent, &error, exclusion),
                None => publish_unreadable_config(&state, &instance, exclusion, &error).await,
            }
            return launch_error_response("sandbox container ensure", &error);
        }
    };
    if !state.acp_supervisor.settle_owed_stop(&id).await {
        admission.release_unissued_selection(producer).await;
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "the previous worker's stop is not durable",
        )
            .into_response();
    }
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
        admission.release_unissued_selection(producer).await;
        return resp;
    }
    if restart.is_cancelled() {
        admission.release_unissued_selection(producer).await;
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let discard = |turn_id: Option<String>| async {
        if let Some(turn_id) = turn_id {
            discard_restart_continuation(&state, &id, native.clone(), turn_id).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let cancelled = |turn_id: Option<String>| async {
        if let Err(error) = discard(turn_id).await {
            return launch_error_response("discard cancelled restart continuation", &error);
        }
        supervisor_error_response(
            "restart cancelled by a stop request",
            &SupervisorError::spawn_cancelled(id.clone()),
        )
    };
    let mut installed_turn = None;
    // A worker can reach its quota park while restart settles its stop.
    let retries_saved = req.recovery.is_some_and(|recovery| {
        recovery.action == crate::acp::establishment::EstablishmentRecoveryAction::Same
    });
    let park = if req.recovery.is_none() || retries_saved {
        match tokio::task::spawn_blocking({
            let (state, id) = (state.clone(), id.clone());
            move || {
                state.acp_supervisor.flush_events();
                state.acp_event_store.rate_limit_park(&id)
            }
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        {
            Ok(Known(park)) => park.filter(|park| !retries_saved || park.legacy_unqualified),
            Ok(Indeterminate) if retries_saved => None,
            Ok(Indeterminate) => {
                admission.release_unissued_selection(producer).await;
                return supervisor_error_response(
                    "read rate-limit park for restart",
                    &SupervisorError::ControlStateUnavailable,
                );
            }
            Err(error) => {
                admission.release_unissued_selection(producer).await;
                return launch_error_response("read rate-limit park for restart", &error);
            }
        }
    } else {
        None
    };
    let legacy_quota = if let Some(park) = park.as_ref().filter(|park| park.legacy_unqualified) {
        let Some(saved_id) = instance.acp_session_id.as_deref() else {
            admission.release_unissued_selection(producer).await;
            return supervisor_error_response(
                "resume legacy quota park",
                &crate::acp::establishment::EstablishmentRefusal::NoSelection.into(),
            );
        };
        Some((park.seq, saved_id))
    } else {
        None
    };
    if let Some(park) = park.as_ref() {
        let Some(scope) = &admission.native_scope else {
            admission.release_unissued_selection(producer).await;
            return supervisor_error_response(
                "prepare rate-limit continuation for restart",
                &SupervisorError::ControlStateUnavailable,
            );
        };
        let prepared = prepare_restart_continuation(
            &state,
            &id,
            native.clone(),
            restart.cancellation().clone(),
            park,
            (scope.context, instance.lifecycle_generation),
            &mut installed_turn,
        )
        .await;
        if restart.is_cancelled() {
            admission.release_unissued_selection(producer).await;
            drop(reservation);
            drop(exclusion);
            return cancelled(installed_turn).await;
        }
        if let Err(error) = prepared {
            admission.release_unissued_selection(producer).await;
            drop(reservation);
            drop(exclusion);
            if let Err(cleanup) = discard(installed_turn).await {
                return launch_error_response(
                    "discard failed restart continuation",
                    &cleanup.context(error),
                );
            }
            return launch_error_response("prepare rate-limit continuation for restart", &error);
        }
        if !park.legacy_unqualified {
            reservation.manual_rate_limit_resume =
                rate_limit_resume_marker_resets_at(Some(park), Timestamp::now());
        }
    }
    let request = SpawnRequest {
        launch_admission: Some(admission),
        additional_dirs: req.additional_dirs,
        provider_env: launch_env(
            req.provider_env,
            [
                (req.agent.as_deref(), instance.agent_name.as_deref()),
                (req.model.as_deref(), instance.agent_model.as_deref()),
            ],
        ),
        model: req.model.or_else(|| instance.agent_model.clone()),
        ..spawn_request_for(&instance, agent.clone(), sandbox_info)
    };
    // Past every refusal, capacity included, and after resume_structured_stop read the row's
    // `Stopped`.
    let starting = match prepared {
        Some(mut prepared) => {
            prepared.admit(reservation.lease().epoch()).await;
            Some(prepared)
        }
        None => RetryStartingGuard::begin(&state, &id, origin, reservation.lease().epoch()).await,
    };
    // The request owns its admitted selection; the MCP hint no longer applies.
    crate::acp::mcp_stamp::McpStamp::release_reload(&request.session_id);
    drop(exclusion);
    match state.acp_supervisor.spawn_inner(request, reservation).await {
        Ok(()) => {
            abandon.armed = false;
            if let Some(starting) = starting {
                starting.disarm();
            }
            // Stop can commit after installation, before Restart checks cancellation.
            #[cfg(test)]
            crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!(
                "{id}#restart-cancellation"
            ))
            .await;
            let worker = state.acp_supervisor.worker_state(&id).await;
            if restart.is_cancelled() {
                return cancelled(installed_turn).await;
            }
            if worker != crate::daemon::AcpWorkerState::Running {
                return worker_not_ready_response(
                    "worker_not_ready: replacement worker is no longer running",
                );
            }
            if let Some((park_seq, saved_id)) = legacy_quota {
                if let Err(error) = state.acp_supervisor.wait_until_ready(&id).await {
                    return supervisor_error_response("wait for saved conversation", &error);
                }
                let submission = state.session_service.prompt_submission(&id).await;
                if restart.is_cancelled() {
                    return cancelled(installed_turn).await;
                }
                if let Err(error) = release_legacy_quota(
                    &state,
                    &id,
                    instance.lifecycle_generation,
                    saved_id,
                    park_seq,
                    &submission,
                )
                .await
                {
                    return supervisor_error_response("resume legacy quota park", &error);
                }
            }
            state.acp_supervisor.note_restart_succeeded(&id);
            Json(SpawnAcpResponse {
                session_id: id,
                agent,
                status: "running",
            })
            .into_response()
        }
        Err(SupervisorError::PurgeInProgress(_)) => restart_purge_conflict(),
        Err(e) => {
            if let Some(starting) = starting {
                starting.fail(&agent, &e);
            }
            if restart.is_cancelled() {
                return cancelled(installed_turn).await;
            }
            if matches!(e, SupervisorError::SandboxRequired(_)) {
                if let Err(error) = discard(installed_turn).await {
                    return launch_error_response("discard refused restart continuation", &error);
                }
            }
            restart_supervisor_error_response("restart spawn failed", &e)
        }
    }
}

/// Published under the failed launch's `exclusion`, so its error can't land on a newer launch or
/// replace a newer launch's error.
async fn publish_unreadable_config(
    state: &Arc<AppState>,
    instance: &crate::session::Instance,
    exclusion: Option<crate::server::acp_sandbox::LaunchExclusion>,
    error: &anyhow::Error,
) {
    let (Some(cause @ StartupCause::SandboxConfigUnreadable { .. }), Some(_exclusion)) =
        (StartupCause::of_launch_error(error), exclusion)
    else {
        return;
    };
    tracing::warn!(target: "http.api.acp", session = %instance.id,
        "sandbox container ensure failed: {error:#}");
    #[cfg(test)]
    crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!(
        "{}#unreadable",
        instance.id
    ))
    .await;
    let message = format!(
        "sandbox container ensure failed: {}",
        crate::server::acp_sandbox::launch_error_text(error)
    );
    let current = super::view::launch_is_current(
        state,
        &instance.id,
        &instance.source_profile,
        instance.lifecycle_generation,
    )
    .await;
    let worker = state.acp_supervisor.worker_state(&instance.id).await;
    if current && worker == crate::daemon::AcpWorkerState::Absent {
        state
            .acp_supervisor
            .publish_launch_error(&instance.id, message, Some(cause), false);
    }
}

/// A sandbox preparation failure a test injected; never one outside tests.
fn preparation_fault(_id: &str) -> Option<anyhow::Error> {
    #[cfg(test)]
    return crate::server::acp_events::retry_test_gate::take_preparation_fault(_id);
    #[cfg(not(test))]
    None
}

/// A dormant `Idle` row is resumed too, but is not a Retry from `Stopped`. A `Starting` row
/// gives `Error` here, but a takeover keeps the attempt it replaces.
fn retry_origin(instance: &crate::session::Instance) -> RetryOrigin {
    if instance.status == crate::session::Status::Stopped {
        RetryOrigin::ResumedStop
    } else {
        RetryOrigin::Error
    }
}

async fn current_is_noop(
    state: &Arc<AppState>,
    expected: &crate::session::Instance,
    recovery: Option<&crate::acp::establishment::EstablishmentRecoveryRequest>,
) -> Result<
    (
        bool,
        Option<crate::acp::establishment::EstablishmentRecovery>,
    ),
    Response,
> {
    use crate::acp::establishment::{
        AcpEstablishment, EstablishmentDispatch, EstablishmentRecoveryAction, EstablishmentRefusal,
        EstablishmentTarget,
    };
    let mut current = state
        .acp_supervisor
        .current_native_availability(&expected.id)
        .await;
    let worker = state.acp_supervisor.worker_state(&expected.id).await;
    // Restart can cancel its exact prebirth constructor before waiting for its launch locks.
    // Retirement still compares the full durable attempt (or its exact Unissued release).
    let unissued = recovery
        .filter(|recovery| recovery.action == EstablishmentRecoveryAction::Same)
        .and_then(|_| state.acp_supervisor.current_lease(&expected.id))
        .filter(|lease| lease.spawned_runner().is_none())
        .and_then(|lease| {
            lease
                .admission()?
                .establishment
                .filter(|attempt| attempt.producer == Some(lease.producer_id()))
        });
    let owner = state.clone();
    let profile = expected.source_profile.clone();
    let id = expected.id.clone();
    let expected = expected.clone();
    let recovery = recovery.copied();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        use crate::session::SessionStore as _;
        let native = crate::server::session_store::NativeSessionStore::open(
            owner,
            &profile,
            Some(id.clone()),
        )?;
        let fence = crate::session::NativeInputFence::capture_route(
            &profile,
            &id,
            expected.created_at,
            expected.lifecycle_generation,
            false,
            Some(native.storage().bound_profile_identity()?),
        )?;
        let (_, result) = fence
            .lock_observation_project(
                |row, storage| {
                    anyhow::ensure!(
                        crate::acp::state::NativeEventContext::capture(&expected, storage)?
                            == crate::acp::state::NativeEventContext::capture(row, storage)?
                            && crate::acp::state::NativeBindingState::capture(&expected)
                                .matches(row)
                            && expected.acp_establishment == row.acp_establishment,
                        EstablishmentRefusal::Superseded
                    );
                    let checked = recovery
                        .map(|recovery| recovery.resolve(row, storage))
                        .transpose()?;
                    if checked.as_ref().is_some_and(|recovery| {
                        recovery.action == EstablishmentRecoveryAction::Same
                    }) && row
                        .acp_establishment
                        .as_ref()
                        .and_then(AcpEstablishment::attempt)
                        .is_some_and(|attempt| {
                            matches!(&attempt.target, EstablishmentTarget::Load { .. })
                        })
                    {
                        let same_unissued = matches!(
                            &row.acp_establishment,
                            Some(AcpEstablishment::Pending {
                                attempt,
                                dispatch: Some(EstablishmentDispatch::Unissued),
                            }) if unissued.as_deref() == Some(attempt.as_ref())
                                && attempt.matches_pending(row, storage)?
                        );
                        anyhow::ensure!(
                            same_unissued
                                || native.acp_control_cache().retry_same_load(
                                    row,
                                    storage,
                                    current.as_ref()
                                ),
                            EstablishmentRefusal::Unconfirmed
                        );
                    }
                    if checked.as_ref().is_some_and(|recovery| {
                        recovery.action != EstablishmentRecoveryAction::Same
                    }) || !matches!(
                        row.acp_establishment,
                        Some(AcpEstablishment::Applied { .. })
                    ) || worker == crate::daemon::AcpWorkerState::Absent
                    {
                        return Ok((false, checked));
                    }
                    let current = current.as_mut().ok_or(EstablishmentRefusal::Unconfirmed)?;
                    let selected = current
                        .scope
                        .choice
                        .as_ref()
                        .is_some_and(|choice| choice.matches(row));
                    anyhow::ensure!(
                        current.scope.context
                            == crate::acp::state::NativeEventContext::capture(row, storage)?
                            && current.refresh(&id, selected).unwrap_or(false),
                        EstablishmentRefusal::Unconfirmed
                    );
                    if current.unavailable.is_some() {
                        return Ok((false, checked));
                    }
                    let applied = current
                        .client
                        .establishment_projection()
                        .and_then(|projection| projection.applied())
                        .ok_or(EstablishmentRefusal::Unconfirmed)?;
                    anyhow::ensure!(
                        current.ready && applied.matches(row, storage)?,
                        EstablishmentRefusal::Unconfirmed
                    );
                    Ok((true, checked))
                },
                false,
            )?
            .ok_or(EstablishmentRefusal::Superseded)?;
        Ok(result)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map_err(|error| restart_retirement_error("conversation recovery refused", &error))
}

async fn retire_restart_worker(
    state: &Arc<AppState>,
    expected: &crate::session::Instance,
    restart: &crate::acp::supervisor::RestartRequestGuard,
    mut recovery: Option<crate::acp::establishment::EstablishmentRecovery>,
    resuming_terminal: Option<crate::acp::runner_lifecycle::StopTerminal>,
    cancelled_producer: Option<uuid::Uuid>,
) -> Result<Arc<crate::acp::establishment::EstablishmentAttempt>, Response> {
    use crate::acp::establishment::{
        AcpEstablishment, EstablishmentDispatch, EstablishmentExpected, EstablishmentRecoveryAction,
    };
    if restart.is_cancelled() {
        return Err(supervisor_error_response(
            "restart cancelled",
            &SupervisorError::SpawnCancelled(expected.id.clone()),
        ));
    }
    let owner = state.clone();
    let id = expected.id.clone();
    let preserve_legacy_quota = recovery.as_ref().is_none_or(|recovery| {
        recovery.action == crate::acp::establishment::EstablishmentRecoveryAction::Same
    }) && matches!(
        crate::server::acp_reconciler::query_flushed(
            &state.acp_supervisor,
            &state.acp_event_store,
            &id,
            "legacy quota before restart retirement",
            |store, id| store.rate_limit_park(id),
        )
        .await,
        Some(Ok(Known(Some(park)))) if park.legacy_unqualified
    );
    if preserve_legacy_quota && expected.acp_session_id.is_none() {
        return Err(supervisor_error_response(
            "resume legacy quota park",
            &crate::acp::establishment::EstablishmentRefusal::NoSelection.into(),
        ));
    }
    let prepare_id = id.clone();
    let profile = expected.source_profile.clone();
    let created_at = expected.created_at;
    let generation = expected.lifecycle_generation;
    let project_path = expected.project_path.clone();
    let tool = expected.tool.clone();
    let agent_name = expected.agent_name.clone();
    let agent_provider = expected.agent_provider.clone();
    let expected = expected.clone();
    let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        use crate::session::SessionStore as _;
        let native = crate::server::session_store::NativeSessionStore::open(
            owner.clone(),
            &profile,
            Some(prepare_id.clone()),
        )?;
        let _lifecycle = native
            .storage()
            .acquire_instance_lifecycle_lock(&prepare_id)?;
        let mut row = native
            .load()?
            .into_iter()
            .find(|row| row.id == prepare_id)
            .ok_or(crate::session::SessionGone)?;
        row.ensure_startable()?;
        anyhow::ensure!(
            row.is_structured()
                && row.terminal_handoff.is_none()
                && row.created_at == created_at
                && row.lifecycle_generation == generation
                && row.source_profile == profile
                && row.project_path == project_path
                && row.tool == tool
                && row.agent_name == agent_name
                && row.agent_provider == agent_provider,
            crate::session::LifecycleReservationError::Superseded
        );
        let storage = native.storage();
        let original = EstablishmentExpected::capture(&expected, storage)?;
        let checked = if original.matches(&row, storage)? {
            original
        } else {
            // The cancelled constructor can release its Unissued selection before
            // we acquire the native lock. Admit only that exact postimage.
            let Some(AcpEstablishment::Pending {
                attempt,
                dispatch: Some(EstablishmentDispatch::Unissued),
            }) = &expected.acp_establishment
            else {
                anyhow::bail!(crate::session::LifecycleReservationError::Superseded);
            };
            anyhow::ensure!(
                cancelled_producer.is_some() && attempt.producer == cancelled_producer,
                crate::session::LifecycleReservationError::Superseded
            );
            let mut released = row.clone();
            released
                .acp_establishment
                .clone_from(&expected.acp_establishment);
            anyhow::ensure!(
                original.matches(&released, storage)?,
                crate::session::LifecycleReservationError::Superseded
            );
            released.release_unissued_acp_selection(storage, attempt)?;
            let postimage = EstablishmentExpected::capture(&released, storage)?;
            anyhow::ensure!(
                postimage.matches(&row, storage)?,
                crate::session::LifecycleReservationError::Superseded
            );
            if let Some(recovery) = &mut recovery {
                anyhow::ensure!(
                    recovery.expected == original
                        && (recovery.action != EstablishmentRecoveryAction::Same
                            || row.selected_acp_target().ok().as_ref() == Some(&attempt.target)),
                    crate::session::LifecycleReservationError::Superseded
                );
                recovery.expected = postimage.clone();
            }
            postimage
        };
        let target = owner.acp_supervisor.capture_retirement(&row.id)?;
        if let Some(lease) = &target.lease {
            if let Some(scope) = lease
                .native_scope()
                .map_err(|_| anyhow::anyhow!("native retirement source is unavailable"))?
            {
                anyhow::ensure!(
                    scope.context
                        == crate::acp::state::NativeEventContext::capture(&row, native.storage())?,
                    crate::session::LifecycleReservationError::Superseded
                );
            } else {
                anyhow::ensure!(
                    target.identity.is_none(),
                    crate::session::LifecycleReservationError::Superseded
                );
            }
        }
        let mut binding = crate::server::acp_events::BindingRetirement::prepare_captured(
            &owner,
            target,
            &row,
            native.storage(),
        )?;
        // Refuse before arming a new selection or retiring a worker not already cancelled.
        let attempt = match crate::session::config::enforce_sandbox(row.is_sandboxed()) {
            Ok(()) => {
                let mut attempt = None;
                let store: &dyn crate::session::SessionStore = &native;
                // Arming the selection changes metadata, not lifecycle status. Replaying
                // the stored Idle here would drop a still-owned Starting before takeover.
                store.commit_metadata(&mut |rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == prepare_id)
                        .ok_or(crate::session::SessionGone)?;
                    anyhow::ensure!(
                        checked.matches(row, storage)?,
                        crate::session::LifecycleReservationError::Superseded
                    );
                    attempt = Some(match (&recovery, row.prepared_acp_retry()) {
                        (None, Some(prepared)) => prepared.clone(),
                        _ => row.arm_acp_establishment(native.storage(), recovery.as_ref())?,
                    });
                    Ok(())
                })?;
                let attempt = attempt.ok_or_else(|| {
                    anyhow::anyhow!("native establishment mutation was not applied")
                })?;
                row = native
                    .load()?
                    .into_iter()
                    .find(|row| row.id == prepare_id)
                    .ok_or(crate::session::SessionGone)?;
                Ok(Arc::new(attempt))
            }
            // Cancellation already started retirement. Settle its exact original and ACK
            // without replacing the selected conversation or starting a new worker.
            Err(error) if cancelled_producer.is_some() => Err(error),
            Err(error) => return Err(error),
        };
        binding.promote(&row, native.storage())?;
        owner
            .acp_supervisor
            .register_delegated_binding_retirement(&binding.target, binding.checkpoint.clone())?;
        Ok((native, binding, attempt))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let (native, binding, attempt) = prepared.map_err(|error| {
        restart_retirement_error("restart native retirement preparation", &error)
    })?;
    let terminal = if let Some(terminal) = resuming_terminal {
        terminal
    } else {
        let (carried, assigned) = match &binding.target.lease {
            Some(original) => state.acp_supervisor.take_unconsumed_prompts(original).await,
            None => (Vec::new(), false),
        };
        let handoff = !carried.is_empty() && !assigned;
        restart.carried().extend(carried);
        if handoff {
            crate::acp::runner_lifecycle::StopTerminal::Handoff
        } else {
            crate::acp::runner_lifecycle::StopTerminal::Publish
        }
    };
    state
        .acp_supervisor
        .shutdown_and_wait_for_restart(
            &id,
            &binding.target,
            std::time::Duration::from_secs(5),
            restart,
            terminal,
            preserve_legacy_quota,
        )
        .await
        .map_err(|error| restart_supervisor_error_response("restart shutdown failed", &error))?;
    let owner = state.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use crate::session::SessionStore as _;
        let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
        let delegated = || {
            binding
                .target
                .lease
                .as_ref()
                .is_none_or(|lease| lease.retirement().binding_checkpoint_delegated())
        };
        anyhow::ensure!(delegated(), SupervisorError::TeardownPending(id.clone()));
        let row = native
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            row.terminal_handoff.is_none(),
            crate::session::LifecycleReservationError::Superseded
        );
        binding.commit_under_native_lock(&native)?;
        native
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(delegated(), SupervisorError::TeardownPending(id.clone()));
        owner
            .acp_supervisor
            .acknowledge_retirement(&binding.target)?;
        Ok(())
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map_err(|error| restart_retirement_error("restart native retirement checkpoint", &error))?;
    attempt.map_err(|error| restart_retirement_error("restart refused", &error))
}

fn restart_retirement_error(context: &str, error: &anyhow::Error) -> Response {
    use crate::acp::establishment::EstablishmentRefusal;
    use crate::session::LifecycleReservationError;

    tracing::warn!(target: "http.api.acp", context, error = ?error, "restart did not complete");
    let response = if matches!(
        error.downcast_ref::<LifecycleReservationError>(),
        Some(LifecycleReservationError::Superseded)
    ) || matches!(
        error.downcast_ref::<SupervisorError>(),
        Some(SupervisorError::Superseded(_))
    ) {
        Some((
            StatusCode::CONFLICT,
            "The session changed before the agent restart finished. Check the session before trying again.",
        ))
    } else if matches!(
        error.downcast_ref::<EstablishmentRefusal>(),
        Some(EstablishmentRefusal::Superseded)
    ) {
        Some((
            StatusCode::CONFLICT,
            "The conversation changed. Review it before trying again.",
        ))
    } else if error.is::<crate::session::SessionCommitApplied>() {
        Some((
            StatusCode::SERVICE_UNAVAILABLE,
            "The restart may have changed the session. Check the session before trying again.",
        ))
    } else {
        None
    };
    if let Some((status, message)) = response {
        return (
            status,
            Json(serde_json::json!({ "error": "restart_recovery_refused", "message": message })),
        )
            .into_response();
    }
    if let Some(error) = error.downcast_ref::<SupervisorError>() {
        return restart_supervisor_error_response(context, error);
    }
    if error.is::<crate::process::worker_registry::RegistryBusy>() {
        return restart_busy_response();
    }
    native_retirement_error(context, error)
}

fn native_retirement_error(context: &str, error: &anyhow::Error) -> Response {
    if let Some(error) = error.downcast_ref::<SupervisorError>() {
        return supervisor_error_response(context, error);
    }
    if let Some(refusal) = error.downcast_ref::<crate::acp::establishment::EstablishmentRefusal>() {
        return supervisor_error_response(context, &(*refusal).into());
    }
    if error.is::<crate::session::SessionCommitApplied>() {
        tracing::warn!(context, error = ?error, "restart change applied but not confirmed");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "The restart may have changed the session. Check the session before trying again.",
        )
            .into_response();
    }
    launch_error_response(context, error)
}

async fn validate_restart_agent(
    state: &AppState,
    instance: &crate::session::Instance,
    agent: &str,
) -> Result<(), Response> {
    if !state
        .acp_supervisor
        .agent_is_valid_switch_target(agent, &instance.source_profile, instance.repo_config_path())
        .await
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("unknown structured view agent: {agent}"),
        )
            .into_response());
    }
    if !super::super::agent_policy().await.allows(agent) {
        return Err(restart_supervisor_error_response(
            "restart refused",
            &SupervisorError::AgentNotAllowed(agent.to_string()),
        ));
    }
    Ok(())
}

async fn begin_stop_effects(
    state: &AppState,
    id: &str,
) -> crate::acp::supervisor::StopRequestGuard {
    let request = state
        .acp_supervisor
        .begin_stop_request(id, "user_stopped", None, false)
        .await;
    state.acp_supervisor.cancel_restart_request(id).await;
    request
}

/// Stop the structured worker. `?if_turn_seq=n` stops only while the turn that
/// began at event `n` is still running; otherwise it is a 409 `stale_target`.
pub async fn shutdown_acp(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(condition): axum::extract::Query<TurnCondition>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    // Runtime-owned work retains stop admission and retirement after HTTP cancellation.
    let work = state.runtime.work.clone();
    match work
        .run("server.acp.user_stop", async move {
            let Some(cached) = find_instance(&state, &id).await else {
                return session_not_found();
            };
            let persisted = match crate::server::api::load_persisted_instance(
                &state,
                &cached.source_profile,
                &id,
            )
            .await
            {
                Ok(Some(persisted)) => persisted,
                Ok(None) => return session_not_found(),
                Err(response) => return response,
            };
            if !persisted.is_structured() {
                return not_structured_response();
            }
            let _namespace = state.profile_namespace.read().await;
            if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            // A conditional stop claims its turn under the submission guard, as
            // `POST /stop` does, so a named cancel that holds the guard is never
            // answered `cancelling` by a claim that may yet be refused.
            let conditional = condition.if_turn_seq.is_some();
            let held = if conditional {
                let Some(held) = state
                    .session_service
                    .prompt_submission_for_session(&id)
                    .await
                else {
                    return session_not_found();
                };
                Some(held)
            } else {
                None
            };
            let stop_claim = match claim_turn_for_stop(&state, &id, condition.if_turn_seq).await {
                Ok(claim) => claim,
                Err(resp) => return resp,
            };
            // Cancelling pending launches and restarts cannot be undone. A conditional
            // stop leaves that to its retirement, which runs after the worker capture
            // has confirmed the turn, so a refused stop cancels nothing.
            let (_stop_request, cancelled_target) = if conditional {
                (None, false)
            } else {
                let request = begin_stop_effects(&state, &id).await;
                let cancelled = request.cancelled_target();
                (Some(request), cancelled)
            };
            let submission = match held {
                Some(held) => Some(held),
                None => {
                    state
                        .session_service
                        .prompt_submission_for_session(&id)
                        .await
                }
            };
            let Some(_submission) = submission else {
                return if cancelled_target {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    session_not_found()
                };
            };
            let lock = state.instance_lock(&id).await;
            let _guard = lock.lock().await;
            let Some(instance) = find_instance(&state, &id).await else {
                return if cancelled_target {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    session_not_found()
                };
            };
            if !instance.is_structured() {
                return not_structured_response();
            }
            // A newer turn may have replaced the claimed one.
            if !stop_claim.holds() {
                return stale_target_response(&state, &id).await;
            }
            match Box::pin(stop_structured_with_commit(
                &state,
                instance.source_profile,
                &id,
                StructuredStopTarget::Session {
                    turn: stop_claim.probe(),
                    highest_seq: None,
                },
                None,
            ))
            .await
            {
                Ok(()) => {
                    stop_claim.keep();
                    tracing::info!(
                        target: "session.stop",
                        session = %id,
                        view = "structured",
                        "session stopped"
                    );
                    StatusCode::NO_CONTENT.into_response()
                }
                Err(response) if cancelled_target && response.status() == StatusCode::NOT_FOUND => {
                    StatusCode::NO_CONTENT.into_response()
                }
                Err(response) => response,
            }
        })
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// Stop one registry-backed worker, not a Session without a worker.
pub async fn stop_acp_worker(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<StopAcpWorkerBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = crate::process::worker_registry::validate_session_id(&id) {
        return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
    }
    let work = state.runtime.work.clone();
    match work
        .run(
            "server.acp.stop_worker",
            stop_acp_worker_inner(state, id, body),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn stop_acp_worker_inner(
    state: Arc<AppState>,
    id: String,
    body: StopAcpWorkerBody,
) -> Response {
    use crate::acp::runner_lifecycle::RunnerIdentity;
    use crate::process::worker_registry;
    use std::time::Duration;

    let _namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let probe_id = id.clone();
    let record = tokio::task::spawn_blocking(move || worker_registry::load_strict(&probe_id)).await;
    let record = match record {
        Ok(Ok(Some(record))) => record,
        Ok(Ok(None))
            if state.acp_supervisor.worker_state(&id).await
                == crate::daemon::AcpWorkerState::Absent =>
        {
            return Json(StopAcpWorkerReceipt::Absent { session_id: id }).into_response();
        }
        Ok(Ok(None)) => {
            return worker_stop_refused("Worker ownership is not available; nothing changed");
        }
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "worker selection refused");
            return worker_stop_refused("Worker ownership could not be read; nothing changed");
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let runner = RunnerIdentity::from_record(&record);
    let Some(profile) = record.source_profile else {
        return worker_stop_refused("Worker has no verified Session profile; nothing changed");
    };
    if record.session_id != id
        || runner.pid == 0
        || runner.generation == 0
        || runner.birth_fingerprint.is_none()
    {
        return worker_stop_refused("Worker identity could not be verified; nothing changed");
    }

    let bound = match state.bind_profile_for_retirement(profile.clone()).await {
        Ok(bound) => bound,
        Err(error) => {
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "worker profile could not be bound");
            return worker_stop_refused("Worker profile could not be verified; nothing changed");
        }
    };
    drop(_namespace);
    if state.shutdown.is_cancelled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Some(profile_retention) = bound.retain_for_worker(&state) else {
        return crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::LifecycleLocked,
            "The Profile catalogue is busy; nothing changed",
        );
    };

    let Some(_submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return worker_stop_refused("Worker has no matching Session; nothing changed");
    };
    let lock = state.instance_lock(&id).await;
    let _guard = lock.lock().await;
    {
        let instances = state.instances.read().await;
        let mut exact = instances.iter().filter(|row| row.id == id);
        if !exact
            .next()
            .is_some_and(|row| row.is_structured() && row.source_profile == profile)
            || exact.next().is_some()
        {
            return worker_stop_refused(
                "Worker has no unique matching Structured Session; nothing changed",
            );
        }
    }

    let selected = StructuredStopTarget::Worker {
        runner,
        term_grace: Duration::from_secs(body.timeout_secs),
        worker_only: body.worker_only,
        storage: bound.storage,
        profile_retention,
    };
    match stop_structured_with_commit(&state, profile, &id, selected, None).await {
        Ok(()) => Json(StopAcpWorkerReceipt::Stopped {
            session_id: id,
            pid: runner.pid,
        })
        .into_response(),
        Err(response) => response,
    }
}

/// One `GET /api/acp/agents` entry; `name` is a valid switch-agent target.
#[derive(Debug, Serialize)]
pub struct AcpAgentInfo {
    pub name: String,
    pub description: String,
    pub command: String,
    #[serde(skip_serializing_if = "crate::agents::AgentLifecycle::is_active")]
    pub lifecycle: crate::agents::AgentLifecycle,
}

/// Built-in ACP registry entries the operator policy permits.
pub async fn list_acp_agents(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let registry = state.acp_supervisor.registry_snapshot().await;
    let policy = super::super::agent_policy().await;
    Json(acp_agent_entries(&registry, &policy)).into_response()
}

fn acp_agent_entries(
    registry: &crate::acp::AgentRegistry,
    policy: &crate::acp::agent_policy::AgentPolicy,
) -> Vec<AcpAgentInfo> {
    let mut entries: Vec<AcpAgentInfo> = registry
        .list()
        .into_iter()
        .filter(|(name, _)| policy.allows(name))
        .map(|(name, spec)| AcpAgentInfo {
            name: name.clone(),
            description: spec.description.clone(),
            command: spec.command.clone(),
            lifecycle: crate::agents::registry_lifecycle(name),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// `GET /api/acp/launches`: how this Daemon starts each agent it finds on `PATH`, whatever
/// the operator policy permits, and the version of each adapter it installs. In CityHall mode
/// only the local owner may read it.
pub async fn list_acp_launches(
    State(state): State<Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
) -> Response {
    if !authorize(principal.as_deref(), Capability::RuntimeReadInCityHall) {
        if let Some(resp) = cityhall_block(&state) {
            return resp;
        }
    }
    let registry = state.acp_supervisor.registry_snapshot().await;
    let launches = tokio::task::spawn_blocking(move || {
        let path_tools = registry
            .agents
            .iter()
            .filter_map(|(id, row)| Some((id.clone(), PathLaunch::of(&row.spec)?)))
            .collect();
        AcpLaunches {
            path_tools,
            core_pins: core_pins(),
        }
    });
    match launches.await {
        Ok(launches) => Json(launches).into_response(),
        Err(e) => {
            tracing::error!(target: "http.api.acp", "looking up what agents launch failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET /api/acp/option-catalog`: config options each agent last advertised.
pub async fn get_option_catalog() -> impl IntoResponse {
    let catalog = tokio::task::spawn_blocking(crate::acp::option_catalog::load)
        .await
        .unwrap_or_default();
    Json(catalog).into_response()
}

/// Refuses a session no switch can work on, before anything of it is stopped.
fn ensure_switchable(instance: &crate::session::Instance, what: &str) -> Result<(), SwitchRefused> {
    let left = Left::On(what);
    if !instance.is_structured() {
        return Err(SwitchRefused::not_structured(left));
    }
    if instance.terminal_handoff.is_some() {
        return Err(SwitchRefused::new(
            left,
            StatusCode::CONFLICT,
            "handoff_pending",
            "because it is moving to the terminal view. Switch again if it comes back.",
        ));
    }
    instance
        .ensure_startable()
        .map_err(|blocked| SwitchRefused::blocked(left, blocked))?;
    ensure_sandbox_policy(instance, what)?;
    if !instance.launch_is_finalized() {
        return Err(SwitchRefused::new(
            left,
            StatusCode::CONFLICT,
            "creation_not_finalized",
            "because it is still being created. Switch again once it has started.",
        ));
    }
    Ok(())
}

fn ensure_sandbox_policy(
    instance: &crate::session::Instance,
    what: &str,
) -> Result<(), SwitchRefused> {
    crate::session::config::enforce_sandbox(instance.is_sandboxed())
        .map_err(|error| SwitchRefused::sandbox_policy(&instance.id, Left::On(what), &error))
}

/// [`refuse_if_stored_row_shelved`] for a switch.
async fn ensure_stored_row_startable(
    state: &AppState,
    instance: &crate::session::Instance,
    left: Left<'_>,
) -> Result<(), SwitchRefused> {
    crate::server::api::load_persisted_instance(state, &instance.source_profile, &instance.id)
        .await
        .map_err(|_| {
            SwitchRefused::failed(
                &instance.id,
                left,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "read its session data",
                "loading the stored session failed, as logged just before",
            )
        })?
        .ok_or_else(SwitchRefused::gone)?
        .ensure_startable()
        .map_err(|blocked| SwitchRefused::blocked(left, blocked))
}

/// Validate a switch target before the current worker is torn down, returning
/// the agent the session is switching away from.
async fn check_switch_target(
    state: &AppState,
    instance: &crate::session::Instance,
    target: &str,
) -> Result<String, SwitchRefused> {
    let left = Left::On("agent");
    if !state
        .acp_supervisor
        .agent_is_valid_switch_target(
            target,
            &instance.source_profile,
            instance.repo_config_path(),
        )
        .await
    {
        return Err(SwitchRefused::new(
            left,
            StatusCode::BAD_REQUEST,
            "unknown_agent",
            format!("because AoE knows no agent named {target}. Choose another agent."),
        ));
    }
    if !super::super::agent_policy().await.allows(target) {
        return Err(SwitchRefused::new(
            left,
            StatusCode::FORBIDDEN,
            "agent_not_allowed",
            format!(
                "because {target} is not in `allowed_agents` in the `[acp]` config. Choose \
                 another agent, or ask the operator to allow it."
            ),
        ));
    }
    let from_agent = pick_agent(state, instance, instance.agent_name.as_deref()).await;
    if from_agent == target {
        return Err(SwitchRefused::already_on("agent_unchanged", target));
    }
    Ok(from_agent)
}

/// How long the agent of a switch may take to open its conversation. `session/load` replays a
/// long one, so this ends only an agent that hangs.
const SWITCH_START_LIMIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Waits until the agent of a switch runs, and returns the conversation it opened. Answering
/// `initialize` is not enough: a missing sign-in shows only after it.
async fn agent_started(
    state: &AppState,
    id: &str,
    started: tokio::sync::oneshot::Receiver<crate::acp::runner_lifecycle::SwitchStart>,
) -> Result<crate::acp::runner_lifecycle::SwitchConversation, SupervisorError> {
    let start = tokio::select! {
        biased;
        start = started => start,
        // As after a crash, the next Daemon stops the agent and goes back.
        () = state.shutdown.cancelled() => return Err(SupervisorError::spawn_cancelled(id)),
        () = tokio::time::sleep(SWITCH_START_LIMIT) => {
            return Err(SupervisorError::Acp(AcpError::SessionTimedOut));
        }
    };
    match start {
        Ok(Ok(conversation)) => Ok(conversation),
        _ if crate::process::worker_registry::stop_requested(id) => {
            Err(SupervisorError::spawn_cancelled(id))
        }
        Ok(Err(Some(error))) => Err(SupervisorError::Acp(error)),
        // Stopped or replaced.
        Ok(Err(None)) | Err(_) => Err(SupervisorError::spawn_cancelled(id)),
    }
}

/// Ends the turn of a message that came in while a failed switch waited for its agent. The error
/// that would have ended it is only in the answer of the switch.
async fn end_unanswered_turn(state: &AppState, id: &str) {
    let supervisor = &state.acp_supervisor;
    if supervisor.current_lease(id).is_some() {
        return;
    }
    let control = state.session_service.fold_control_state(id).await;
    if let Ok(control) = control {
        if control.turn_active {
            supervisor.publish_stopped_if_seq(id, "delivery_failed", control.last_seq);
        }
    }
}

/// Confirms the attested conversation and its atomically committed sandbox.
async fn complete_switch(
    state: &Arc<AppState>,
    store: Arc<crate::server::session_store::NativeSessionStore>,
    lease: &crate::acp::runner_lifecycle::Lease,
    attempt: crate::acp::establishment::AttemptId,
    conversation: String,
    container: Option<crate::server::acp_sandbox::UnsavedContainer>,
) -> anyhow::Result<crate::server::acp_sandbox::LaunchExclusion> {
    use crate::acp::establishment::AcpEstablishment;
    use crate::session::SessionStore;
    let id = lease.session_id().to_owned();
    let exclusion =
        crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true).await?;
    anyhow::ensure!(
        state.acp_supervisor.current_lease(&id).as_ref() == Some(lease),
        crate::session::LifecycleReservationError::Superseded
    );
    tokio::task::spawn_blocking(move || {
        let _lifecycle = store.storage().acquire_instance_lifecycle_lock(&id)?;
        let rows = store.load()?;
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or(crate::session::SessionGone)?;
        row.ensure_startable()?;
        anyhow::ensure!(
            row.is_structured()
                && row.terminal_handoff.is_none()
                && row.acp_establishment
                    == Some(AcpEstablishment::Applied {
                        attempt_id: attempt
                    })
                && row.acp_session_id.as_deref() == Some(conversation.as_str()),
            crate::session::LifecycleReservationError::Superseded
        );
        if let Some(container) = &container {
            anyhow::ensure!(
                container.matches_committed(row),
                crate::session::LifecycleReservationError::Superseded
            );
        }
        Ok(exclusion)
    })
    .await?
}

/// Runs a switch as work of the Daemon. A client that disconnects drops its request, which must
/// not leave the switch between two agents.
async fn run_switch<Answer: IntoResponse + Send + 'static>(
    state: &AppState,
    what: &str,
    // Boxed: it runs near the thread stack limit.
    switch: futures_util::future::BoxFuture<'static, Result<Answer, SwitchRefused>>,
) -> Response {
    use crate::runtime_work::RuntimeWorkError::{Interrupted, ShuttingDown};
    match state.runtime.work.run("server.acp.switch", switch).await {
        Ok(answer) => answer.into_response(),
        Err(ShuttingDown) => SwitchRefused::new(
            Left::On(what),
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting_down",
            "because the Daemon is stopping. Switch again once it runs.",
        )
        .into_response(),
        Err(Interrupted) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// A switch in the caller's own future, which the end of the Daemon is told by dropping.
#[cfg(test)]
pub(crate) async fn switch_for_test(
    state: Arc<AppState>,
    id: String,
    what: &str,
    pick: &str,
) -> Response {
    if what == "agent" {
        let body = serde_json::from_value(serde_json::json!({ "target": pick })).unwrap();
        Box::pin(switch_agent(state, id, Ok(Json(body))))
            .await
            .into_response()
    } else {
        let body = serde_json::from_value(serde_json::json!({ "provider": pick })).unwrap();
        Box::pin(switch_provider(state, id, Ok(Json(body))))
            .await
            .into_response()
    }
}

/// An explicit backend handoff consents to a new destination conversation,
/// never to resuming the previous backend's native session under another agent.
async fn prepare_agent_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    expected: crate::session::Instance,
    target: String,
    model: Option<String>,
) -> anyhow::Result<Arc<crate::acp::establishment::EstablishmentAttempt>> {
    use crate::session::SessionStore;
    tokio::task::spawn_blocking(move || {
        let _lifecycle = store
            .storage()
            .acquire_instance_lifecycle_lock(&expected.id)?;
        let source = crate::acp::state::NativeBindingState::capture(&expected);
        let context = crate::acp::state::NativeEventContext::capture(&expected, store.storage())?;
        let mut prepared = None;
        store.commit(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == expected.id)
                .ok_or(crate::session::SessionGone)?;
            row.ensure_startable()?;
            anyhow::ensure!(
                row.is_structured()
                    && row.launch_is_finalized()
                    && row.terminal_handoff.is_none()
                    && source.matches(row)
                    && row.acp_establishment == expected.acp_establishment
                    && context
                        == crate::acp::state::NativeEventContext::capture(row, store.storage())?,
                crate::session::LifecycleReservationError::Superseded
            );
            prepared =
                Some(row.arm_acp_agent_switch(store.storage(), &target, model.as_deref())?);
            Ok(())
        })?;
        prepared
            .map(Arc::new)
            .ok_or_else(|| anyhow::anyhow!("backend switch establishment was not committed"))
    })
    .await?
}

/// Move a structured session to another ACP backend, keeping the transcript.
/// `before_seq` lets the client's context primer exclude the handoff event.
pub async fn switch_acp_agent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SwitchAgentRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    run_switch(
        &state.clone(),
        "agent",
        Box::pin(switch_agent(state, id, req)),
    )
    .await
}

async fn switch_agent(
    state: Arc<AppState>,
    id: String,
    req: Result<Json<SwitchAgentRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SwitchAgentResponse>, SwitchRefused> {
    let Json(req) = req.map_err(|error| SwitchRefused::invalid_body("agent", &error))?;
    let target = req.target.trim().to_string();
    if target.is_empty() {
        return Err(SwitchRefused::new(
            Left::On("agent"),
            StatusCode::BAD_REQUEST,
            "target_required",
            "because no agent was named. Name the agent to switch to.",
        ));
    }
    let _switch_request = state
        .acp_supervisor
        .begin_switch_request(&id)
        .map_err(|error| SwitchRefused::start_failed(&id, "agent", &error))?;
    let exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
        .await
        .map_err(|_| SwitchRefused::gone())?;
    let instance = find_instance(&state, &id)
        .await
        .ok_or_else(SwitchRefused::gone)?;
    ensure_switchable(&instance, "agent")?;
    let from_agent = check_switch_target(&state, &instance, &target).await?;
    ensure_switch_resolved(&instance, "agent")?;
    refuse_switch_before_stop(&instance, &target, None).await?;
    let (native, exclusion) =
        switch_store_for(&state, &instance, exclusion, Left::On("agent")).await?;
    let exclusion = crate::server::acp_sandbox::admit_sandbox_launch(
        native,
        instance.clone(),
        exclusion,
        (Some(target.clone()), None),
        Vec::new(),
    )
    .await
    .map_err(|error| SwitchRefused::undone(&id, "agent", &error))?;
    ensure_sandbox_policy(&instance, "agent")?;
    let before_seq = state
        .acp_event_store
        .highest_seq(&id)
        .map_err(|_| SwitchRefused::response(super::prompt::control_state_unavailable()))?;
    let mut before = BeforeSwitch::capture(&state, &instance).await;
    let mut refused = false;
    let switched = Box::pin(launch_switch(
        &state,
        &mut before,
        instance,
        exclusion,
        &target,
        None,
        req.model.clone(),
        None,
        None,
        &mut refused,
        None,
    ))
    .await;
    let (_, _exclusion) = match switched {
        Ok(done) => done,
        Err(error) => {
            before.rollback(&state, "agent", &target).await;
            return Err(error);
        }
    };
    crate::telemetry::consent::bump(&state.telemetry_structured.agent_switches);

    let reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("manual")
        .to_string();
    tracing::info!(
        target: "acp.switch",
        session = %id,
        from = %from_agent,
        to = %target,
        reason = %reason,
        "agent switched"
    );
    let switch_seq =
        state
            .acp_supervisor
            .publish_agent_switched(&id, from_agent, target.clone(), reason);

    Ok(Json(SwitchAgentResponse {
        session_id: id.clone(),
        agent: target.clone(),
        before_seq,
        switch_seq,
        status: "running".to_string(),
    }))
}

/// The session before a switch.
struct BeforeSwitch {
    row: crate::session::Instance,
    /// Whether it had an agent running, which a switch that fails starts again.
    ran: bool,
    retiring: bool,
    attempt: Option<crate::acp::establishment::AttemptId>,
    /// The lifecycle generation at which the switch consumed the stop of a stopped session,
    /// and the stop intent it had.
    resumed: Option<(u64, Option<crate::process::worker_registry::StopIntent>)>,
}

impl BeforeSwitch {
    async fn capture(state: &AppState, row: &crate::session::Instance) -> Self {
        let worker = state.acp_supervisor.worker_state(&row.id).await;
        Self {
            ran: worker != crate::daemon::AcpWorkerState::Absent && !Self::stopped(row),
            row: row.clone(),
            retiring: false,
            attempt: None,
            resumed: None,
        }
    }

    fn stopped(row: &crate::session::Instance) -> bool {
        row.status == crate::session::Status::Stopped || row.is_idle_dormant()
    }

    fn ask_back(&self, state: &AppState) {
        if self.ran && self.retiring && !switch_stopped(state, &self.row.id) {
            state.acp_supervisor.request_respawn(&self.row.id);
        }
    }

    async fn rollback(self, state: &Arc<AppState>, what: &str, agent: &str) {
        let id = &self.row.id;
        if state.shutdown.is_cancelled() {
            return;
        }
        if switch_stopped(state, id) {
            return;
        }
        let restored = find_instance(state, id).await.is_some_and(|row| {
            row.created_at == self.row.created_at
                && row.lifecycle_generation
                    == self
                        .resumed
                        .as_ref()
                        .map_or(self.row.lifecycle_generation, |(generation, _)| *generation)
                && row.is_structured()
                && row.agent_name == self.row.agent_name
                && row.agent_provider == self.row.agent_provider
                && (row.require_resolved_acp_selection().is_ok()
                    || row.staged_sandbox_switch.as_ref().is_some_and(|stage| {
                        Some(stage.attempt.id) == self.attempt
                            && matches!(
                                stage.phase,
                                crate::acp::establishment::SandboxSwitchPhase::Restored
                                    | crate::acp::establishment::SandboxSwitchPhase::Refused
                            )
                            && stage.prior_pin == self.row.sandbox_pin
                            && stage.prior_pin == row.sandbox_pin
                            && row.unsaved_container.as_deref() == Some(stage.label.as_str())
                            && row.matches_restored_acp_establishment(&stage.attempt)
                    }))
        });
        if !restored {
            return;
        }
        if what == "agent" {
            if let Some(row) = state
                .instances
                .write()
                .await
                .iter_mut()
                .find(|row| row.id == *id)
            {
                row.forget_switch_admission(agent);
            }
        }
        self.ask_back(state);
        if let Some((generation, intent)) = self.resumed {
            crate::server::session_store::put_stop_back(state, self.row, generation, intent).await;
        }
    }
}

fn switch_stopped(state: &AppState, id: &str) -> bool {
    state.acp_supervisor.stop_in_flight(id) || crate::process::worker_registry::stop_requested(id)
}

fn same_switch_source(left: &crate::session::Instance, right: &crate::session::Instance) -> bool {
    left.created_at == right.created_at
        && left.lifecycle_generation == right.lifecycle_generation
        && left.source_profile == right.source_profile
        && left.agent_model == right.agent_model
        && left.acp_establishment == right.acp_establishment
        && crate::acp::state::NativeBindingState::capture(left).matches(right)
}

async fn reserve_switch(
    state: &Arc<AppState>,
    before: &mut BeforeSwitch,
    instance: crate::session::Instance,
    what: &str,
) -> Result<
    (
        crate::session::Instance,
        crate::acp::supervisor::ResumeReservation,
    ),
    SwitchRefused,
> {
    use crate::acp::supervisor::ResumeKind;
    let id = instance.id.clone();
    let kind = if what == "agent" || instance.acp_session_id.is_none() {
        ResumeKind::SpawnFirst
    } else {
        ResumeKind::Spawn
    };
    let intent = crate::process::worker_registry::stop_intent(&id)
        .ok()
        .flatten();
    let (instance, reservation) =
        crate::server::api::sessions::resume_structured_stop_deferred(state, instance, Some(kind))
            .await
            .map_err(|refused| SwitchRefused::not_woken(&id, what, &refused))?;
    let reservation = if let Some(reservation) = reservation {
        before.resumed = Some((instance.lifecycle_generation, intent));
        reservation
    } else {
        let retired = async {
            let target = state.acp_supervisor.capture_retirement(&id)?;
            before.retiring = true;
            if let Some(lease) = &target.lease {
                lease.mark_switch_predecessor();
            }
            crate::server::acp_events::retire_native_worker(
                state,
                &id,
                target,
                std::time::Duration::from_secs(5),
            )
            .await
        }
        .await;
        if let Err(error) = retired {
            let error = error
                .downcast::<SupervisorError>()
                .unwrap_or_else(|error| SupervisorError::Acp(AcpError::Spawn(error.to_string())));
            return Err(SwitchRefused::not_stopped(
                &id,
                Left::On(what),
                "worker_not_stopped",
                &error,
            ));
        }
        if state.acp_supervisor.worker_state(&id).await != crate::daemon::AcpWorkerState::Absent {
            return Err(SwitchRefused::not_stopped(
                &id,
                Left::On(what),
                "worker_not_stopped",
                &SupervisorError::TeardownPending(id.clone()),
            ));
        }
        state
            .acp_supervisor
            .reserve_spawn(
                &id,
                kind,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
            .map_err(|error| SwitchRefused::start_failed(&id, what, &error))?
    };
    let refreshed = find_instance(state, &id)
        .await
        .filter(|row| {
            same_switch_source(&instance, row) && row.project_path == instance.project_path
        })
        .ok_or_else(|| SwitchRefused::changed(what))?;
    Ok((refreshed, reservation))
}

/// [`launch_store_for`] for a switch that left the session as `left` says.
async fn switch_store_for(
    state: &Arc<AppState>,
    instance: &crate::session::Instance,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
    left: Left<'_>,
) -> Result<
    (
        Arc<crate::server::session_store::NativeSessionStore>,
        crate::server::acp_sandbox::LaunchExclusion,
    ),
    SwitchRefused,
> {
    crate::server::session_store::NativeSessionStore::open_for_launch(
        state.clone(),
        instance,
        exclusion,
    )
    .await
    .map_err(|error| SwitchRefused::unfinished(&instance.id, left, &error))
}

/// The refusal of a switch whose container the runtime cannot keep, or for which AoE cannot
/// tell, while the worker still runs. Any other failure is left to the launch to report.
async fn refuse_switch_before_stop(
    instance: &crate::session::Instance,
    agent: &str,
    provider: Option<&str>,
) -> Result<(), SwitchRefused> {
    let row = instance.clone();
    let (agent, picked) = (agent.to_owned(), provider.map(str::to_owned));
    let checked = tokio::task::spawn_blocking(move || {
        row.ensure_switch_keeps_container(&agent, picked.as_deref())
    })
    .await;
    let Ok(Err(error)) = checked else {
        return Ok(());
    };
    use crate::containers::error::DockerError::*;
    if matches!(
        error.downcast_ref(),
        Some(
            NotInstalled
                | DaemonNotRunning
                | PermissionDenied
                | ContainerKept(_)
                | CannotReplace(_)
                | CannotCreateSwitchSandbox
                | ProviderInputUnknown { .. }
        )
    ) {
        let what = provider.map_or("agent", |_| "provider");
        return Err(SwitchRefused::undone(&instance.id, what, &error));
    }
    Ok(())
}

/// Refuses `provider` unless it is one of `providers`, those `agent` declares.
fn check_declared_provider(
    agent: &str,
    provider: &str,
    providers: &[aoe_plugin_api::agent_integration::AgentProvider],
) -> Result<(), SwitchRefused> {
    let left = Left::On("provider");
    if providers.is_empty() {
        return Err(SwitchRefused::new(
            left,
            StatusCode::CONFLICT,
            "provider_switch_unsupported",
            format!("because {agent} has no other providers. Switch the agent instead."),
        ));
    }
    if !providers.iter().any(|declared| declared.id == provider) {
        let ids: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
        return Err(SwitchRefused::new(
            left,
            StatusCode::BAD_REQUEST,
            "unknown_provider",
            format!(
                "because {agent} has no provider named {provider:?}. Choose one of these: {}.",
                ids.join(", ")
            ),
        ));
    }
    Ok(())
}

/// Pin the provider default explicitly so a loaded transcript cannot restore
/// a model id that belongs to the previous provider.
async fn persist_provider_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    expected: &crate::session::Instance,
    provider: &str,
    model: Option<&str>,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
) -> anyhow::Result<(
    crate::server::acp_sandbox::LaunchExclusion,
    Arc<crate::acp::establishment::EstablishmentAttempt>,
)> {
    use crate::session::SessionStore;
    let expected = expected.clone();
    let provider = provider.to_owned();
    let model = model.map(str::to_owned);
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let _lifecycle = store
            .storage()
            .acquire_instance_lifecycle_lock(&expected.id)?;
        let source = crate::acp::state::NativeBindingState::capture(&expected);
        let mut prepared = None;
        store.commit(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == expected.id)
                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_generation == expected.lifecycle_generation
                    && row.title == expected.title
                    && row.agent_model == expected.agent_model
                    && source.matches(row)
                    && row.acp_establishment == expected.acp_establishment
                    && row.is_structured()
                    && row.launch_is_finalized()
                    && row.terminal_handoff.is_none(),
                crate::session::LifecycleReservationError::Superseded
            );
            row.ensure_startable()?;
            prepared =
                Some(row.arm_acp_provider_switch(store.storage(), &provider, model.as_deref())?);
            Ok(())
        })?;
        let attempt = prepared
            .ok_or_else(|| anyhow::anyhow!("provider switch establishment was not committed"))?;
        Ok((exclusion, Arc::new(attempt)))
    })
    .await?
}

/// Switch a structured session to one of its agent's declared providers.
pub async fn switch_acp_provider(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SwitchProviderRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    run_switch(
        &state.clone(),
        "provider",
        Box::pin(switch_provider(state, id, req)),
    )
    .await
}

async fn switch_provider(
    state: Arc<AppState>,
    id: String,
    req: Result<Json<SwitchProviderRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SwitchProviderResponse>, SwitchRefused> {
    let Json(req) = req.map_err(|error| SwitchRefused::invalid_body("provider", &error))?;
    let provider = req.provider.trim().to_string();
    let switch_id = req
        .switch_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if uuid::Uuid::parse_str(&switch_id).is_err() {
        return Err(SwitchRefused::new(
            Left::On("provider"),
            StatusCode::BAD_REQUEST,
            "invalid_switch_id",
            "because switch_id must be a UUID.",
        ));
    }
    // Authorization is already enforced by the route. Resolve only session existence before
    // idempotency: mutable busy/provider/policy guards must not reject a recorded operation.
    if find_instance(&state, &id).await.is_none() {
        return Err(SwitchRefused::gone());
    }
    if let Some(recorded) = recorded_provider_switch(&state, &id, &provider, &switch_id).await? {
        return Ok(Json(recorded));
    }
    let request = state.acp_supervisor.begin_switch_request(&id);
    // Admission may have committed between the first read and acquisition of the guard.
    if let Some(recorded) = recorded_provider_switch(&state, &id, &provider, &switch_id).await? {
        return Ok(Json(recorded));
    }
    let _switch_request =
        request.map_err(|error| SwitchRefused::start_failed(&id, "provider", &error))?;
    let exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
        .await
        .map_err(|_| SwitchRefused::gone())?;
    let instance = find_instance(&state, &id)
        .await
        .ok_or_else(SwitchRefused::gone)?;
    ensure_switchable(&instance, "provider")?;
    // One resolved config picks the agent and its providers, as the session row does.
    let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        &instance.source_profile,
        instance.repo_config_path(),
    );
    let agents = crate::acp::AgentRegistry::with_defaults();
    let agent = crate::acp::pick_acp_agent_name(
        &agents,
        &config.session,
        &config.acp,
        &instance.tool,
        instance.agent_name.as_deref(),
    );
    let session = config.session;
    let providers =
        crate::plugin::agent_integration::session_agent_providers(&agent, None, &session);
    check_declared_provider(&agent, &provider, &providers)?;
    if instance.agent_provider.as_deref() == Some(provider.as_str()) {
        return Err(SwitchRefused::already_on("provider_unchanged", &provider));
    }
    ensure_switch_resolved(&instance, "provider")?;
    // The submission guard keeps new prompts out but does not wait for the
    // running one, and the shutdown below aborts it.
    refuse_while_working(&state, &id).await?;
    refuse_switch_before_stop(&instance, &agent, Some(&provider)).await?;
    let model = agents.provider_switch_model(&agent, &session);
    let mut before = BeforeSwitch::capture(&state, &instance).await;
    let mut refused = false;
    let mut progress = ProviderSwitchProgress::Preparing;
    let switched = Box::pin(switch_provider_checked(
        state.clone(),
        id.clone(),
        (agent.clone(), provider),
        &switch_id,
        model,
        (&mut before, &mut refused, &mut progress),
        exclusion,
    ))
    .await;
    if switched.is_err() && progress == ProviderSwitchProgress::Admitted {
        use crate::acp::provider_switch::ProviderSwitchCommand;
        if !switch_stopped(&state, &id) && !state.shutdown.is_cancelled() {
            let command = if refused {
                ProviderSwitchCommand::Refuse {
                    session_id: id.clone(),
                    switch_id,
                }
            } else {
                ProviderSwitchCommand::Fail {
                    session_id: id.clone(),
                    switch_id,
                }
            };
            if let Err(error) = state.acp_supervisor.provider_switch_command(command).await {
                tracing::warn!(target: "acp.switch", %error, "could not record failed provider switch");
            }
        }
        before.rollback(&state, "provider", &agent).await;
    }
    switched
}

/// Replays the original startup receipt with the current independent outcome. An operation
/// that never committed startup cannot manufacture a successful receipt on retry.
async fn recorded_provider_switch(
    state: &AppState,
    session: &str,
    provider: &str,
    switch_id: &str,
) -> Result<Option<SwitchProviderResponse>, SwitchRefused> {
    let record = state.acp_supervisor.provider_switch_lookup(session, switch_id, provider).await
        .map_err(|error| {
            if error.downcast_ref::<crate::acp::event_store::ProviderSwitchIdConflict>().is_some() {
                SwitchRefused::coded(Left::On("provider"), crate::daemon::ApiErrorCode::ProviderSwitchIdConflict,
                    "because this switch id already names a different Session or provider.")
            } else {
                SwitchRefused::response((StatusCode::SERVICE_UNAVAILABLE,
                    "Provider-switch status is unavailable; nothing was resubmitted. Retry the same operation id.").into_response())
            }
        })?;
    let Some(record) = record else {
        return Ok(None);
    };
    let outcome = record.outcome();
    if let Some(cached) = record.cached_legacy_switch_response {
        let mut response: SwitchProviderResponse = serde_json::from_value(cached).map_err(|_| {
            SwitchRefused::response((StatusCode::SERVICE_UNAVAILABLE,
                "Recorded provider-switch receipt is unavailable; inspect the outcome without resubmitting.").into_response())
        })?;
        response.outcome = Some(outcome);
        return Ok(Some(response));
    }
    if outcome.state.is_terminal() {
        return Err(SwitchRefused::response((StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "provider_switch_not_committed",
            "message": "This operation has no confirmed startup receipt. Inspect the Session's current provider; no switch was resubmitted.",
            "outcome": outcome,
        }))).into_response()));
    }
    Ok(Some(SwitchProviderResponse {
        session_id: session.to_owned(),
        provider: provider.to_owned(),
        model_cleared: false,
        status: "switching".to_owned(),
        context_reset: false,
        outcome: Some(outcome),
    }))
}

fn ensure_switch_resolved(row: &crate::session::Instance, what: &str) -> Result<(), SwitchRefused> {
    if row.staged_sandbox_switch.is_some() || row.unsaved_container.is_some() {
        return Err(SwitchRefused::new(
            Left::On(what), StatusCode::CONFLICT, "switch_in_progress",
            "because a previous sandbox switch has not settled. Inspect the Session before switching again.",
        ));
    }
    row.require_resolved_acp_selection().map_err(|error| {
        SwitchRefused::response(supervisor_error_response(
            &format!("{what} switch refused"),
            &error.into(),
        ))
    })
}

async fn refuse_while_working(state: &AppState, id: &str) -> Result<(), SwitchRefused> {
    let control = state
        .session_service
        .fold_control_state(id)
        .await
        .map_err(|_| SwitchRefused::response(super::prompt::control_state_unavailable()))?;
    if control.turn_active
        || control.native_autonomous_active
        || control.has_active_background_agent()
    {
        return Err(SwitchRefused::new(
            Left::On("provider"),
            StatusCode::CONFLICT,
            "turn_active",
            "because its agent is still working. Switch again once it has finished.",
        ));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum ProviderSwitchProgress {
    Preparing,
    Admitted,
    NativeCommitted,
}

#[allow(
    clippy::too_many_arguments,
    reason = "the switch carries independent admission, target and progress inputs"
)]
async fn launch_switch(
    state: &Arc<AppState>,
    before: &mut BeforeSwitch,
    instance: crate::session::Instance,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
    agent: &str,
    provider: Option<&str>,
    model: Option<String>,
    switch_id: Option<&str>,
    generation: Option<u64>,
    refused: &mut bool,
    progress: Option<&mut ProviderSwitchProgress>,
) -> Result<(bool, crate::server::acp_sandbox::LaunchExclusion), SwitchRefused> {
    use crate::server::acp_sandbox::{ensure_container_for_switch, LaunchExclusion};
    let agent_switch = provider.is_none();
    let what = if agent_switch { "agent" } else { "provider" };
    let id = instance.id.clone();
    ensure_switch_resolved(&instance, what)?;
    let (instance, mut reservation) = reserve_switch(state, before, instance, what).await?;
    if generation.is_some_and(|generation| generation != instance.lifecycle_generation) {
        return Err(SwitchRefused::changed(what));
    }
    let (native, exclusion) = switch_store_for(state, &instance, exclusion, Left::On(what)).await?;
    let (native, exclusion, attempt) = if let Some(provider) = provider {
        let native = native.switching_to(provider);
        let (exclusion, attempt) = persist_provider_switch(
            native.clone(),
            &instance,
            provider,
            model.as_deref(),
            exclusion,
        )
        .await
        .map_err(|error| SwitchRefused::undone(&id, what, &error))?;
        (native, exclusion, attempt)
    } else {
        let attempt =
            prepare_agent_switch(native.clone(), instance.clone(), agent.to_owned(), model)
                .await
                .map_err(|error| SwitchRefused::undone(&id, what, &error))?;
        (native, exclusion, attempt)
    };
    let attempt_id = attempt.id;
    before.attempt = Some(attempt_id);
    let lease = reservation.lease().clone();
    let producer = lease.producer_id();
    let mut admission = crate::acp::supervisor::LaunchAdmission {
        store: native.clone(),
        generation: instance.lifecycle_generation,
        establishment: Some(Arc::clone(&attempt)),
        namespace: Some(state.profile_namespace.clone()),
        native_scope: None,
    };
    let armed = match exclusion
        .prepare_native_establishment(&state.acp_supervisor, &mut admission, &mut reservation)
        .await
    {
        Ok(row) => row,
        Err(error) => {
            admission.release_unissued_selection(producer).await;
            return Err(SwitchRefused::start_failed(&id, what, &error));
        }
    };
    let ensured = if let Some(error) = preparation_fault(&id) {
        Err(error)
    } else {
        ensure_container_for_switch(
            native.clone(),
            armed.clone(),
            exclusion,
            agent.to_owned(),
            provider.map(str::to_owned),
            switch_id.map(str::to_owned),
        )
        .await
    };
    let (sandbox, container, exclusion) = match ensured {
        Ok(ensured) => ensured,
        Err(error) => {
            admission.release_unissued_selection(producer).await;
            return Err(SwitchRefused::undone(&id, what, &error));
        }
    };
    if let Err(error) = ensure_stored_row_startable(state, &armed, Left::On(what)).await {
        admission.release_unissued_selection(producer).await;
        return Err(error);
    }
    let mut request = spawn_request_for(&armed, agent.to_owned(), sandbox);
    if agent_switch {
        request.effort = None;
        request.effort_explicit = false;
        request.model_config.clear();
        request.stored_acp_session_id = None;
        request.fork_from = None;
        request.seed_history_replay = false;
        request.prior_conversation = false;
        request.sandbox_continuation = crate::acp::supervisor::SandboxContinuation::Fresh;
        request.claude_store_pin = None;
        request.proxy = None;
    }
    request.launch_admission = Some(admission.clone());
    let started = if let Some(switch_id) = switch_id {
        state
            .acp_supervisor
            .note_provider_switch(&lease, &instance, switch_id)
    } else {
        state.acp_supervisor.note_switch(&lease, &instance)
    };
    drop(exclusion);
    let started = match state.acp_supervisor.spawn_inner(request, reservation).await {
        Ok(()) => agent_started(state, &id, started).await,
        Err(error) => Err(error),
    };
    let conversation = match started {
        Ok(conversation) => conversation,
        Err(error) => {
            if !switch_stopped(state, &id) && !state.shutdown.is_cancelled() {
                let exclusion = LaunchExclusion::acquire(state.clone(), &id, true).await;
                let target = exclusion.as_ref().ok().and_then(|_| {
                    state
                        .acp_supervisor
                        .capture_failed_switch_retirement(&lease)
                });
                if let Some(target) = target {
                    if let Err(error) = crate::server::acp_events::retire_native_worker(
                        state,
                        &id,
                        target,
                        std::time::Duration::from_secs(5),
                    )
                    .await
                    {
                        tracing::warn!(target: "acp.switch", session = %id, %error, "could not retire failed switch");
                    }
                }
                if exclusion.is_ok()
                    && state.acp_supervisor.worker_state(&id).await
                        == crate::daemon::AcpWorkerState::Absent
                {
                    // The retired worker cannot issue another RPC. This releases only an unissued claim.
                    admission.release_unissued_selection(producer).await;
                }
                drop(exclusion);
                end_unanswered_turn(state, &id).await;
            }
            if let Some(row) = find_instance(state, &id).await {
                *refused = lease.switch_refused()
                    && row.lifecycle_generation == instance.lifecycle_generation
                    && row.matches_restored_acp_establishment(&attempt)
                    && row.staged_sandbox_switch.as_ref().is_none_or(|stage| {
                        admission.establishment.as_deref() == Some(stage.attempt.as_ref())
                            && stage.prior_pin == row.sandbox_pin
                            && stage.provider_switch_id.as_deref() == switch_id
                            && matches!(
                                stage.phase,
                                crate::acp::establishment::SandboxSwitchPhase::Refused
                                    | crate::acp::establishment::SandboxSwitchPhase::Restored
                            )
                    });
                if row.acp_establishment.as_ref().is_some_and(|authority| {
                    authority.key().id == attempt_id && authority.unresolved()
                }) && !switch_stopped(state, &id)
                {
                    return Err(SwitchRefused::new(
                        Left::MovedTo(what, provider.unwrap_or(agent)), StatusCode::INTERNAL_SERVER_ERROR,
                        "start_failed", "but its conversation could not be confirmed and is blocked. Open the dashboard to retry or start fresh.",
                    ));
                }
            }
            return Err(SwitchRefused::start_failed(&id, what, &error));
        }
    };
    let exclusion = match complete_switch(
        state,
        native,
        &lease,
        attempt_id,
        conversation.id,
        container,
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(error) => {
            let exclusion = LaunchExclusion::acquire(state.clone(), &id, true).await;
            if error.is::<crate::session::SessionCommitApplied>() {
                if let Some(progress) = progress {
                    *progress = ProviderSwitchProgress::NativeCommitted;
                }
            } else if exclusion.is_ok() && !switch_stopped(state, &id) {
                stop_unsaved_worker(state, &id, &lease, what, &error, false).await;
            }
            return Err(SwitchRefused::unfinished(
                &id,
                Left::MovedTo(what, provider.unwrap_or(agent)),
                &error,
            ));
        }
    };
    Ok((conversation.context_reset, exclusion))
}

/// The part of [`switch_acp_provider`] that changes the session.
async fn switch_provider_checked(
    state: Arc<AppState>,
    id: String,
    (agent, provider): (String, String),
    switch_id: &str,
    model: Option<String>,
    (before, refused, progress): (&mut BeforeSwitch, &mut bool, &mut ProviderSwitchProgress),
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
) -> Result<Json<SwitchProviderResponse>, SwitchRefused> {
    // As in an agent switch: a missing login of the new provider leaves the agent running.
    let (native, exclusion) =
        switch_store_for(&state, &before.row, exclusion, Left::On("provider")).await?;
    let exclusion = crate::server::acp_sandbox::admit_sandbox_launch(
        native,
        before.row.clone(),
        exclusion,
        (Some(agent.clone()), Some(provider.clone())),
        Vec::new(),
    )
    .await
    .map_err(|error| SwitchRefused::undone(&id, "provider", &error))?;
    // A `before_start` hook runs without the guards, so a prompt may have come in.
    refuse_while_working(&state, &id).await?;
    // `sandbox.required` may have turned on while this waited: keep the running worker.
    ensure_sandbox_policy(&before.row, "provider")?;
    let instance = before.row.clone();
    // A stopped Session's exact resume advances its generation. Determine the authorized
    // generation on a copy; consuming the Stop must wait for the admission receipt.
    let generation = if BeforeSwitch::stopped(&instance) {
        instance
            .clone()
            .resume_structured_after_retirement(instance.lifecycle_generation)
            .map_err(|error| SwitchRefused::unfinished(&id, Left::On("provider"), &error.into()))?
    } else {
        instance.lifecycle_generation
    };
    let owner = state.acp_supervisor.worker_owner(&id);
    drop(exclusion);
    let admitted = state.acp_supervisor.provider_switch_command(
        crate::acp::provider_switch::ProviderSwitchCommand::Admit(
            crate::acp::provider_switch::ProviderSwitchAdmission {
                switch_id: switch_id.to_owned(), session_id: id.clone(),
                source_profile: instance.source_profile.clone(), target_agent: agent.clone(),
                target_provider: provider.clone(), previous_native_session_id: instance.acp_session_id.clone(),
                authorized_session_lifecycle_generation: generation,
            },
        ),
    ).await.map_err(|error| {
        if error.downcast_ref::<crate::acp::event_store::ProviderSwitchIdConflict>().is_some() {
            SwitchRefused::coded(Left::On("provider"), crate::daemon::ApiErrorCode::ProviderSwitchIdConflict,
                "because this switch id already names a different Session or provider.")
        } else if error.downcast_ref::<crate::acp::event_store::ProviderSwitchInProgress>().is_some() {
            SwitchRefused::new(Left::On("provider"), StatusCode::CONFLICT, "switch_in_progress",
                "because another provider switch is still starting. Inspect that operation before switching again.")
        } else {
            SwitchRefused::failed(&id, Left::On("provider"), StatusCode::SERVICE_UNAVAILABLE,
                "provider_switch_unavailable", "record the provider switch", error)
        }
    })?;
    if admitted.is_none() {
        // Another exact request admitted while the guards were released. It alone owns
        // mutation and rollback, including if reading its receipt now fails.
        return recorded_provider_switch(&state, &id, &provider, switch_id).await?
            .map(Json).ok_or_else(|| SwitchRefused::response((StatusCode::SERVICE_UNAVAILABLE,
                "The recorded switch is no longer available. Inspect its outcome without resubmitting.").into_response()));
    }
    *progress = ProviderSwitchProgress::Admitted;
    #[cfg(test)]
    admit_gate::pause(&id).await;
    // The writer receipt is awaited without lifecycle/submission/namespace guards. Reacquire
    // and prove the same launch target before doing anything irreversible.
    let exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
        .await
        .map_err(|_| SwitchRefused::gone())?;
    let current = find_instance(&state, &id)
        .await
        .ok_or_else(SwitchRefused::gone)?;
    let mut admitted_source = instance;
    // A stopped session resumes in its current directory. Active switches refuse a move.
    if BeforeSwitch::stopped(&admitted_source) {
        admitted_source
            .project_path
            .clone_from(&current.project_path);
    }
    if !same_switch_source(&admitted_source, &current)
        || state.acp_supervisor.worker_owner(&id) != owner
    {
        return Err(SwitchRefused::changed("provider"));
    }
    ensure_switchable(&current, "provider")?;
    ensure_sandbox_policy(&current, "provider")?;
    refuse_while_working(&state, &id).await?;
    let model_cleared = current.agent_model.is_some() && current.agent_model != model;
    let (context_reset, exclusion) = Box::pin(launch_switch(
        &state,
        before,
        current,
        exclusion,
        &agent,
        Some(&provider),
        model,
        Some(switch_id),
        Some(generation),
        refused,
        Some(&mut *progress),
    ))
    .await?;
    *progress = ProviderSwitchProgress::NativeCommitted;
    drop(exclusion);
    tracing::info!(
        target: "acp.switch",
        session = %id,
        provider = %provider,
        model_cleared,
        context_reset,
        "provider switched"
    );

    let mut response = SwitchProviderResponse {
        session_id: id.clone(),
        provider,
        model_cleared,
        status: "running".to_string(),
        context_reset,
        outcome: None,
    };
    // No future prompt is awaited under this exclusion or the submission guard. Only the
    // durable startup commit belongs to POST; clients observe later confirmation separately.
    let fence = state
        .acp_supervisor
        .provider_switch_fence(&id, switch_id)
        .await
        .map_err(|error| provider_confirmation_unavailable(&id, switch_id, error))?;
    response.outcome = state
        .acp_supervisor
        .provider_switch_command(crate::acp::provider_switch::ProviderSwitchCommand::Commit {
            fence,
            cached_legacy_response: serde_json::to_value(&response)
                .expect("provider switch response serializes"),
        })
        .await
        .map_err(|error| provider_confirmation_unavailable(&id, switch_id, error))?;
    if response.outcome.is_none() {
        return Err(provider_confirmation_unavailable(
            &id,
            switch_id,
            anyhow::anyhow!("provider-switch commit returned no durable outcome"),
        ));
    }
    Ok(Json(response))
}

fn provider_confirmation_unavailable(
    id: &str,
    switch_id: &str,
    error: anyhow::Error,
) -> SwitchRefused {
    tracing::warn!(target: "acp.switch", session = %id, %switch_id, %error,
        "provider started but its confirmation status is unavailable");
    SwitchRefused::response((StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({
        "error": "provider_switch_unavailable",
        "message": "The provider started, but AoE could not save its confirmation status. Inspect the same operation before switching again.",
        "switch_id": switch_id,
    }))).into_response())
}

/// Parks a provider switch of one session after its admission, while it holds no guard.
#[cfg(test)]
mod admit_gate {
    use tokio::sync::oneshot::{channel, Receiver, Sender};

    static GATE: std::sync::Mutex<Option<(String, Sender<()>, Receiver<()>)>> =
        std::sync::Mutex::new(None);

    pub(super) fn arm(id: &str) -> (Receiver<()>, Sender<()>) {
        let (entered_tx, entered_rx) = channel();
        let (release_tx, release_rx) = channel();
        *GATE.lock().unwrap() = Some((id.to_owned(), entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    pub(super) async fn pause(id: &str) {
        let armed = GATE.lock().unwrap().take_if(|(session, ..)| session == id);
        if let Some((_, entered, release)) = armed {
            _ = entered.send(());
            _ = release.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionStore as _;

    /// A folder rename between the admission and the relock refuses the switch of an idle
    /// session. A stopped one still launches, in the new folder.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_folder_rename_during_a_provider_switch_admission() {
        use crate::session::Status;
        let _home = crate::session::test_support::isolate_app_dir();
        let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(false);
        for stopped in [false, true] {
            let (main, _repo) = crate::git::test_support::init_repo();
            let parent = tempfile::tempdir().unwrap();
            let folder = parent.path().canonicalize().unwrap().join("before");
            let branch = format!("stopped-{stopped}");
            crate::git::GitWorktree::new(main.path().to_path_buf())
                .unwrap()
                .create_worktree(&branch, &folder, true, None)
                .unwrap();
            let mut row = crate::session::Instance::new("claude", folder.to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = crate::session::View::Structured;
            row.status = if stopped {
                Status::Stopped
            } else {
                Status::Idle
            };
            row.agent_provider = Some("vertex".into());
            row.worktree_info = Some(crate::session::WorktreeInfo {
                branch,
                main_repo_path: main.path().to_string_lossy().into(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            crate::server::test_support::select_retained_for_test(&mut row);
            let id = row.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let (launcher, launched) = crate::server::test_support::workspace_capturing_launcher();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row],
                launcher,
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let (entered, release) = admit_gate::arm(&id);
            let request = serde_json::from_value(serde_json::json!({ "provider": "api" })).unwrap();
            let switch = tokio::spawn(switch_provider(
                state.clone(),
                id.clone(),
                Ok(Json(request)),
            ));
            entered.await.expect("the switch was admitted");
            let rename = serde_json::from_value(
                serde_json::json!({ "name": "after", "rename_branch": false }),
            )
            .unwrap();
            let renamed = crate::server::api::sessions::set_worktree_name(
                State(state.clone()),
                Path(id),
                Ok(Json(rename)),
            )
            .await
            .into_response();
            assert_eq!(renamed.status(), StatusCode::OK, "stopped: {stopped}");
            release.send(()).unwrap();

            let refused = switch.await.unwrap().unwrap_err().into_response();
            // The launcher fails every start, so a stopped session that reaches it answers 500.
            let expected = match stopped {
                true => (StatusCode::INTERNAL_SERVER_ERROR, 1),
                false => (StatusCode::CONFLICT, 0),
            };
            assert_eq!(
                (refused.status(), launched.lock().unwrap().len()),
                expected,
                "stopped: {stopped}"
            );
            let body = axum::body::to_bytes(refused.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                body["error"],
                if stopped {
                    "start_failed"
                } else {
                    "switch_interrupted"
                },
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn recorded_provider_switch_precedes_busy_and_unchanged_guards() {
        use crate::acp::provider_switch::{ProviderSwitchAdmission, ProviderSwitchCommand};
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("claude", "/tmp/provider-idempotency");
        row.runtime = crate::session::View::Structured;
        row.agent_provider = Some("vertex".into());
        let id = row.id.clone();
        let switch_id = uuid::Uuid::new_v4().to_string();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        state
            .acp_supervisor
            .provider_switch_command(ProviderSwitchCommand::Admit(ProviderSwitchAdmission {
                switch_id: switch_id.clone(),
                session_id: id.clone(),
                source_profile: row.source_profile,
                target_agent: "claude".into(),
                target_provider: "vertex".into(),
                previous_native_session_id: None,
                authorized_session_lifecycle_generation: row.lifecycle_generation,
            }))
            .await
            .unwrap()
            .unwrap();
        let _busy = state
            .acp_supervisor
            .try_begin_restart_with_reason(&id)
            .await
            .unwrap();
        let request = |provider: &str| {
            Ok(Json(SwitchProviderRequest {
                provider: provider.into(),
                switch_id: Some(switch_id.clone()),
            }))
        };
        let response = switch_provider(state.clone(), id.clone(), request("vertex"))
            .await
            .unwrap()
            .0;
        assert_eq!(response.status, "switching");
        assert_eq!(response.outcome.unwrap().switch_id, switch_id);
        let conflict = switch_provider(state.clone(), id.clone(), request("bedrock"))
            .await
            .unwrap_err()
            .into_response();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(
            conflict.headers()[crate::daemon::ERROR_CODE_HEADER],
            "provider_switch_id_conflict"
        );
        state
            .acp_supervisor
            .provider_switch_command(ProviderSwitchCommand::Fail {
                session_id: id.clone(),
                switch_id: switch_id.clone(),
            })
            .await
            .unwrap();
        let failed = switch_provider(state.clone(), id.clone(), request("vertex"))
            .await
            .unwrap_err()
            .into_response();
        assert_eq!(
            failed.status(),
            StatusCode::CONFLICT,
            "a failed startup cannot replay success"
        );
        assert!(state.acp_supervisor.take_respawn_requests().is_empty());
    }

    #[test]
    fn a_pick_only_the_request_knows_marks_the_launch() {
        for (key, model, marked) in [
            (None, None, false),
            (None, Some("stored"), false),
            (None, Some("other"), true),
            (Some("AOE_AGENT_MODEL"), None, true),
        ] {
            let env = key.map(|key: &str| EnvPair {
                key: key.into(),
                value: "m".into(),
            });
            let env = launch_env(
                env.into_iter().collect(),
                [(None, None), (model, Some("stored"))],
            );
            assert_eq!(
                env.iter().any(|(key, _)| key == "AOE_REQUEST_ONLY"),
                marked,
                "{key:?} {model:?}"
            );
        }
    }

    async fn durable_stop_state(row: crate::session::Instance) -> Arc<AppState> {
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn switch_startup_restores_refusal_and_blocks_uncertain_dispatch() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        use crate::server::{managed::with_managed, test_support as support};
        use futures_util::FutureExt as _;
        use serde_json::json;
        use tokio::time::{timeout_at, Duration, Instant};
        with_managed(|scope| Box::pin(async move {
            for (provider_switch, unknown) in [(true, false), (false, false), (true, true), (false, true)] {
                let original = support::managed_control_session(scope, "switch-disposition", "claude", None).await;
                let state = original.state.clone();
                let id = original.id().to_owned();
                let before = find_instance(&state, &id).await.unwrap();
                let target = if provider_switch { "claude" } else { "codex" };
                let rpc = if provider_switch { "session/load" } else { "session/new" };
                let (seen, reached) = tokio::sync::oneshot::channel();
                let mut seen = Some(seen);
                let (config, replacement) = scope.native_peer(PathBuf::from(&before.project_path), target, &before.tool, move |request| {
                    match request["method"].as_str().unwrap() {
                        "initialize" => Some(json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}})),
                        method if method == rpc => {
                            _ = seen.take().unwrap().send(());
                            (!unknown).then(|| json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"fixture refused establishment"}}))
                        }
                        method => panic!("unexpected method {method} during switch"),
                    }
                });
                let _events = scope.bind_external_launch(&id, config);
                let switch_id = uuid::Uuid::new_v4().to_string();
                let request = async {
                    if provider_switch {
                        Box::pin(switch_provider(state.clone(), id.clone(), Ok(Json(SwitchProviderRequest {
                            provider: "vertex".into(), switch_id: Some(switch_id.clone()),
                        })))).await.into_response()
                    } else {
                        switch_for_test(state.clone(), id.clone(), "agent", "codex").await
                    }
                };
                tokio::pin!(request);
                let case = if unknown { "unknown" } else { "refusal" };
                let deadline = Instant::now() + Duration::from_secs(20);
                let timed_out = |waiting_for: &str| -> ! {
                    let lease = state.acp_supervisor.current_lease(&id);
                    let awaiting_start = lease.as_ref().is_some_and(|lease| lease.switch_awaits_start());
                    let projection = lease.filter(|lease| lease.switch_awaits_start())
                        .and_then(|lease| lease.retirement().establishment_projection());
                    let failure = projection.as_ref().and_then(|projection| projection.failure_reason());
                    let replay_closed = projection.as_ref().and_then(|projection| projection.receipt_snapshot())
                        .map(|receipt| receipt.replay.closed);
                    let settlement = projection.as_ref().and_then(|projection| projection.settled().now_or_never());
                    panic!("{rpc} {case}: timed out waiting for {waiting_for}; wire={:?}, awaiting start={awaiting_start}, replacement failure={failure:?}, replay closed={replay_closed:?}, settlement={settlement:?}",
                        replacement.timeout_methods());
                };
                // A pre-dispatch refusal can finish the request without ever consuming the
                // queued peer. Do not lose that response behind the peer's still-live sender.
                timeout_at(deadline, async {
                    tokio::select! {
                        biased;
                        observed = reached => observed.unwrap_or_else(|_| {
                            panic!("{rpc} {case}: replacement peer dropped the dispatch observer; wire={:?}",
                                replacement.timeout_methods());
                        }),
                        response = &mut request => {
                            let status = response.status();
                            let body = axum::body::to_bytes(response.into_body(), 4096).await;
                            let body = body.as_deref().map(String::from_utf8_lossy);
                            panic!("{rpc} {case}: switch returned {status} before dispatch; wire={:?}, body={body:?}",
                                replacement.timeout_methods());
                        }
                    }
                }).await.unwrap_or_else(|_| timed_out("wire dispatch"));
                if unknown {
                    timeout_at(deadline, replacement.close_stdout())
                        .await.unwrap_or_else(|_| timed_out("fixture stdout-close write"));
                }
                let response = timeout_at(deadline, request)
                    .await.unwrap_or_else(|_| timed_out("switch completion"));
                assert!(!response.status().is_success(), "{rpc} {case}");
                assert_eq!(replacement.requests(), ["initialize", rpc], "{rpc} {case}");
                let row = support::load_instances_from_disk_for_test("test").into_iter().find(|row| row.id == id).unwrap();
                if unknown {
                    assert!(matches!(row.acp_establishment, Some(crate::acp::establishment::AcpEstablishment::Blocked { .. })));
                    assert_eq!(row.agent_name.as_deref(), Some(target));
                    assert_eq!(row.agent_provider.as_deref(), if provider_switch { Some("vertex") } else { before.agent_provider.as_deref() });
                    assert!(state.acp_supervisor.take_respawn_requests().is_empty());
                } else {
                    assert_switch_selection_matches(&row, &before);
                    assert_eq!(state.acp_supervisor.take_respawn_requests(), std::slice::from_ref(&id));
                }
                if provider_switch {
                    let outcome = state.acp_supervisor.provider_switch_outcome(&id, &switch_id).await.unwrap().unwrap();
                    assert_eq!(outcome.state, if unknown { ProviderSwitchOutcomeState::Failed } else { ProviderSwitchOutcomeState::Refused });
                }
            }
        })).await;
    }

    /// A stop while the new agent opens its conversation is not a failure of that agent, and the
    /// old one must not come back.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_while_a_switch_waits_for_its_agent_cancels_the_switch() {
        use crate::server::{managed::with_managed, test_support as support};
        use std::time::Duration;

        with_managed(|scope| {
            Box::pin(async move {
                let original = support::managed_control_session(scope, "switch-stop", "claude", None).await;
                let state = original.state.clone();
                let id = original.id().to_owned();
                let durable_row = || {
                    support::load_instances_from_disk_for_test("test")
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap()
                };
                let before = durable_row();
                assert!(!before.is_sandboxed());
                assert_eq!(before.acp_session_id.as_deref(), Some(original.sid.as_str()));
                let (seen, initialized) = tokio::sync::oneshot::channel();
                let mut seen = Some(seen);
                let (config, replacement) = scope.native_peer(
                    PathBuf::from(&before.project_path),
                    "codex",
                    &before.tool,
                    move |request| {
                        assert_eq!(request["method"], "initialize");
                        seen.take().unwrap().send(()).unwrap();
                        // Hold initialize until Stop. No Native session RPC can be issued yet.
                        None
                    },
                );
                let _events = scope.bind_external_launch(&id, config);
                let mut switching = Box::pin(switch_for_test(state.clone(), id.clone(), "agent", "codex"));
                let limit = Duration::from_secs(20);
                tokio::time::timeout(limit, async {
                    tokio::select! {
                        response = &mut switching => {
                            let status = response.status();
                            let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
                            panic!("switch returned {status} before initialize: {}", String::from_utf8_lossy(&body));
                        }
                        result = initialized => result.expect("replacement peer receives initialize"),
                    }
                }).await.expect("switch reaches Native initialize");
                let pending = durable_row();
                assert_eq!(pending.agent_name.as_deref(), Some("codex"));
                assert!(pending.unissued_acp_switch().is_some(), "switch has not dispatched a Native session RPC");

                let stop = shutdown_acp(State(state.clone()), Path(id.clone()), axum::extract::Query(Default::default()));
                let (answer, stop) = tokio::time::timeout(limit, async {
                    tokio::join!(switching, stop)
                }).await.expect("Stop cancels the constructor held at initialize");
                let stop = stop.into_response();
                let stop_status = stop.status();
                let stop_body = axum::body::to_bytes(stop.into_body(), 4096).await.unwrap();
                assert_eq!(stop_status, StatusCode::NO_CONTENT, "Stop: {}", String::from_utf8_lossy(&stop_body));
                let status = answer.status();
                let body = axum::body::to_bytes(answer.into_body(), 4096).await.unwrap();
                let body = String::from_utf8_lossy(&body);
                assert!(!status.is_success(), "switch returned {status}: {body}");
                assert!(!body.contains("exited"), "switch returned {status}: {body}");
                assert_eq!(replacement.requests(), ["initialize"]);
                assert!(state.acp_supervisor.take_respawn_requests().is_empty(), "switch returned {status}: {body}");

                let stored = durable_row();
                assert_eq!(stored.status, crate::session::Status::Stopped);
                assert_eq!(stored.agent_name.as_deref(), Some("claude"));
                assert_eq!(stored.agent_provider, None);
                assert_switch_selection_matches(&stored, &before);
            })
        }).await;
    }

    /// The session goes back to the agent it had, so only the answer of the switch names why the
    /// new one failed. The turn of a message sent meanwhile ends.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_switch_whose_agent_does_not_start_keeps_the_error_to_its_answer() {
        use crate::acp::state::{Event, StartupCause};
        use crate::server::test_support as support;
        let (what, pick) = ("agent", "codex");
        let ends = [
            ("hangs", "You can switch again."),
            ("signed out", "sign in here"),
            ("not installed", "no CLI"),
            ("integration lost", "integration was lost"),
        ];
        for (end, says) in ends {
            let case = format!("{what}, {end}");
            let _app = crate::session::test_support::isolate_app_dir();
            let mut row = crate::session::Instance::new("claude", "/tmp");
            row.source_profile = "default".into();
            row.runtime = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
            support::select_retained_for_test(&mut row);
            let id = row.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
            let (start, senders) = support::succeeding_launcher_with_senders();
            let launcher: crate::acp::supervisor::Launcher = if end == "not installed" {
                Arc::new(|_, _| {
                    let (agent, message) = ("codex".into(), "no CLI".into());
                    Box::pin(async { Err(AcpError::AgentCliMissing { agent, message }) })
                })
            } else {
                start
            };
            let state = support::build_test_app_state_with_launcher(vec![row], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            let supervisor = &state.acp_supervisor;
            supervisor.test_insert_worker(&id).await;

            let switch = tokio::spawn(switch_for_test(state.clone(), id.clone(), what, pick));
            let limit = std::time::Duration::from_secs(20);
            if end != "not installed" {
                let waits = async {
                    let waits = |l: crate::acp::runner_lifecycle::Lease| l.switch_awaits_start();
                    while !supervisor.running_lease(&id).is_some_and(waits) {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                };
                tokio::time::timeout(limit, waits).await.expect(&case);
                supervisor.publish_user_prompt(&id, "go on".into()).await;
                assert!(
                    state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .unwrap()
                        .turn_active
                );
            }
            if end == "hangs" {
                // The timer may not be set yet, so the clock moves until it has fired.
                while supervisor.running_lease(&id).is_some() {
                    tokio::time::pause();
                    tokio::time::advance(SWITCH_START_LIMIT).await;
                    tokio::time::resume();
                    tokio::task::yield_now().await;
                }
            } else if end == "signed out" {
                let error = Event::AgentStartupError {
                    message: "sign in here".into(),
                    cause: Some(StartupCause::AuthRequired),
                    scheduled_wake: false,
                    native_subject: None,
                };
                // The connection ends with it.
                let sender = senders.lock().unwrap().pop().unwrap();
                sender.send(error).await.unwrap();
            } else if end == "integration lost" {
                let reason = crate::acp::state::IntegrationLostReason::ProxyExited;
                // Its connection stays open: a broken contract alone does not close one.
                let sender = senders.lock().unwrap().last().cloned().unwrap();
                sender
                    .send(Event::IntegrationLost { reason })
                    .await
                    .unwrap();
            }
            let answer = tokio::time::timeout(limit, switch).await.expect(&case);
            let body = axum::body::to_bytes(answer.unwrap().into_body(), usize::MAX).await;
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            let stays = format!("The session stays on its current {what}, because");
            assert!(
                body.contains(&stays) && body.contains(says),
                "{case}: {body}"
            );

            let events = state.acp_event_store.replay_from(&id, 0).unwrap();
            let told = |stored: &crate::acp::event_store::StoredEvent| {
                use Event::{AgentStartupError, IntegrationLost};
                matches!(
                    stored.event.as_ref(),
                    AgentStartupError { .. } | IntegrationLost { .. }
                )
            };
            assert!(!events.iter().any(told), "{case}: {events:?}");
            let control = state.session_service.fold_control_state(&id).await.unwrap();
            assert!(!control.turn_active, "{case}: {events:?}");
            let worker = supervisor.worker_state(&id).await;
            assert_eq!(worker, crate::daemon::AcpWorkerState::Absent, "{case}");
            assert_eq!(supervisor.take_respawn_requests(), [id], "{case}");
        }
    }

    /// The stop intent of a session whose worker the user stopped.
    fn leave_stop_intent(id: &str) {
        use crate::process::worker_registry as registry;
        let record = registry::WorkerRecord::new(
            id.into(),
            std::process::id(),
            registry::socket_path_for(id).unwrap(),
            "aoe-agent".into(),
            "aoe-agent".into(),
            "/tmp".into(),
            None,
            vec![],
            vec![],
            None,
            None,
        );
        registry::save(&record).unwrap();
        registry::request_stop(&record).unwrap();
        registry::retire_selected(&record).unwrap();
    }

    async fn assert_reconstructed_stop_does_not_resume(row: crate::session::Instance) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let starts = Arc::new(AtomicUsize::new(0));
        let calls = starts.clone();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row.clone()],
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "unexpected automatic launch".into(),
                    ))
                })
            }),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        crate::server::acp_reconciler::reconcile_acp_workers(
            &state,
            &mut std::collections::HashSet::new(),
            &mut crate::server::acp_reconciler::ReapCadence::default(),
            &mut std::collections::HashMap::new(),
            &mut std::collections::HashSet::new(),
            &mut std::collections::HashMap::new(),
            &mut std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
    }

    #[cfg(unix)]
    async fn live_stop_runner(row: &crate::session::Instance) -> tokio::process::Child {
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let record = crate::process::worker_registry::WorkerRecord::new(
            row.id.clone(),
            child.id().unwrap(),
            crate::process::worker_registry::socket_path_for(&row.id).unwrap(),
            "sleep".into(),
            "claude".into(),
            PathBuf::from(&row.project_path),
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(row.source_profile.clone()),
        )
        .with_generation(71);
        assert!(record.runner_identity.is_some());
        crate::process::worker_registry::save(&record).unwrap();
        child
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_only_retires_the_exact_worker_after_request_drop() {
        use crate::process::worker_registry::{self, ControlRefusalReason};
        use crate::session::{Instance, Status, Storage, View};
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let row = |id: &str| {
            let mut row = Instance::new(id, project.path().to_str().unwrap());
            row.id = id.into();
            row.source_profile = "default".into();
            row.runtime = View::Structured;
            row.status = Status::Running;
            row
        };
        let (target, neighbor) = (row("exact-a"), row("exact-b"));
        let rows = vec![target.clone(), neighbor.clone(), row("exact")];
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_test_app_state(rows);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut runner = live_stop_runner(&target).await;
        let mut other = live_stop_runner(&neighbor).await;
        // The pre-upgrade record has a process birth identity, but no control version.
        let record_path = worker_registry::record_path(&target.id).unwrap();
        let original = std::fs::read(&record_path).unwrap();
        assert_eq!(
            worker_registry::control_admission(&target.id)
                .unwrap_err()
                .reason,
            ControlRefusalReason::ProtocolUnknown
        );
        assert_eq!(std::fs::read(record_path).unwrap(), original);
        assert!(runner.try_wait().unwrap().is_none());
        let request = |id: &str| {
            stop_acp_worker(
                State(state.clone()),
                Path(id.into()),
                Ok(Json(StopAcpWorkerBody::stop(0))),
            )
        };
        let absent = request("exact").await;
        let body = axum::body::to_bytes(absent.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"outcome": "absent", "session_id": "exact"})
        );

        let mut request = Box::pin(request(&target.id));
        assert!(futures_util::poll!(&mut request).is_pending());
        drop(request);
        state.runtime.work.drain().await;
        assert!(runner.try_wait().unwrap().is_some());
        assert!(other.try_wait().unwrap().is_none());
        assert!(worker_registry::load_strict(&target.id).unwrap().is_none());
        assert!(worker_registry::control_admission(&target.id)
            .unwrap()
            .is_none());
        let stored = Storage::open_unwatched("default").unwrap().load().unwrap();
        for row in stored {
            assert_eq!(
                row.status,
                if row.id == target.id {
                    Status::Stopped
                } else {
                    Status::Running
                }
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_refuses_unbound_and_replaced_workers() {
        use crate::acp::runner_lifecycle::RunnerIdentity;
        use crate::process::worker_registry;
        use crate::server::acp_reconciler::WorkerRetirementClaim;
        use crate::session::{Instance, Status, Storage, View};
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("replaced worker", "/");
        row.source_profile = "default".into();
        row.status = Status::Running;
        row.runtime = View::Structured;
        let state = durable_stop_state(row.clone()).await;
        let _old_runner = live_stop_runner(&row).await;
        let original = worker_registry::load_strict(&row.id).unwrap().unwrap();
        let mut replacement = live_stop_runner(&row).await;
        let record_path = worker_registry::record_path(&row.id).unwrap();
        let bytes = std::fs::read(&record_path).unwrap();
        let bound = state
            .bind_profile_for_retirement(row.source_profile.clone())
            .await
            .unwrap();
        let profile_retention = bound.retain_for_worker(&state).unwrap();
        let selected = StructuredStopTarget::Worker {
            runner: RunnerIdentity::from_record(&original),
            term_grace: std::time::Duration::ZERO,
            worker_only: false,
            storage: bound.storage,
            profile_retention,
        };
        let refused = stop_structured_with_commit(
            &state,
            row.source_profile.clone(),
            &row.id,
            selected,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.headers()["AoE-Error-Code"], "stale_target");

        let old_claim = WorkerRetirementClaim::try_acquire(
            &state,
            &row.id,
            RunnerIdentity::from_record(&original),
        )
        .unwrap();
        let current = worker_registry::load_strict(&row.id).unwrap().unwrap();
        let sweep_claim = WorkerRetirementClaim::try_acquire(
            &state,
            &row.id,
            RunnerIdentity::from_record(&current),
        )
        .unwrap();
        drop(old_claim);
        let refused = stop_acp_worker(
            State(state.clone()),
            Path(row.id.clone()),
            Ok(Json(StopAcpWorkerBody::stop(0))),
        )
        .await;
        assert_eq!(
            refused.headers()["AoE-Error-Code"],
            crate::daemon::ApiErrorCode::LifecycleLocked.as_str()
        );
        drop(sweep_claim);

        state.instances.write().await.clear();
        let refused = stop_acp_worker(
            State(state),
            Path(row.id.clone()),
            Ok(Json(StopAcpWorkerBody::stop(0))),
        )
        .await;
        assert_eq!(refused.headers()["AoE-Error-Code"], "stale_target");
        assert!(replacement.try_wait().unwrap().is_none());
        assert_eq!(std::fs::read(record_path).unwrap(), bytes);
        let stored = Storage::open_unwatched("default").unwrap().load().unwrap();
        assert_eq!(stored[0].status, Status::Running);
        assert_eq!(stored[0].lifecycle_generation, row.lifecycle_generation);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn rest_user_stop_retires_active_and_already_stopped_native_rows_durably() {
        use crate::session::{Instance, Status, Storage, View};
        for status in [Status::Running, Status::Stopped] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new("durable DELETE", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = View::Structured;
            row.status = status;
            row.resume_intent = crate::session::ResumeIntent::Use("retained-durable-stop".into());
            let state = durable_stop_state(row.clone()).await;
            let mut runner = live_stop_runner(&row).await;
            let record = crate::process::worker_registry::load_strict(&row.id)
                .unwrap()
                .unwrap();
            state
                .acp_supervisor
                .test_install_attached(
                    &row.id,
                    crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record),
                )
                .await;
            let response = shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let exit = tokio::time::timeout(std::time::Duration::from_secs(5), runner.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(!exit.success());
            assert!(crate::process::worker_registry::load(&row.id)
                .unwrap()
                .is_none());
            let stopped = Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .remove(0);
            assert_eq!(stopped.status, Status::Stopped);
            assert!(stopped.is_idle_dormant());
            assert!(stopped.lifecycle_generation > row.lifecycle_generation);
            assert!(stopped.lifecycle_reservation.is_none());
            assert_reconstructed_stop_does_not_resume(stopped.clone()).await;

            let (resumed, reservation) =
                crate::server::api::sessions::resume_structured_stop(&state, stopped, None, None)
                    .await
                    .unwrap_or_else(|response| panic!("resume failed: {}", response.status()));
            assert_eq!(resumed.status, Status::Idle);
            assert!(!resumed.is_idle_dormant());
            let admission = crate::acp::supervisor::LaunchAdmission {
                establishment: reservation
                    .as_ref()
                    .and_then(|reservation| reservation.establishment.clone()),
                store: Arc::new(Storage::open_unwatched("default").unwrap()),
                generation: resumed.lifecycle_generation,
                namespace: None,
                native_scope: None,
            };
            let mut child = crate::acp::supervisor::with_durable_launch(
                Some(admission),
                row.id.clone(),
                || {
                    std::process::Command::new("true")
                        .spawn()
                        .map_err(|error| crate::acp::acp_client::AcpError::Spawn(error.to_string()))
                },
            )
            .await
            .unwrap();
            assert!(child.wait().unwrap().success());
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn late_assigned_frame_preserves_acknowledged_stop_and_selected_store() {
        crate::server::test_support::run_with_large_stack(check_late_assigned_frame_after_stop);
    }

    #[cfg(unix)]
    async fn check_late_assigned_frame_after_stop() {
        use crate::acp::runner_lifecycle::ProcessControl as _;
        use crate::server::managed::with_managed;
        use crate::server::test_support as support;
        use crate::session::{Status, Storage};
        use std::time::Duration;
        for retire in [true, false] {
            with_managed(|scope| Box::pin(async move {
                let mut publications = scope.state.acp_events_tx.subscribe();
                let session = support::managed_control_session(scope, "late-assignment-stop", "claude", None).await;
                let state = session.state.clone();
                let id = session.id().to_owned();
                let original = session.client.lease.spawned_runner().unwrap();
                let frame = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let frame = publications.recv().await.unwrap();
                        if frame.session_id == id && matches!(frame.event.as_ref(),
                            crate::acp::Event::AcpSessionAssigned { connection_ready: true, native_subject: Some(_), .. })
                        {
                            break frame;
                        }
                    }
                }).await.expect("retain the actual original's certified assignment frame");
                let before = find_instance(&state, &id).await.unwrap();
                let binding = before.agent_session_binding.clone().expect("actual observed store binding");
                let gate = crate::server::acp_events::pause_assignment_listener_for_test(&id, frame.seq);
                let baseline = state.acp_events_tx.receiver_count();
                let listener_state = state.clone();
                let listener = scope.spawn_helper(async move {
                    crate::server::acp_events::acp_event_listener(listener_state).await;
                });
                tokio::time::timeout(Duration::from_secs(5), async {
                    while state.acp_events_tx.receiver_count() <= baseline {
                        tokio::task::yield_now().await;
                    }
                }).await.expect("the real listener subscribes before original frame delivery");
                state.acp_events_tx.send(frame).unwrap();
                tokio::time::timeout(Duration::from_secs(5), gate.arrived).await.unwrap().unwrap();
                // The refusal's body is fixed text; only the log names the retirement error.
                let (_logs_guard, logs) = crate::server::test_helpers::capture_logs();
                let _diag = crate::test_diag::on_panic("late native assignment after a stop", move || {
                    format!("retire={retire}\n{}", String::from_utf8_lossy(&logs.lock().unwrap()))
                });
                let storage = Storage::open_unwatched("test").unwrap();
                let expected_status = if retire {
                    let response = shutdown_acp(State(state.clone()), Path(id.clone()), axum::extract::Query(Default::default())).await.into_response();
                    assert_eq!(response.status(), StatusCode::NO_CONTENT);
                    assert!(!crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(original));
                    Status::Stopped
                } else {
                    let _lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
                    storage.update(|rows, _| {
                        rows.iter_mut().find(|row| row.id == id).unwrap().mark_idle_dormant();
                        Ok(())
                    }).unwrap();
                    state.instances.write().await.iter_mut().find(|row| row.id == id).unwrap().mark_idle_dormant();
                    support::refresh_canonical_metadata_for_test(&state).await;
                    assert!(crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(original));
                    before.status
                };
                let stopped = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                assert_eq!(stopped.status, expected_status);
                assert!(stopped.is_idle_dormant());
                gate.release.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(5), gate.applied).await.unwrap().unwrap();
                listener.abort();
                for row in [
                    find_instance(&state, &id).await.unwrap(),
                    storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap(),
                ] {
                    assert_eq!(row.status, expected_status, "Original assignment is not wake authority");
                    assert!(row.is_idle_dormant(), "late Native assignment must not consume the durable park");
                    assert_eq!(row.lifecycle_generation, stopped.lifecycle_generation);
                    assert_eq!(row.acp_session_id.as_deref(), Some(session.sid.as_str()));
                    assert_eq!(row.agent_session_binding.as_ref(), Some(&binding));
                    assert_eq!(row.agent_session_binding.as_ref().unwrap().execution.as_ref().unwrap().exported_default_store,
                        binding.execution.as_ref().unwrap().exported_default_store);
                }
                let sid = session.sid.clone();
                let (config, native) = scope.native_peer(
                    PathBuf::from(&before.project_path), "claude", "claude",
                    move |request| Some(match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                            "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], sid);
                            serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
                        },
                        other => panic!("manual resume must retain the actual selected Native: {other}"),
                    }),
                );
                let replacement = Box::pin(scope.resume_stopped(&id, config)).await;
                replacement.ready().await;
                assert_ne!(replacement.lease.epoch(), session.client.lease.epoch());
                assert_ne!(replacement.lease.spawned_runner(), Some(original));
                assert_eq!(native.requests().iter().filter(|method| *method == "session/load").count(), 1);
                assert!(!native.requests().iter().any(|method| method == "session/new"));
                let resumed = find_instance(&state, &id).await.unwrap();
                assert!(!resumed.is_idle_dormant());
                assert!(resumed.lifecycle_generation > stopped.lifecycle_generation);
                assert_eq!(resumed.acp_session_id.as_deref(), Some(session.sid.as_str()));
                assert_eq!(resumed.agent_session_binding.as_ref(), Some(&binding));
            })).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rest_user_stop_fences_prebirth_launch_before_http_cancellation() {
        use crate::session::{Instance, LifecycleOperation, Status, Storage, View};
        for cancel_http in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new("prebirth DELETE", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = View::Structured;
            row.status = Status::Running;
            row.resume_intent = crate::session::ResumeIntent::Use("retained-prebirth-stop".into());
            let old_generation = row
                .try_acquire_lifecycle_reservation(
                    LifecycleOperation::Launch,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    Timestamp::now(),
                )
                .unwrap();
            let state = durable_stop_state(row.clone()).await;
            let reservation = state
                .acp_supervisor
                .reserve_spawn(
                    &row.id,
                    crate::acp::supervisor::ResumeKind::SpawnFirst,
                    crate::process::worker_registry::ResumeAuthority::Automatic,
                )
                .await
                .unwrap();
            let mut changes = state.status_tx.subscribe();
            let request_state = state.clone();
            let id = row.id.clone();
            let request = tokio::spawn(async move {
                shutdown_acp(
                    State(request_state),
                    Path(id),
                    axum::extract::Query(Default::default()),
                )
                .await
                .into_response()
            });
            let change = tokio::time::timeout(std::time::Duration::from_secs(5), changes.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(change.instance_id, row.id);
            assert_eq!(change.new, Status::Stopped);
            let fenced = Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .remove(0);
            assert!(fenced.lifecycle_generation > old_generation);
            assert!(fenced.lifecycle_reservation_is_owned(
                LifecycleOperation::Stop,
                fenced.lifecycle_generation
            ));
            let request = if cancel_http {
                request.abort();
                assert!(request.await.unwrap_err().is_cancelled());
                None
            } else {
                Some(request)
            };

            let admission = crate::acp::supervisor::LaunchAdmission {
                establishment: None,
                store: Arc::new(Storage::open_unwatched("default").unwrap()),
                generation: old_generation,
                namespace: None,
                native_scope: None,
            };
            let late_birth = crate::acp::supervisor::with_durable_launch(
                Some(admission),
                row.id.clone(),
                || {
                    std::process::Command::new("true")
                        .spawn()
                        .map_err(|error| crate::acp::acp_client::AcpError::Spawn(error.to_string()))
                },
            )
            .await;
            assert!(matches!(
                late_birth,
                Err(SupervisorError::SpawnCancelled(_))
            ));
            drop(reservation);
            state.acp_supervisor.retry_pending_teardowns().await;
            if let Some(request) = request {
                assert_eq!(request.await.unwrap().status(), StatusCode::NO_CONTENT);
            }
            state.runtime.work.drain().await;
            let stopped = Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .remove(0);
            assert_eq!(stopped.status, Status::Stopped);
            assert!(stopped.is_idle_dormant());
            assert!(stopped.lifecycle_reservation.is_none());
            assert_reconstructed_stop_does_not_resume(stopped).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_commits_original_binding_before_releasing_its_admission() {
        use crate::acp::runner_lifecycle::ProcessControl as _;
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        use crate::session::Storage;
        with_managed(|scope| Box::pin(async move {
                let project = scope.tempdir();
                let native_store = project.path().join("claude-native-store");
                std::fs::create_dir(&native_store).unwrap();
                scope.save_environment(&["CLAUDE_CONFIG_DIR"]);
                std::env::set_var("CLAUDE_CONFIG_DIR", &native_store);
                let (config, native) = scope.native_peer(project.path().into(), "claude", "claude", |request| {
                    let id = request.get("id")?;
                    Some(match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                        "session/new" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"original-native-restart"}}),
                        other => panic!("retirement cannot issue another native session operation: {other}"),
                    })
                });
                let mut client = scope.spawn(config, "restart-original-binding").await.unwrap();
                client.ready().await;
                let id = client.id.clone();
                let state = scope.state.clone();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let event = client.next_event().await.unwrap();
                        if matches!(&event, Event::AcpSessionAssigned {
                            acp_session_id, connection_ready: true, native_subject: Some(_),
                        } if acp_session_id == "original-native-restart") { break; }
                        assert!(!matches!(event, Event::AgentStartupError { .. }));
                    }
                }).await.unwrap();
                let original = state.acp_supervisor.current_native_availability(&id).await.unwrap();
                let owner = original.owner.expect("the real original owner");
                assert_eq!(Some(owner), client.lease.spawned_runner());
                assert_ne!(owner.pid, std::process::id());
                assert_eq!(state.instances.read().await.iter().find(|row| row.id == id).unwrap().acp_session_id.as_deref(),
                    Some("original-native-restart"),
                    "the certified original binding is published by its establishment CAS");
                let storage = Storage::open_unwatched("test").unwrap();
                let row = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                assert!(matches!(row.acp_establishment, Some(crate::acp::establishment::AcpEstablishment::Applied { .. })),
                    "retirement starts from a real certified original, not a mock Ready");
                let snapshot = || state.acp_event_store.replay_from(&id, 0).expect("read retained events").into_iter()
                    .map(|stored| (stored.seq, stored.metadata.scope as i64,
                        serde_json::to_value(&stored.metadata).unwrap(), stored.event.native_subject(),
                        serde_json::to_value(stored.event.as_ref()).unwrap()))
                    .collect::<Vec<_>>();
                let history = snapshot();
                let restart = state.acp_supervisor.try_begin_restart_with_reason(&id).await.unwrap();
                // This is an ordinary retained Applied restart, not a Fresh or
                // unresolved-attempt recovery request.
                if let Err(response) =
                    retire_restart_worker(&state, &row, &restart, None, None, None).await
                {
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
                    panic!("restart retirement failed: {status}: {}", String::from_utf8_lossy(&body));
                }
                assert!(!crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(owner));
                let memory = state.instances.read().await;
                assert_eq!(memory.iter().find(|row| row.id == id).unwrap().acp_session_id.as_deref(),
                    Some("original-native-restart"));
                drop(memory);
                let stored = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                assert_eq!(stored.acp_session_id.as_deref(), Some("original-native-restart"));
                assert!(snapshot().starts_with(&history));
                let reservation = state.acp_supervisor.reserve_spawn_with_restart(
                    &id, crate::acp::supervisor::ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Explicit, Some(&restart), None,
                ).await.expect("the foreground checkpoint ACK releases actual replacement admission");
                assert!(state.acp_supervisor.current_lease(&id) == Some(reservation.lease().clone()));
                assert!(reservation.lease() != &original.lease);
                assert!(!restart.is_cancelled());
                assert_eq!(native.requests().iter().filter(|method| *method == "session/new").count(), 1);
                drop(reservation);
            })).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn only_a_new_stop_cancels_the_reserved_native_resume() {
        use crate::session::{Instance, Status, Storage, View};
        use futures_util::FutureExt as _;

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("stop then resume", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = View::Structured;
        row.resume_intent = crate::session::ResumeIntent::Use("retained-explicit-resume".into());
        let state = durable_stop_state(row.clone()).await;
        assert_eq!(
            shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::NO_CONTENT
        );
        let stopped = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(stopped.status, Status::Stopped);

        // The HTTP spawn registers before acquiring exclusion and retiring
        // the old stopped instance. That retirement is part of this request.
        let request = state.acp_supervisor.begin_spawn_request(&row.id).unwrap();
        let restart = state
            .acp_supervisor
            .try_begin_restart_with_reason(&row.id)
            .await
            .unwrap();
        let exclusion =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &row.id, true)
                .await
                .unwrap();
        let (resumed, reservation) =
            crate::server::api::sessions::resume_structured_stop_with_restart(
                &state,
                stopped,
                None,
                Some(&restart),
                None,
                true,
            )
            .await
            .unwrap_or_else(|response| panic!("resume failed: {}", response.status()));
        let reservation = reservation.expect("explicit stopped resume reserves once");
        let lease = reservation.lease().clone();
        let mut reservation = Some(reservation);
        let mut stopping = None;
        drop(exclusion);
        let checked = std::panic::AssertUnwindSafe(async {
            assert!(state.acp_supervisor.current_lease(&row.id) == Some(lease.clone()));
            assert_eq!(resumed.status, Status::Idle);
            let mut changes = state.status_tx.subscribe();
            assert!(!request.cancellation().is_cancelled());
            assert!(!restart.is_cancelled());

            // Keep the producer until Stop's exact native capture has committed.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            let owner = state.clone();
            let id = row.id.clone();
            stopping = Some(tokio::spawn(async move {
                shutdown_acp(
                    State(owner),
                    Path(id),
                    axum::extract::Query(Default::default()),
                )
                .await
                .into_response()
            }));
            tokio::time::timeout_at(deadline, lease.cancellation().cancelled())
                .await
                .expect("external Stop cancels the original resume reservation");
            let change = tokio::time::timeout_at(deadline, changes.recv())
                .await
                .expect("external Stop commits its native capture before producer completion")
                .expect("external Stop publishes its committed status");
            assert_eq!(
                (
                    change.instance_id,
                    change.effective_profile,
                    change.old,
                    change.new
                ),
                (
                    row.id.clone(),
                    resumed.source_profile.clone(),
                    Status::Idle,
                    Status::Stopped
                )
            );
            assert!(reservation.as_ref().unwrap().cancellation().is_cancelled());
            drop(reservation.take());
        })
        .catch_unwind()
        .await;

        // Complete owned cleanup before assertions can unwind the isolated HOME.
        drop(reservation.take());
        state.acp_supervisor.retry_pending_teardowns().await;
        let stopped = match stopping.take() {
            Some(task) => Some(task.await),
            None => None,
        };
        state.runtime.work.drain().await;
        state.shutdown.cancel();
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
        assert_eq!(
            stopped
                .expect("the external Stop was started")
                .expect("the external Stop task completed")
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(state.acp_supervisor.current_lease(&row.id).is_none());
        assert!(request.cancellation().is_cancelled() && restart.is_cancelled());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn explicit_resume_cannot_consume_a_newer_native_stop() {
        use crate::session::{Instance, Status, Storage, View};
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("newer stop", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = View::Structured;
        row.status = Status::Running;
        let state = durable_stop_state(row.clone()).await;
        assert_eq!(
            shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::NO_CONTENT
        );
        let observed = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(
            shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::NO_CONTENT
        );
        let newer = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert!(newer.lifecycle_generation > observed.lifecycle_generation);
        let response =
            crate::server::api::sessions::resume_structured_stop(&state, observed, None, None)
                .await
                .expect_err("stale explicit resume must retain newer stop");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let retained = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(retained.lifecycle_generation, newer.lifecycle_generation);
        assert_eq!(retained.status, Status::Stopped);
        assert!(retained.is_idle_dormant());
        let stop_path = crate::process::worker_registry::workers_dir()
            .unwrap()
            .join(format!("{}.stop", row.id));
        std::fs::write(&stop_path, b"undecodable stop intent").unwrap();
        let response =
            crate::server::api::sessions::resume_structured_stop(&state, newer, None, None)
                .await
                .expect_err("undecodable intent cannot authorize resume");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            std::fs::read(stop_path).unwrap(),
            b"undecodable stop intent"
        );
        let retained = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(retained.status, Status::Stopped);
        assert!(retained.is_idle_dormant());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_agent_switch_before_native_rpc_restores_and_restarts_the_original_agent() {
        use crate::server::managed::with_managed;
        use crate::server::test_support as support;
        use serde_json::json;
        use std::time::Duration;

        with_managed(|scope| {
            Box::pin(async move {
                for (label, eof) in [("switch-initialize-rejected", false), ("switch-initialize-eof", true)] {
                    let original = support::managed_control_session(scope, label, "claude", None).await;
                    let state = original.state.clone();
                    let id = original.id().to_owned();
                    let retained = find_instance(&state, &id).await.unwrap();
                    let (seen, initialized) = tokio::sync::oneshot::channel();
                    let mut seen = Some(seen);
                    let (config, destination) = scope.native_peer(
                        PathBuf::from(&retained.project_path),
                        "codex",
                        &retained.tool,
                        move |request| {
                            assert_eq!(request["method"], "initialize");
                            _ = seen.take().unwrap().send(());
                            (!eof).then(|| json!({"jsonrpc":"2.0","id":request["id"],
                                "error":{"code":-32603,"message":"fixture refused initialize"}}))
                        },
                    );
                    scope.bind_external_launch(&id, config);
                    let request = Box::pin(switch_acp_agent(
                        State(state.clone()),
                        Path(id.clone()),
                        Ok(Json(SwitchAgentRequest {
                            target: "codex".into(),
                            model: None,
                            reason: None,
                        })),
                    ));
                    let (response, ()) = tokio::time::timeout(Duration::from_secs(20), async {
                        tokio::join!(request, async {
                            initialized.await.expect("destination receives initialize");
                            if eof {
                                destination.close_stdout().await;
                            }
                        })
                    })
                    .await
                    .expect("destination initialize failure settles before retrying");
                    assert!(!response.into_response().status().is_success(), "{label}");
                    assert_eq!(destination.requests(), ["initialize"], "{label}");

                    crate::server::acp_events::commit_background_bindings(&state).await;
                    let row = support::load_instances_from_disk_for_test("test")
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap();
                    assert_eq!(row.agent_name, retained.agent_name, "{label}");
                    assert_eq!(row.agent_model, retained.agent_model, "{label}");
                    assert_eq!(row.acp_session_id, retained.acp_session_id, "{label}");
                    assert_eq!(row.resume_intent, retained.resume_intent, "{label}");
                    assert!(row.require_resolved_acp_selection().is_ok(), "{label}");

                    let sid = original.sid.clone();
                    let (config, resumed_peer) = scope.native_peer(
                        PathBuf::from(&row.project_path),
                        "claude",
                        &row.tool,
                        move |request| Some(match request["method"].as_str().unwrap() {
                            "initialize" => json!({"jsonrpc":"2.0","id":request["id"],
                                "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}),
                            "session/load" => {
                                assert_eq!(request["params"]["sessionId"], sid);
                                json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
                            }
                            "session/set_model" | "session/set_mode" =>
                                json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                            "session/set_config_option" =>
                                json!({"jsonrpc":"2.0","id":request["id"],"result":{"configOptions":[]}}),
                            other => panic!("unexpected Native request while restoring {label}: {other}"),
                        }),
                    );
                    let events = scope.bind_external_launch(&id, config);
                    let response = Box::pin(spawn_acp(
                        State(state.clone()),
                        Path(id.clone()),
                        Ok(Json(SpawnAcpRequest {
                            recovery: None,
                            agent: Some("claude".into()),
                            model: None,
                            additional_dirs: Vec::new(),
                            provider_env: Vec::new(),
                        })),
                    ))
                    .await
                    .into_response();
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
                    assert!(status.is_success(), "{label}: {status}, {}", String::from_utf8_lossy(&body));
                    let resumed = scope.observe_external_resume(id, events).await;
                    resumed.ready().await;
                    let requests = resumed_peer.requests();
                    assert_eq!(
                        requests.iter().map(String::as_str)
                            .filter(|method| matches!(*method, "session/load" | "session/new" | "session/fork"))
                            .collect::<Vec<_>>(),
                        ["session/load"],
                        "{label}",
                    );
                    resumed.shutdown().await.unwrap();
                }
            })
        })
        .await;
    }

    async fn assert_capacity_refusal_preserves_native_stop(prompt: bool) {
        use crate::process::worker_registry;
        use crate::session::{Instance, Status, Storage, View};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("stopped at capacity", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = View::Structured;
        row.tool = "claude".into();
        row.agent_name = Some("claude".into());
        row.acp_session_id = Some("retained-native-conversation".into());
        row.status = Status::Stopped;
        row.lifecycle_generation = 19;
        row.mark_idle_dormant();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let births = Arc::new(AtomicUsize::new(0));
        let attempted = births.clone();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row.clone()],
            Arc::new(move |_, _| {
                attempted.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "capacity refusal must precede construction".into(),
                    ))
                })
            }),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state
            .acp_supervisor
            .test_insert_worker("occupied-slot")
            .await;
        assert_eq!(
            state.acp_supervisor.worker_state("occupied-slot").await,
            crate::daemon::AcpWorkerState::Running
        );
        let record = worker_registry::WorkerRecord::new(
            row.id.clone(),
            std::process::id(),
            worker_registry::socket_path_for(&row.id).unwrap(),
            "fixture".into(),
            "claude".into(),
            project.path().into(),
            None,
            Vec::new(),
            Vec::new(),
            row.acp_session_id.clone(),
            Some("default".into()),
        )
        .with_generation(71);
        worker_registry::save(&record).unwrap();
        let intent = worker_registry::request_stop(&record).unwrap();
        worker_registry::delete(&row.id).unwrap();
        assert!(worker_registry::load_strict(&row.id).unwrap().is_none());
        assert_eq!(
            worker_registry::stop_intent(&row.id).unwrap(),
            Some(intent.clone())
        );
        let before = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        let response = if prompt {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                crate::daemon::PromptOrigin::HEADER,
                axum::http::HeaderValue::from_static("dashboard"),
            );
            crate::server::api::acp_prompt(
                State(state.clone()),
                Path(row.id.clone()),
                headers,
                Ok(Json(
                    serde_json::from_value(serde_json::json!({
                        "text":"explicit wake at capacity", "prompt_id":"capacity-prompt",
                    }))
                    .unwrap(),
                )),
            )
            .await
            .into_response()
        } else {
            spawn_acp(
                State(state.clone()),
                Path(row.id.clone()),
                Ok(Json(
                    serde_json::from_value(serde_json::json!({
                        "agent":"claude", "additional_dirs":[], "provider_env":[],
                    }))
                    .unwrap(),
                )),
            )
            .await
            .into_response()
        };
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(births.load(Ordering::SeqCst), 0);
        let after = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        let memory = find_instance(&state, &row.id).await.unwrap();
        assert_eq!(
            worker_registry::stop_intent(&row.id).unwrap(),
            Some(intent),
            "capacity refusal cannot consume the explicit stop token"
        );
        for retained in [&after, &memory] {
            assert_eq!(retained.status, Status::Stopped);
            assert!(retained.is_idle_dormant());
            assert_eq!(retained.lifecycle_generation, before.lifecycle_generation);
            assert_eq!(retained.lifecycle_reservation, before.lifecycle_reservation);
            assert_eq!(retained.acp_session_id, before.acp_session_id);
        }
        assert!(worker_registry::load_strict(&row.id).unwrap().is_none());
        assert_eq!(
            state.acp_supervisor.worker_state(&row.id).await,
            crate::daemon::AcpWorkerState::Absent
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn capacity_refusal_preserves_http_spawn_stop_fence_and_native_generation() {
        assert_capacity_refusal_preserves_native_stop(false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn capacity_refusal_preserves_http_prompt_stop_fence_and_native_generation() {
        assert_capacity_refusal_preserves_native_stop(true).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rest_stop_rejects_wrong_view_missing_and_uncommitted_targets() {
        use crate::session::{Instance, Status, Storage};
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("terminal DELETE", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.status = Status::Running;
        let state = durable_stop_state(row.clone()).await;
        assert_eq!(
            shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            shutdown_acp(
                State(state.clone()),
                Path("missing-stop-target".into()),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::NOT_FOUND
        );
        let retained = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(retained.status, Status::Running);
        assert_eq!(retained.lifecycle_generation, row.lifecycle_generation);
        assert!(!retained.is_idle_dormant());
        state.instances.write().await[0].runtime = crate::session::View::Structured;
        let reservation = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await
            .unwrap();
        Storage::open_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows.clear();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::NOT_FOUND
        );
        assert!(!state
            .acp_supervisor
            .test_cancel_requested(reservation.lease()));
        drop(reservation);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn invalid_switches_preserve_the_stopped_owner_and_preparation_failure_allows_explicit_retry(
    ) {
        use crate::session::{Instance, LifecycleOperation, Status, Storage, View};
        use std::sync::atomic::{AtomicUsize, Ordering};
        for case in [
            "backend",
            "provider",
            "provider_preparation",
            "invalid_backend",
            "invalid_provider",
            "unselected_backend",
            "unselected_provider",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new(case, project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = View::Structured;
            row.status = Status::Stopped;
            row.tool = "claude".into();
            row.agent_name = Some("claude".into());
            row.agent_provider = Some("anthropic".into());
            if !case.starts_with("unselected") {
                crate::server::test_support::select_retained_for_test(&mut row);
            }
            row.mark_idle_dormant();
            let observed = row
                .try_acquire_lifecycle_reservation(
                    LifecycleOperation::Stop,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    Timestamp::now(),
                )
                .unwrap();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let births = Arc::new(AtomicUsize::new(0));
            let calls = births.clone();
            let (routes, mut routed) = tokio::sync::mpsc::unbounded_channel();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                Arc::new(move |config, _| {
                    routes.send(config.provider_routing).unwrap();
                    let calls = calls.clone();
                    Box::pin(async move {
                        let status = tokio::process::Command::new("true").status().await.unwrap();
                        assert!(status.success());
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err(crate::acp::acp_client::AcpError::Spawn(
                            "controlled post-admission launch failure".into(),
                        ))
                    })
                }),
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            if case == "provider_preparation" {
                crate::server::acp_events::retry_test_gate::fail_next_preparation(&row.id, || {
                    anyhow::anyhow!("fixture refused provider container preparation")
                });
            }
            let response = if case.contains("backend") {
                switch_acp_agent(
                    State(state.clone()),
                    Path(row.id.clone()),
                    Ok(Json(SwitchAgentRequest {
                        target: if !case.starts_with("invalid") {
                            "codex".into()
                        } else {
                            "not-a-registered-agent".into()
                        },
                        model: None,
                        reason: None,
                    })),
                )
                .await
                .into_response()
            } else {
                let provider = if !case.starts_with("invalid") {
                    "vertex".into()
                } else {
                    "not-a-provider".into()
                };
                switch_acp_provider(
                    State(state.clone()),
                    Path(row.id.clone()),
                    Ok(Json(SwitchProviderRequest {
                        provider,
                        switch_id: None,
                    })),
                )
                .await
                .into_response()
            };
            assert!(!response.status().is_success());
            let stored = Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .remove(0);
            if case.starts_with("invalid") || case.starts_with("unselected") {
                assert_eq!(births.load(Ordering::SeqCst), 0);
                assert!(stored.is_idle_dormant());
                assert_eq!(
                    serde_json::to_value(&stored).unwrap(),
                    serde_json::to_value(&row).unwrap(),
                    "{case}: refusal preserves the exact stopped source and selection"
                );
            } else if case == "provider_preparation" {
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(births.load(Ordering::SeqCst), 0);
                assert!(crate::acp::state::NativeBindingState::capture(&row).matches(&stored));
                assert_eq!(
                    (&stored.agent_model, &stored.acp_establishment),
                    (&row.agent_model, &row.acp_establishment)
                );
                assert!(stored.require_resolved_acp_selection().is_ok());
                assert!(stored.lifecycle_generation > observed);
                let retry = switch_acp_provider(
                    State(state),
                    Path(row.id.clone()),
                    Ok(Json(SwitchProviderRequest {
                        provider: "vertex".into(),
                        switch_id: None,
                    })),
                )
                .await
                .into_response();
                assert_eq!(retry.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(births.load(Ordering::SeqCst), 1);
                assert!(
                    routed
                        .try_recv()
                        .unwrap()
                        .iter()
                        .any(|(key, value)| { key == "CLAUDE_CODE_USE_VERTEX" && value == "1" }),
                    "explicit retry must launch the requested provider"
                );
            } else {
                assert_eq!(
                    births.load(Ordering::SeqCst),
                    1,
                    "{case}: {}",
                    response.status()
                );
                assert!(stored.lifecycle_generation > observed);
                assert_ne!(stored.status, Status::Stopped);
                assert!(!stored.is_idle_dormant());
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_returns_purge_conflict_at_claim_and_replacement_admission() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row =
            crate::session::Instance::new("restart during purge", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut row);
        row.agent_name = Some("claude".into());
        let id = row.id.clone();
        let state = durable_stop_state(row).await;
        let request = || SpawnAcpRequest {
            recovery: None,
            agent: None,
            model: None,
            additional_dirs: Vec::new(),
            provider_env: Vec::new(),
        };

        let fence = state.acp_supervisor.fence_spawn_admission(&id);
        let immediate = restart_acp(State(state.clone()), Path(id.clone()), Ok(Json(request())))
            .await
            .into_response();
        drop(fence);

        let submission = state
            .session_service
            .prompt_submission_for_session(&id)
            .await
            .expect("session has a submission barrier");
        let pending = tokio::spawn({
            let state = state.clone();
            let id = id.clone();
            let request = request();
            async move {
                restart_acp(State(state), Path(id), Ok(Json(request)))
                    .await
                    .into_response()
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match state.acp_supervisor.begin_spawn_request(&id) {
                    Err(
                        SupervisorError::RestartInProgress(_) | SupervisorError::SpawnCancelled(_),
                    ) => break,
                    Ok(probe) => drop(probe),
                    Err(error) => panic!("unexpected spawn conflict: {error:?}"),
                }
                assert!(!pending.is_finished(), "restart did not reach the barrier");
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restart claims the session before the submission barrier");
        let fence = state.acp_supervisor.fence_spawn_admission(&id);
        drop(submission);
        let late = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
            .await
            .expect("restart settles with a purge conflict")
            .unwrap();

        for response in [immediate, late] {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                body.as_ref(),
                b"purge_in_progress: permanent deletion is in progress for this session"
            );
        }
        drop(fence);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_claim_rejects_spawn_and_switches_without_mutating_session() {
        use crate::session::{Instance, Storage, View};

        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("restart claim", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = View::Structured;
        row.agent_name = Some("claude".into());
        row.agent_provider = Some("anthropic".into());
        let id = row.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let claim = state
            .acp_supervisor
            .try_begin_restart_with_reason(&id)
            .await
            .unwrap();
        let provider = "vertex".to_string();
        let spawn = spawn_acp(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SpawnAcpRequest {
                recovery: None,
                agent: None,
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
            })),
        )
        .await
        .into_response();
        let switch = switch_acp_provider(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SwitchProviderRequest {
                provider,
                switch_id: None,
            })),
        )
        .await
        .into_response();
        let agent = switch_acp_agent(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SwitchAgentRequest {
                target: "codex".into(),
                model: None,
                reason: None,
            })),
        )
        .await
        .into_response();
        assert_eq!(spawn.status(), StatusCode::CONFLICT);
        assert_eq!(switch.status(), StatusCode::CONFLICT);
        assert_eq!(agent.status(), StatusCode::CONFLICT);
        let stored = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(stored.agent_provider.as_deref(), Some("anthropic"));
        assert_eq!(stored.agent_name.as_deref(), Some("claude"));
        assert_eq!(
            state.acp_supervisor.worker_state(&id).await,
            crate::daemon::AcpWorkerState::Absent
        );
        drop(claim);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_cancels_a_spawn_while_it_holds_submission_and_instance_locks() {
        use crate::server::acp_events::retry_test_gate::RevertGate;

        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance = crate::session::Instance::new("restart", "/tmp/aoe-restart-api");
        instance.runtime = crate::session::View::Structured;
        instance.source_profile = "default".into();
        instance.resume_intent =
            crate::session::ResumeIntent::Use("retained-restart-cancel".into());
        let id = instance.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );

        let (prepare, preparing) = RevertGate::arm(&format!("{id}#prepare"));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _session_id| {
            let started = started_tx.clone();
            Box::pin(async move {
                let lease = config
                    .launch_lease
                    .expect("supervisor retains launch lease");
                started.send(()).expect("test receiver remains open");
                lease.cancellation().cancelled().await;
                Err(crate::acp::acp_client::AcpError::Spawn(
                    "launch cancelled before runner birth".into(),
                ))
            })
        });
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![instance],
            launcher,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let first = {
            let state = Arc::clone(&state);
            let id = id.clone();
            tokio::spawn(async move {
                spawn_acp(
                    State(state),
                    Path(id),
                    Ok(Json(SpawnAcpRequest {
                        recovery: None,
                        agent: None,
                        model: None,
                        additional_dirs: Vec::new(),
                        provider_env: Vec::new(),
                    })),
                )
                .await
                .into_response()
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), preparing)
            .await
            .expect("initial spawn reaches preparation with both guards held")
            .unwrap();
        let lease = state.acp_supervisor.test_current_lease(&id).unwrap();
        let pending = find_instance(&state, &id).await.unwrap();
        let recovery = crate::acp::establishment::EstablishmentRecoveryRequest {
            revision: crate::acp::establishment::EstablishmentExpected::capture(
                &pending,
                &crate::session::Storage::open_reference("default").unwrap(),
            )
            .unwrap()
            .revision()
            .unwrap(),
            action: crate::acp::establishment::EstablishmentRecoveryAction::Same,
        };

        let mut restarting = {
            let state = Arc::clone(&state);
            let id = id.clone();
            tokio::spawn(async move {
                restart_acp(
                    State(state),
                    Path(id),
                    Ok(Json(SpawnAcpRequest {
                        recovery: Some(recovery),
                        agent: None,
                        model: None,
                        additional_dirs: Vec::new(),
                        provider_env: Vec::new(),
                    })),
                )
                .await
                .into_response()
            })
        };
        let cancelled = lease.cancellation();
        let early_response = |response: Response| async move {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            format!("{status}: {}", String::from_utf8_lossy(&body))
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::select! {
                _ = cancelled.cancelled() => {}
                response = &mut restarting => {
                    panic!("restart returned before cancellation: {}", early_response(response.unwrap()).await);
                }
            }
        })
        .await
        .expect("restart cancels the first launch before waiting on its guards");
        prepare.release();
        let first = tokio::time::timeout(std::time::Duration::from_secs(1), first)
            .await
            .expect("the cancelled spawn request releases its guards")
            .expect("initial spawn handler panicked");
        assert_eq!(first.status(), StatusCode::CONFLICT);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                tokio::select! {
                    started = started_rx.recv() => started,
                    response = &mut restarting => {
                        panic!("restart returned before replacement: {}", early_response(response.unwrap()).await);
                    }
                }
            })
            .await
            .expect("restart starts its replacement"),
            Some(())
        );
        let replacement = find_instance(&state, &id).await.unwrap();
        assert_eq!(
            replacement.selected_acp_target().unwrap(),
            pending.selected_acp_target().unwrap(),
            "replacement keeps the exact load target"
        );

        let duplicate = restart_acp(
            State(Arc::clone(&state)),
            Path(id.clone()),
            Ok(Json(SpawnAcpRequest {
                recovery: None,
                agent: None,
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
            })),
        )
        .await
        .into_response();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        assert_eq!(duplicate.headers()["AoE-Error-Code"], "restart_in_progress");
        let body = axum::body::to_bytes(duplicate.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).starts_with("restart_in_progress:"));

        let stopped = shutdown_acp(
            State(Arc::clone(&state)),
            Path(id.clone()),
            axum::extract::Query(Default::default()),
        )
        .await
        .into_response();
        assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
        let restart_response = tokio::time::timeout(std::time::Duration::from_secs(1), restarting)
            .await
            .expect("replacement launch observes shutdown")
            .expect("restart handler panicked");
        assert_eq!(restart_response.status(), StatusCode::CONFLICT);
        assert_eq!(
            restart_response.headers()["AoE-Error-Code"],
            "spawn_cancelled"
        );
        let body = axum::body::to_bytes(restart_response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).starts_with("spawn_cancelled:"));
        assert_eq!(
            state.acp_supervisor.worker_state(&id).await,
            crate::daemon::AcpWorkerState::Absent
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unhealthy_shutdown_does_not_cancel_a_pending_spawn() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance =
            crate::session::Instance::new("unhealthy-stop", "/tmp/aoe-unhealthy-stop");
        instance.runtime = crate::session::View::Structured;
        instance.source_profile = "default".into();
        let id = instance.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![instance]);
        let pending = state.acp_supervisor.begin_spawn_request(&id).unwrap();
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::Metadata,
            profiles: Vec::new(),
        };
        let response = shutdown_acp(
            State(Arc::clone(&state)),
            Path(id),
            axum::extract::Query(Default::default()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!pending.cancellation().is_cancelled());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_rejects_an_invalid_agent_without_stopping_the_worker() {
        for (id, agent, expected, restrict) in [
            (
                "restart-unknown-agent",
                "not-registered",
                StatusCode::BAD_REQUEST,
                false,
            ),
            (
                "restart-disallowed-agent",
                "codex",
                StatusCode::FORBIDDEN,
                true,
            ),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut instance = crate::session::Instance::new(id, "/tmp/aoe-invalid-restart-agent");
            instance.runtime = crate::session::View::Structured;
            instance.agent_name = Some("claude".into());
            instance.source_profile = "default".into();
            let id = instance.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![instance.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![instance]);
            let commands = state
                .acp_supervisor
                .test_insert_worker_cmd_recording(&id)
                .await;
            if restrict {
                crate::session::config::update_config(|config| {
                    config.acp.restrict_agents = true;
                    config.acp.allowed_agents = vec!["claude".into()];
                })
                .unwrap();
            }

            let response = restart_acp(
                State(Arc::clone(&state)),
                Path(id.clone()),
                Ok(Json(SpawnAcpRequest {
                    recovery: None,
                    agent: Some(agent.into()),
                    model: None,
                    additional_dirs: Vec::new(),
                    provider_env: Vec::new(),
                })),
            )
            .await
            .into_response();
            assert_eq!(response.status(), expected, "agent={agent}");
            if restrict {
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "agent_not_allowed");
                assert!(body["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("This server does not allow the agent \"codex\"."));
            }
            assert_eq!(
                state.acp_supervisor.worker_state(&id).await,
                crate::daemon::AcpWorkerState::Running,
                "invalid target must leave the existing worker live"
            );
            state.acp_supervisor.test_flush_worker_commands(&id).await;
            assert!(
                commands.lock().unwrap().is_empty(),
                "invalid target must not send shutdown to the worker"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_keeps_the_worker_when_sandbox_required_turns_on_while_it_waits() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance = crate::session::Instance::new("restart-required", "/tmp/aoe-required");
        instance.runtime = crate::session::View::Structured;
        instance.agent_name = Some("claude".into());
        instance.source_profile = "default".into();
        crate::server::test_support::select_retained_for_test(&mut instance);
        let id = instance.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );
        let generation = instance.lifecycle_generation;
        let state = crate::server::test_support::build_test_app_state(vec![instance]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let commands = state
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
            .await;
        // A submission in flight, which restart waits for before it stops the worker.
        let submission = state.session_service.prompt_submission(&id).await;
        let mut claims = state.session_service.watch_submission_claims();
        let restarting = {
            let (state, id) = (Arc::clone(&state), id.clone());
            let request = SpawnAcpRequest {
                recovery: None,
                agent: None,
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
            };
            tokio::spawn(async move {
                restart_acp(State(state), Path(id), Ok(Json(request)))
                    .await
                    .into_response()
            })
        };
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), claims.recv())
                .await
                .expect("restart reaches the submission barrier")
                .expect("restart claimant remains alive"),
            id
        );
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        drop(submission);

        let response = tokio::time::timeout(std::time::Duration::from_secs(10), restarting)
            .await
            .expect("restart finishes")
            .expect("restart task panicked");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "sandbox_required"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "sandbox_required");
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("Create a session with the sandbox enabled."));
        let stored = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(stored.lifecycle_generation, generation);
        assert!(
            stored.acp_establishment.is_none(),
            "policy refusal must not arm a replacement selection"
        );
        let worker = state.acp_supervisor.worker_state(&id).await;
        assert_eq!(worker, crate::daemon::AcpWorkerState::Running);
        state.acp_supervisor.test_flush_worker_commands(&id).await;
        assert!(
            commands.lock().unwrap().is_empty(),
            "no shutdown reached the worker"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_survives_request_cancellation_after_worker_retirement() {
        use crate::acp::runner_lifecycle::ProcessControl as _;
        use crate::server::managed::with_managed;
        use crate::server::test_support::managed_control_session;
        with_managed(|scope| {
            Box::pin(async move {
                let session =
                    managed_control_session(scope, "restart-disconnect", "claude", None).await;
                let state = session.state.clone();
                let id = session.id().to_owned();
                let original = session.client.lease.spawned_runner().unwrap();
                let row = find_instance(&state, &id).await.unwrap();
                let sid = session.sid.clone();
                let expected_sid = sid.clone();
                let (config, native) = scope.native_peer(
                    PathBuf::from(&row.project_path),
                    "claude",
                    "claude",
                    move |request| {
                        Some(match request["method"].as_str().unwrap() {
                            "initialize" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                        "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}),
                            "session/load" => {
                                assert_eq!(request["params"]["sessionId"], expected_sid);
                                serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
                            }
                            other => panic!(
                                "restart cannot create or prompt another conversation: {other}"
                            ),
                        })
                    },
                );
                let events = scope.bind_external_launch(&id, config);
                let lock = state.instance_lock(&id).await;
                let guard = lock.lock().await;
                let request = tokio::spawn({
                    let state = state.clone();
                    let id = id.clone();
                    async move {
                        restart_acp(
                            State(state),
                            Path(id),
                            Ok(Json(SpawnAcpRequest {
                                recovery: None,
                                agent: None,
                                model: None,
                                additional_dirs: Vec::new(),
                                provider_env: Vec::new(),
                            })),
                        )
                        .await
                        .into_response()
                    }
                });
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while state.acp_supervisor.worker_state(&id).await
                        != crate::daemon::AcpWorkerState::Absent
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the actual original retires before replacement exclusion");
                assert!(
                    !crate::acp::runner_lifecycle::SystemProcessControl::default()
                        .is_alive(original)
                );
                request.abort();
                assert!(request.await.unwrap_err().is_cancelled());
                drop(guard);
                let replacement = scope.observe_external_resume(id.clone(), events).await;
                replacement.ready().await;
                let replacement_owner = replacement.lease.spawned_runner().unwrap();
                assert_ne!(replacement_owner, original);
                assert_eq!(
                    find_instance(&state, &id)
                        .await
                        .unwrap()
                        .acp_session_id
                        .as_deref(),
                    Some(sid.as_str())
                );
                assert_eq!(
                    native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/load")
                        .count(),
                    1
                );
                assert!(!native
                    .requests()
                    .iter()
                    .any(|method| method == "session/new"));
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn backend_handoff_freezes_source_before_arming_its_explicit_new_destination() {
        use crate::acp::establishment::{AcpEstablishment, EstablishmentTarget};
        use crate::server::test_support as support;
        for superseded in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut source =
                crate::session::Instance::new("backend-source", project.path().to_str().unwrap());
            source.source_profile = "default".into();
            source.runtime = crate::session::View::Structured;
            source.agent_name = Some("claude".into());
            source.acp_session_id = Some("selected-original".into());
            source.acp_effort = Some("high".into());
            support::select_retained_for_test(&mut source);
            let id = source.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![source.clone()]);
            let state = support::build_test_app_state(vec![source.clone()]);
            support::refresh_canonical_metadata_for_test(&state).await;
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
                    .await
                    .unwrap();
            let (native, exclusion) = launch_store_for(&state, &source, exclusion).await.unwrap();
            if superseded {
                let store = native.clone();
                let source_id = id.clone();
                tokio::task::spawn_blocking(move || {
                    store.commit(&mut |rows, _| {
                        rows.iter_mut()
                            .find(|row| row.id == source_id)
                            .unwrap()
                            .resume_intent =
                            crate::session::ResumeIntent::Use("newer-user-selection".into());
                        Ok(())
                    })
                })
                .await
                .unwrap()
                .unwrap();
            }
            let before = find_instance(&state, &id).await.unwrap();
            let result = prepare_agent_switch(
                native,
                source,
                "codex".into(),
                Some("selected-model".into()),
            )
            .await;
            let retained = find_instance(&state, &id).await.unwrap();
            if superseded {
                assert!(result
                    .unwrap_err()
                    .is::<crate::session::LifecycleReservationError>());
                assert_eq!(
                    serde_json::to_value(&retained).unwrap(),
                    serde_json::to_value(&before).unwrap()
                );
            } else {
                let attempt = result.unwrap();
                assert_eq!(attempt.target, EstablishmentTarget::New);
                assert_eq!(attempt.preimage.agent_name.as_deref(), Some("codex"));
                assert_eq!(retained.agent_name.as_deref(), Some("codex"));
                assert_eq!(retained.agent_model.as_deref(), Some("selected-model"));
                assert_eq!(retained.acp_effort, None);
                assert_eq!(retained.acp_session_id, None);
                assert!(
                    matches!(&retained.acp_establishment, Some(AcpEstablishment::Pending { attempt: recorded, .. })
                    if recorded.as_ref() == attempt.as_ref())
                );
                assert!(
                    attempt.producer.is_none(),
                    "a durable proposal is not an issued Native operation"
                );
            }
            assert_eq!(
                state.acp_supervisor.worker_state(&id).await,
                crate::daemon::AcpWorkerState::Absent
            );
            drop(exclusion);
        }
    }

    /// Both stores get the switch, and nothing adapter-specific survives it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_persists_its_model_to_both_stores() {
        use crate::session::test_support::isolate_app_dir;
        let profile = "default";

        // (requested model, what both stores must hold afterwards)
        for (requested, expected) in [(Some("gpt-5.6-sol"), Some("gpt-5.6-sol")), (None, None)] {
            let _tmp = isolate_app_dir();
            let mut inst = crate::session::Instance::new("claude", "/tmp/aoe-switch-model");
            inst.runtime = crate::session::View::Structured;
            inst.source_profile = profile.into();
            inst.agent_name = Some("claude".to_string());
            inst.agent_model = Some("claude-fable-5-1".to_string());
            inst.acp_effort = Some("high".to_string());
            inst.acp_session_id = Some("acp-old".to_string());
            let id = inst.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                profile,
                vec![inst.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![inst]);

            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let launch_row = find_instance(&state, &id).await.unwrap();
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
                    .await
                    .unwrap();
            let (native, _exclusion) = launch_store_for(&state, &launch_row, exclusion)
                .await
                .unwrap();
            prepare_agent_switch(
                native,
                launch_row,
                "codex".into(),
                requested.map(str::to_owned),
            )
            .await
            .unwrap();

            let on_disk = crate::server::test_support::load_instances_from_disk_for_test(profile);
            let stored = on_disk.iter().find(|i| i.id == id).expect("seeded row");
            assert_eq!(stored.agent_name.as_deref(), Some("codex"));
            assert_eq!(
                stored.agent_model.as_deref(),
                expected,
                "requested {requested:?}: the disk row is what a restart reads"
            );
            assert_eq!(stored.acp_session_id, None);
            assert_eq!(stored.acp_effort, None);
            assert!(stored.terminal_rebind_pending);

            let memory = state.instances.read().await;
            let live = memory.iter().find(|i| i.id == id).expect("instance");
            assert_eq!(live.agent_model.as_deref(), expected);
            assert_eq!(live.agent_name.as_deref(), Some("codex"));
        }
    }

    /// A failed destination write never grants the new backend native authority.
    /// The old actor is retired; storage recovery permits one deliberate retry.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_agent_switch_write_stops_the_target_and_a_retry_recovers() {
        use crate::acp::runner_lifecycle::ProcessControl as _;
        use crate::server::managed::with_managed;
        use crate::server::test_support as support;
        with_managed(|scope| Box::pin(async move {
            let session = support::managed_control_session(scope, "failed-backend-write", "claude", None).await;
            let state = session.state.clone();
            let id = session.id().to_owned();
            let original = session.client.lease.spawned_runner().unwrap();
            let switch = || async {
                switch_acp_agent(State(state.clone()), Path(id.clone()),
                    Ok(Json(SwitchAgentRequest { target: "codex".into(), model: None, reason: None })),
                ).await.into_response()
            };
            let switched = || state.acp_event_store.replay_from(&id, 0).unwrap().iter()
                .filter(|stored| matches!(stored.event.as_ref(), crate::acp::Event::AgentSwitched { .. })).count();
            let failure = support::fail_session_writes_for_test("test");
            let response = switch().await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert!(!status.is_success(), "{}", String::from_utf8_lossy(&body));
            assert!(!crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(original));
            assert!(!state.acp_supervisor.is_running(&id).await);
            assert_eq!(switched(), 0);
            assert_eq!(state.telemetry_structured.agent_switches.load(std::sync::atomic::Ordering::Relaxed), 0);
            for row in [
                find_instance(&state, &id).await.unwrap(),
                support::load_instances_from_disk_for_test("test").into_iter().find(|row| row.id == id).unwrap(),
            ] {
                assert_eq!(row.agent_name.as_deref(), Some("claude"));
                assert_eq!(row.acp_session_id.as_deref(), Some(session.sid.as_str()));
            }
            drop(failure);
            support::accept_runtime_read_cache_for_test(&state).await;
            session.client.shutdown().await.expect("settle only the exact original retirement");
            let row = find_instance(&state, &id).await.unwrap();
            let (config, native) = scope.native_peer(
                PathBuf::from(&row.project_path), "codex", &row.tool,
                |request| Some(match request["method"].as_str().unwrap() {
                    "initialize" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                        "result":{"protocolVersion":1,"agentCapabilities":{}}}),
                    "session/new" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                        "result":{"sessionId":"new-explicit-backend-conversation"}}),
                    other => panic!("backend switch cannot reuse the previous backend's Native SID: {other}"),
                }),
            );
            let events = scope.bind_external_launch(&id, config);
            let response = switch().await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let replacement = scope.observe_external_resume(id.clone(), events).await;
            replacement.ready().await;
            assert_ne!(replacement.lease.spawned_runner(), Some(original));
            assert_eq!(switched(), 1);
            assert_eq!(state.telemetry_structured.agent_switches.load(std::sync::atomic::Ordering::Relaxed), 1);
            for row in [
                find_instance(&state, &id).await.unwrap(),
                support::load_instances_from_disk_for_test("test").into_iter().find(|row| row.id == id).unwrap(),
            ] {
                assert_eq!(row.agent_name.as_deref(), Some("codex"));
                assert_eq!(row.acp_effort, None);
                assert_eq!(row.acp_session_id.as_deref(), Some("new-explicit-backend-conversation"));
            }
            assert_eq!(native.requests().iter().filter(|method| *method == "session/new").count(), 1);
            assert!(!native.requests().iter().any(|method| method == "session/load"));
        })).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn agent_switch_keeps_its_unissued_destination_after_client_disconnect() {
        use crate::server::managed::with_managed;
        use crate::server::test_support as support;

        with_managed(|scope| {
            Box::pin(async move {
                let session =
                    support::managed_control_session(scope, "switch-disconnect", "claude", None)
                        .await;
                let state = session.state.clone();
                let id = session.id().to_owned();
                let row = find_instance(&state, &id).await.unwrap();
                let (initialize_seen, initialize_observed) = tokio::sync::oneshot::channel();
                let mut initialize_seen = Some(initialize_seen);
                let (config, native) = scope.native_peer(
                    PathBuf::from(&row.project_path),
                    "codex",
                    &row.tool,
                    move |request| match request["method"].as_str().unwrap() {
                        "initialize" => {
                            initialize_seen
                                .take()
                                .unwrap()
                                .send(request.clone())
                                .unwrap();
                            None
                        }
                        "session/new" => Some(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"],
                            "result": {"sessionId": "switched-after-disconnect"}
                        })),
                        other => panic!("unexpected switch request: {other}"),
                    },
                );
                let events = scope.bind_external_launch(&id, config);
                let request = tokio::spawn({
                    let state = state.clone();
                    let id = id.clone();
                    async move {
                        switch_acp_agent(
                            State(state),
                            Path(id),
                            Ok(Json(SwitchAgentRequest {
                                target: "codex".into(),
                                model: None,
                                reason: None,
                            })),
                        )
                        .await
                        .into_response()
                    }
                });
                let deadline = std::time::Duration::from_secs(10);
                let initialize = tokio::time::timeout(deadline, initialize_observed)
                    .await
                    .expect("replacement starts before response cancellation")
                    .unwrap();
                request.abort();
                assert!(request.await.err().unwrap().is_cancelled());

                crate::server::acp_reconciler::recover_unissued_switches(&state).await;
                let pending = find_instance(&state, &id).await.unwrap();
                assert_eq!(pending.agent_name.as_deref(), Some("codex"));
                assert!(pending.unissued_acp_switch().is_some());
                native
                    .send(serde_json::json!({
                        "jsonrpc": "2.0", "id": initialize["id"],
                        "result": {"protocolVersion": 1, "agentCapabilities": {}}
                    }))
                    .await;
                let replacement = scope.observe_external_resume(id.clone(), events).await;
                replacement.ready().await;
                tokio::time::timeout(deadline, async {
                    loop {
                        let events = state.acp_event_store.replay_from(&id, 0).unwrap();
                        if events.iter().any(|stored| {
                            matches!(
                                stored.event.as_ref(),
                                crate::acp::Event::AgentSwitched { to, .. } if to == "codex"
                            )
                        }) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("handoff completes without the HTTP response");
                let saved = support::load_instances_from_disk_for_test("test");
                let row = saved.iter().find(|row| row.id == id).unwrap();
                assert_eq!(
                    row.acp_session_id.as_deref(),
                    Some("switched-after-disconnect")
                );
                assert_eq!(
                    native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/new")
                        .count(),
                    1
                );
            })
        })
        .await;
    }

    /// The pick reaches both stores, and the model resets to the provider's
    /// default: ids are provider-specific, and a resumed transcript would
    /// otherwise keep its old one. Everything naming the conversation survives, because the
    /// provider changes where the tokens come from, not which transcript is
    /// resumed.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_persists_the_pick_and_resets_the_model() {
        use crate::session::test_support::isolate_app_dir;
        let profile = "default";

        for provider in crate::plugin::bundled_agents::providers("claude") {
            let provider = provider.id.as_str();
            let _tmp = isolate_app_dir();
            let mut inst = crate::session::Instance::new("claude", "/tmp/aoe-switch-provider");
            inst.source_profile = profile.into();
            inst.runtime = crate::session::View::Structured;
            inst.agent_name = Some("claude".to_string());
            inst.agent_model = Some("claude-fable-5-1".to_string());
            inst.acp_effort = Some("high".to_string());
            inst.acp_session_id = Some("acp-old".to_string());
            let id = inst.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                profile,
                vec![inst.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![inst]);

            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let expected = find_instance(&state, &id).await.unwrap();
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
                    .await
                    .unwrap();
            let (native, exclusion) = launch_store_for(&state, &expected, exclusion)
                .await
                .unwrap();
            let model = crate::acp::AgentRegistry::with_defaults()
                .provider_switch_model("claude", &crate::session::config::SessionConfig::default());
            persist_provider_switch(
                native.switching_to(provider),
                &expected,
                provider,
                model.as_deref(),
                exclusion,
            )
            .await
            .expect("persisting the pick");

            let on_disk = crate::server::test_support::load_instances_from_disk_for_test(profile);
            let stored = on_disk.iter().find(|i| i.id == id).expect("seeded row");
            assert_eq!(
                stored.agent_provider.as_deref(),
                Some(provider),
                "the disk row is what a restart reads"
            );
            assert_eq!(stored.agent_model.as_deref(), Some(PROVIDER_DEFAULT_MODEL));
            assert_eq!(stored.acp_session_id.as_deref(), Some("acp-old"));
            assert_eq!(stored.acp_effort.as_deref(), Some("high"));

            let memory = state.instances.read().await;
            let live = memory.iter().find(|i| i.id == id).expect("instance");
            assert_eq!(live.agent_provider.as_deref(), Some(provider));
            assert_eq!(live.agent_model.as_deref(), Some(PROVIDER_DEFAULT_MODEL));
        }
    }

    const PROVIDER_DEFAULT_MODEL: &str = crate::session::Instance::ACP_PROVIDER_DEFAULT_MODEL;

    fn switch_recovery_source(title: &str) -> crate::session::Instance {
        use crate::acp::establishment::AcpEstablishment;

        let mut row = crate::session::Instance::new(title, "/tmp/aoe-provider-recovery");
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.agent_name = Some("claude".into());
        row.agent_provider = Some("bedrock".into());
        row.agent_model = Some("claude-fable-5-1".into());
        row.acp_effort = Some("high".into());
        row.acp_session_id = Some("acp-retained".into());
        row.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: uuid::Uuid::new_v4().to_string().parse().unwrap(),
        });
        row
    }

    async fn persist_switch_recovery_attempt(
        state: &Arc<AppState>,
        source: &crate::session::Instance,
        agent_switch: bool,
        bound: bool,
        dispatched: bool,
    ) {
        use crate::acp::establishment::{AcpEstablishment, EstablishmentDispatch};

        let exclusion =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &source.id, true)
                .await
                .unwrap();
        let (store, exclusion) = launch_store_for(state, source, exclusion).await.unwrap();
        let (exclusion, attempt) = if agent_switch {
            let attempt = prepare_agent_switch(
                store.clone(),
                source.clone(),
                "codex".into(),
                Some("destination-model".into()),
            )
            .await
            .unwrap();
            (exclusion, attempt)
        } else {
            persist_provider_switch(
                store.clone().switching_to("vertex"),
                source,
                "vertex",
                Some("default"),
                exclusion,
            )
            .await
            .unwrap()
        };
        if bound {
            let id = source.id.clone();
            tokio::task::spawn_blocking(move || {
                let storage = store.storage();
                let _lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
                let producer = uuid::Uuid::new_v4();
                store
                    .commit_unissued_selection(&mut |rows, _| {
                        let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                        row.bind_acp_producer(storage, &attempt, producer)?;
                        Ok(())
                    })
                    .unwrap();
                if dispatched {
                    // Model the runner's durable dispatch write without refreshing memory.
                    storage
                        .update_complete(|rows, _| {
                            let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                            let Some(AcpEstablishment::Pending { dispatch, .. }) =
                                row.acp_establishment.as_mut()
                            else {
                                panic!("switch must still be pending");
                            };
                            *dispatch = Some(EstablishmentDispatch::MayHaveIssued);
                            Ok(())
                        })
                        .unwrap();
                }
            })
            .await
            .unwrap();
        }
        drop(exclusion);
    }

    fn assert_switch_selection_matches(
        actual: &crate::session::Instance,
        expected: &crate::session::Instance,
    ) {
        assert_eq!(
            actual.acp_establishment, expected.acp_establishment,
            "row {}: durable establishment differs",
            expected.id
        );
        assert_eq!(actual.agent_name, expected.agent_name);
        assert_eq!(actual.agent_provider, expected.agent_provider);
        assert_eq!(actual.agent_model, expected.agent_model);
        assert_eq!(actual.acp_session_id, expected.acp_session_id);
        assert_eq!(actual.acp_effort, expected.acp_effort);
        assert_eq!(
            actual.terminal_rebind_pending,
            expected.terminal_rebind_pending
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn switch_recovery_requires_an_exact_durable_unissued_attempt() {
        use crate::server::test_support as support;

        for (agent_switch, bound, dispatched) in [
            (false, false, false),
            (false, true, false),
            (false, true, true),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let profile = "default";
            let row = switch_recovery_source("claude");
            let id = row.id.clone();
            let state = durable_stop_state(row).await;
            let source = find_instance(&state, &id).await.unwrap();
            let live_request = state.acp_supervisor.begin_switch_request(&id).unwrap();
            persist_switch_recovery_attempt(&state, &source, agent_switch, bound, dispatched).await;

            crate::server::acp_reconciler::recover_unissued_switches(&state).await;
            let disk = support::load_instances_from_disk_for_test(profile);
            if agent_switch {
                assert_eq!(disk[0].agent_name.as_deref(), Some("codex"));
            } else {
                assert_eq!(disk[0].agent_provider.as_deref(), Some("vertex"));
            }
            drop(live_request);
            if dispatched {
                // Dispatch updates disk directly. Recovery must reject the stale memory witness.
                crate::server::acp_reconciler::recover_unissued_switches(&state).await;
                let saved = support::load_instances_from_disk_for_test(profile);
                assert_eq!(saved[0].acp_establishment, disk[0].acp_establishment);
            }
            drop(state);
            let disk_establishment = disk[0].acp_establishment.clone();
            let restarted = support::build_test_app_state(disk);
            support::refresh_canonical_metadata_for_test(&restarted).await;
            crate::server::acp_reconciler::recover_unissued_switches(&restarted).await;

            let saved = support::load_instances_from_disk_for_test(profile);
            let live = find_instance(&restarted, &id).await.unwrap();
            for recovered in [&saved[0], &live] {
                if agent_switch && dispatched {
                    assert_eq!(recovered.agent_name.as_deref(), Some("codex"));
                    assert_eq!(recovered.agent_model.as_deref(), Some("destination-model"));
                    assert_eq!(recovered.acp_session_id, None);
                    assert_eq!(recovered.acp_effort, None);
                    assert_eq!(recovered.acp_establishment, disk_establishment);
                    assert!(recovered.require_resolved_acp_selection().is_err());
                    continue;
                }
                if dispatched {
                    assert_eq!(recovered.agent_name, source.agent_name);
                    assert_eq!(recovered.acp_session_id, source.acp_session_id);
                    assert_eq!(recovered.acp_effort, source.acp_effort);
                    assert_eq!(recovered.agent_provider.as_deref(), Some("vertex"));
                    assert_eq!(
                        recovered.agent_model.as_deref(),
                        Some(PROVIDER_DEFAULT_MODEL)
                    );
                    assert!(recovered.require_resolved_acp_selection().is_err());
                } else {
                    assert_switch_selection_matches(recovered, &source);
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn switch_recovery_skips_contended_rows_until_the_next_sweep() {
        use crate::server::acp_reconciler::recover_unissued_switches;
        use crate::server::test_support as support;
        use crate::session::Instance;
        use std::time::Duration;

        let _home = crate::session::test_support::isolate_app_dir();
        let sources =
            ["switch-file-lock", "switch-submission", "switch-ready"].map(switch_recovery_source);
        let state = support::build_native_test_app_state(sources.to_vec()).await;
        for source in &sources {
            let row = find_instance(&state, &source.id).await.unwrap();
            persist_switch_recovery_attempt(&state, &row, true, true, false).await;
        }

        let pending = state.instances.read().await.clone();
        let [file_pending, submission_pending, ready_pending] = pending.as_slice() else {
            panic!("expected exactly three switch candidates");
        };
        assert_eq!(
            [&file_pending.id, &submission_pending.id, &ready_pending.id],
            sources.each_ref().map(|row| &row.id),
            "both contended rows must precede the available row in the sweep"
        );
        for row in &pending {
            assert!(row.unissued_acp_switch().unwrap().producer.is_some());
        }

        let id = file_pending.id.clone();
        let file_lock = tokio::task::spawn_blocking(move || {
            crate::session::Storage::open_unwatched("default")
                .unwrap()
                .acquire_instance_lifecycle_lock(&id)
                .unwrap()
        })
        .await
        .unwrap();
        let submission_lock = state
            .session_service
            .prompt_submission(&submission_pending.id)
            .await;

        let deadline = Duration::from_secs(10);
        let mut first_pass = std::pin::pin!(recover_unissued_switches(&state));
        if tokio::time::timeout(deadline, first_pass.as_mut())
            .await
            .is_err()
        {
            // Let even a regressed blocking sweep finish before the isolated store is removed.
            drop((file_lock, submission_lock));
            tokio::time::timeout(deadline, first_pass)
                .await
                .expect("sweep does not finish even after releasing both locks");
            panic!("switch recovery stalled behind a contended row");
        }

        let assert_rows = |rows: &[Instance], expected: [&Instance; 3]| {
            for expected in expected {
                let actual = rows.iter().find(|row| row.id == expected.id).unwrap();
                assert_switch_selection_matches(actual, expected);
            }
        };
        let expected = [file_pending, submission_pending, &sources[2]];
        assert_rows(
            &support::load_instances_from_disk_for_test("default"),
            expected,
        );
        assert_rows(&state.instances.read().await[..], expected);

        drop((file_lock, submission_lock));
        tokio::time::timeout(deadline, recover_unissued_switches(&state))
            .await
            .expect("the next sweep finishes after releasing both locks");
        let expected = sources.each_ref();
        assert_rows(
            &support::load_instances_from_disk_for_test("default"),
            expected,
        );
        assert_rows(&state.instances.read().await[..], expected);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_refuses_a_negotiated_autonomous_turn() {
        use crate::server::{managed::with_managed, test_support};
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = test_support::managed_control_session(
                    scope,
                    "provider-autonomous",
                    "claude",
                    None,
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                let run = uuid::Uuid::new_v4();
                live.native
                    .send(
                        serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                    "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc"}}),
                    )
                    .await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let event = live
                            .client
                            .next_event()
                            .await
                            .expect("Native stream is open");
                        if matches!(event, crate::acp::state::Event::ThinkingStarted) {
                            break;
                        }
                    }
                })
                .await
                .expect("autonomous start reaches the journal");
                let control = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(!control.turn_active && control.native_autonomous_active);

                let response = switch_acp_provider(
                    State(state.clone()),
                    Path(id.clone()),
                    Ok(Json(SwitchProviderRequest {
                        provider: "vertex".into(),
                        switch_id: None,
                    })),
                )
                .await
                .into_response();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "turn_active");
                assert!(state.acp_supervisor.is_running(&id).await);
            })
        })
        .await;
    }

    /// The switch tears the worker down, so a busy worker, or one whose last
    /// teardown is unproven, is refused before the row or container changes.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_refuses_a_busy_or_unsettled_worker() {
        use crate::server::managed::with_managed;
        use crate::server::test_support as support;
        with_managed(|scope| {
            Box::pin(async move {
                let mut session =
                    support::managed_control_session(scope, "provider-busy", "claude", None).await;
                let prompt = session.start_prompt("still working").await;
                let state = session.state.clone();
                let id = session.id().to_owned();
                let before = find_instance(&state, &id).await.unwrap();
                let original = session
                    .client
                    .lease
                    .spawned_runner()
                    .expect("actual Native actor");
                let response = switch_acp_provider(
                    State(state.clone()),
                    Path(id.clone()),
                    Ok(Json(SwitchProviderRequest {
                        provider: "vertex".into(),
                        switch_id: None,
                    })),
                )
                .await
                .into_response();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "turn_active");
                let message = body["message"].as_str().unwrap();
                assert!(message.starts_with("The session ") && message.contains("still working"));
                assert!(!message.contains(&id) && !message.contains("turn_active"));
                assert!(state.acp_supervisor.take_respawn_requests().is_empty());
                assert!(state.acp_supervisor.is_running(&id).await);
                assert_eq!(session.client.lease.spawned_runner(), Some(original));
                let after = find_instance(&state, &id).await.unwrap();
                assert_eq!(
                    serde_json::to_value(&after).unwrap(),
                    serde_json::to_value(&before).unwrap()
                );
                let stored = support::load_instances_from_disk_for_test("test")
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert_eq!(stored.agent_provider, before.agent_provider);
                assert_eq!(stored.agent_model, before.agent_model);
                assert!(!session
                    .native
                    .requests()
                    .iter()
                    .any(|method| method == "session/cancel"));
                session.finish_prompt(&prompt, None).await;
            })
        })
        .await;

        let profile = "default";
        {
            let case = "unproven stop";
            let code = "worker_not_stopped";
            let _tmp = crate::session::test_support::isolate_app_dir();
            let mut inst = crate::session::Instance::new("claude", "/tmp/aoe-switch-provider-gate");
            inst.source_profile = profile.into();
            inst.runtime = crate::session::View::Structured;
            inst.agent_name = Some("claude".to_string());
            inst.agent_model = Some("claude-fable-5-1".to_string());
            support::select_retained_for_test(&mut inst);
            let id = inst.id.clone();
            support::seed_instances_on_disk_for_test(profile, vec![inst.clone()]);
            let state = support::build_test_app_state(vec![inst]);
            support::refresh_canonical_metadata_for_test(&state).await;
            let lease = state.acp_supervisor.test_hold_stopping(&id).unwrap();

            let response = switch_acp_provider(
                State(Arc::clone(&state)),
                Path(id.clone()),
                Ok(Json(SwitchProviderRequest {
                    provider: "vertex".to_string(),
                    switch_id: None,
                })),
            )
            .await
            .into_response();

            assert_eq!(response.status(), StatusCode::CONFLICT, "{case}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], code, "{case}");
            let on_disk = crate::server::test_support::load_instances_from_disk_for_test(profile);
            let memory = state.instances.read().await;
            for row in [
                on_disk.iter().find(|i| i.id == id),
                memory.iter().find(|i| i.id == id),
            ] {
                let row = row.expect("seeded row");
                assert_eq!(row.agent_provider, None, "{case}");
                assert_eq!(
                    row.agent_model.as_deref(),
                    Some("claude-fable-5-1"),
                    "{case}"
                );
            }
            state.acp_supervisor.test_settle_stopping(&lease);
        }
    }

    /// The state of a daemon that holds `inst` on disk and in memory: a launch opens the
    /// stored row, so a row only in memory is a session whose source is unavailable.
    #[cfg(unix)]
    async fn seeded_state(mut inst: crate::session::Instance) -> Arc<AppState> {
        inst.source_profile = "default".to_string();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_gate_acp_ensure_is_409() {
        use crate::session::SandboxLoginRequired;
        let app_dir = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(app_dir.path());
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let mut inst = crate::session::Instance::new("login gate", "/tmp/aoe-login-gate-acp");
        inst.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut inst);
        inst.agent_name = Some("claude".to_string());
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-login-gate".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        inst.source_profile = "default".to_string();
        let id = inst.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let exclusion =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
                .await
                .unwrap();
        let Ok((native, exclusion)) = launch_store_for(&state, &inst, exclusion).await else {
            panic!("the launch store opens for a seeded row");
        };
        let err = match crate::server::acp_sandbox::ensure_container_for_session(
            native,
            inst.clone(),
            exclusion,
        )
        .await
        {
            Ok(_) => panic!("a launch that needs the login came up"),
            Err(err) => err,
        };
        assert_eq!(
            err.downcast_ref::<SandboxLoginRequired>(),
            Some(&crate::session::test_support::login_required_under(
                "claude",
                app_dir.path()
            )),
            "{err:#}"
        );

        let response = spawn_acp(
            State(Arc::clone(&state)),
            Path(id.clone()),
            Ok(Json(SpawnAcpRequest {
                recovery: None,
                agent: None,
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "error": "sandbox_login_required",
                "message": "sandbox login required for claude: run `aoe sandbox login --tool claude`",
                "tool": "claude",
                "profile": crate::session::config::effective_profile(""),
            })
        );
        assert!(!state.acp_supervisor.is_running(&id).await);
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap_or_default(),
            "",
            "the gate runs before any runtime call"
        );
    }

    /// An API key supplied only in the spawn request is the launch's auth route, as the
    /// launch forwards it, so it is admitted without the OAuth login; the same request
    /// without a usable key stays refused. The key is read for the decision only: it
    /// reaches no stored row, event, hold record, response or log.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_gate_acp_spawn_admits_a_request_only_api_key() {
        const SECRET: &str = "sk-ant-request-only-secret-0123456789";
        let app_dir = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(app_dir.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]);
        let logs = crate::session::test_support::LogCapture::start();
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let mut inst = crate::session::Instance::new("login gate key", "/tmp/aoe-login-gate-key");
        inst.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut inst);
        inst.agent_name = Some("claude".to_string());
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-login-gate-key".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let id = inst.id.clone();
        let state = seeded_state(inst).await;
        let spawn = |key: Option<&str>| {
            let state = Arc::clone(&state);
            let id = id.clone();
            let provider_env = key
                .map(|value| EnvPair {
                    key: "ANTHROPIC_API_KEY".to_string(),
                    value: value.to_string(),
                })
                .into_iter()
                .collect();
            async move {
                let response = spawn_acp(
                    State(state),
                    Path(id),
                    Ok(Json(SpawnAcpRequest {
                        recovery: None,
                        agent: None,
                        model: None,
                        additional_dirs: Vec::new(),
                        provider_env,
                    })),
                )
                .await
                .into_response();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let runtime_calls = || std::fs::read_to_string(&calls).unwrap_or_default();

        for (label, key) in [("no key", None), ("empty key", Some(""))] {
            let (status, body) = spawn(key).await;
            assert_eq!(status, StatusCode::CONFLICT, "{label}: {body}");
            assert!(body.contains("sandbox_login_required"), "{label}: {body}");
            assert_eq!(runtime_calls(), "", "{label}: the gate runs first");
        }

        let (status, body) = spawn(Some(SECRET)).await;
        assert_ne!(status, StatusCode::CONFLICT, "{body}");
        assert!(!body.contains("sandbox_login_required"), "{body}");
        assert!(
            !runtime_calls().is_empty(),
            "admitted: the launch reached the container runtime"
        );
        assert!(
            state
                .session_service
                .sandbox_login
                .held_origin(&id)
                .is_none(),
            "no hold record"
        );

        // Nothing of the key outlives the request.
        assert!(!body.contains(SECRET), "response body");
        assert!(!logs.contents().contains(SECRET), "log output");
        assert!(
            !format!("{:?}", state.acp_event_store.replay_from(&id, 0)).contains(SECRET),
            "event log"
        );
        for inst in state.instances.read().await.iter() {
            let row = serde_json::to_string(inst).unwrap();
            assert!(!row.contains(SECRET), "session row");
        }
        let mut dirs = vec![app_dir.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    let found = bytes
                        .windows(SECRET.len())
                        .any(|window| window == SECRET.as_bytes());
                    assert!(!found, "{} holds the request key", path.display());
                }
            }
        }

        // A launch resumed without the request is gated on what is stored.
        let (status, _) = spawn(None).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a later launch without the key"
        );
    }

    /// The agent a spawn request selects is the one the launch runs, so admission reads its
    /// adapter's allowlist, not the stored agent's: a daemon `ANTHROPIC_API_KEY` counts when
    /// the selected adapter forwards it and not when it does not. Without a request agent
    /// the stored one decides, and the selection is never stored.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_gate_acp_spawn_admits_on_the_selected_agents_allowlist() {
        let app_dir = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(app_dir.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&[
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]);
        let _host =
            crate::session::test_support::EnvGuard::set(&[("ANTHROPIC_API_KEY", "sk-daemon")]);
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let session = |stored: &str| {
            let mut inst =
                crate::session::Instance::new("login gate agent", "/tmp/aoe-login-gate-agent");
            inst.tool = "claude".to_string();
            inst.runtime = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut inst);
            inst.agent_name = Some(stored.to_string());
            inst.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "aoe-login-gate-agent".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            inst
        };
        let runtime_calls = || std::fs::read_to_string(&calls).unwrap_or_default();

        // (stored agent, requested agent, admitted)
        let cases = [
            ("codex", Some("claude"), true),
            ("claude", Some("codex"), false),
            ("claude", None, true),
            ("codex", None, false),
            ("claude", Some("claude"), true),
        ];
        for (stored, requested, admitted) in cases {
            let inst = session(stored);
            let id = inst.id.clone();
            let state = seeded_state(inst).await;
            let before = runtime_calls();
            let response = spawn_acp(
                State(Arc::clone(&state)),
                Path(id.clone()),
                Ok(Json(SpawnAcpRequest {
                    recovery: None,
                    agent: requested.map(str::to_string),
                    model: None,
                    additional_dirs: Vec::new(),
                    provider_env: Vec::new(),
                })),
            )
            .await
            .into_response();
            let label = format!("stored {stored}, requested {requested:?}");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body).into_owned();
            if admitted {
                assert_ne!(status, StatusCode::CONFLICT, "{label}: {body}");
                assert_ne!(runtime_calls(), before, "{label}: reached the runtime");
            } else {
                assert_eq!(status, StatusCode::CONFLICT, "{label}: {body}");
                assert!(body.contains("sandbox_login_required"), "{label}: {body}");
                assert_eq!(runtime_calls(), before, "{label}: held before the runtime");
            }
            let stored_now = state
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == id)
                .and_then(|i| i.agent_name.clone());
            assert_eq!(
                stored_now.as_deref(),
                Some(stored),
                "{label}: not persisted"
            );
        }
    }

    /// A `before_start` hook that fails while a switch's target launch is admitted answers
    /// 502 in fixed words, before the old worker is stopped; a switch queues nothing.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_gate_switch_hook_failure_is_a_502_with_fixed_text() {
        let app_dir = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(app_dir.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]);
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
            c.host_hooks.before_start = vec!["echo sekret-token >&2; exit 3".to_string()];
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let project = app_dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut inst = crate::session::Instance::new("hook switch", project.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut inst);
        inst.agent_name = Some("claude".to_string());
        inst.acp_load_session_capable = Some(true);
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-hook-switch-fail".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let id = inst.id.clone();
        let state = seeded_state(inst).await;
        state
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
            .await;
        let response = switch_acp_agent(
            State(Arc::clone(&state)),
            Path(id.clone()),
            Ok(Json(SwitchAgentRequest {
                target: "codex".to_string(),
                model: None,
                reason: None,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "before_start_hook_failed");
        assert_eq!(body["message"], "the before_start hook failed");
        assert!(!body.to_string().contains("sekret-token"), "{body}");
        assert!(
            state.acp_supervisor.is_running(&id).await,
            "refused before the old worker was stopped"
        );
    }

    /// A prompt accepted before the worker's session was assigned
    /// reaches the replacement exactly once and does not end Stopped.
    #[tokio::test]
    #[serial_test::serial]
    async fn restart_carries_prompts_accepted_before_assignment() {
        #[derive(Clone, Copy, PartialEq)]
        enum Replacement {
            /// Establishes a session, taking its carried prompts.
            Takes,
            /// Fails before any session exists.
            Fails,
            /// Waits for a force stop, then takes what is left.
            ForceStopped,
            /// Waits for a user stop, then takes what is left.
            UserStopped,
        }
        struct Case {
            name: &'static str,
            /// Carried to the old worker by an earlier restart, still undelivered.
            carried: &'static [&'static str],
            prompts: &'static [&'static str],
            assigned_first: bool,
            /// A force stop lands on the old worker before the restart.
            force_stop_first: bool,
            replacement: Replacement,
            delivered: &'static [&'static str],
            /// Whether the old worker's stop owes a published `Stopped`; test
            /// workers never publish it, so the debt is what shows the policy.
            old_stop_publishes: bool,
            /// `Stopped` events with these reasons end up published.
            stopped: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "one carried",
                carried: &[],
                prompts: &["a"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &["a"],
                old_stop_publishes: false,
                stopped: &[],
            },
            Case {
                name: "two carried in order",
                carried: &[],
                prompts: &["a", "b"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &["a", "b"],
                old_stop_publishes: false,
                stopped: &[],
            },
            Case {
                name: "no replay after assignment",
                carried: &[],
                prompts: &["a"],
                assigned_first: true,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &[],
                old_stop_publishes: true,
                stopped: &[],
            },
            Case {
                name: "second restart of an assigned worker keeps its Stopped",
                carried: &["b"],
                prompts: &[],
                assigned_first: true,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &["b"],
                old_stop_publishes: true,
                stopped: &[],
            },
            Case {
                name: "nothing carried",
                carried: &[],
                prompts: &[],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &[],
                old_stop_publishes: true,
                stopped: &[],
            },
            Case {
                name: "replacement fails to start",
                carried: &[],
                prompts: &["a", "b"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::Fails,
                delivered: &[],
                old_stop_publishes: false,
                stopped: &["user_stopped"],
            },
            Case {
                name: "force stop during handoff",
                carried: &[],
                prompts: &["a"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::ForceStopped,
                delivered: &[],
                old_stop_publishes: false,
                stopped: &["user_forced"],
            },
            Case {
                name: "user stop during handoff",
                carried: &[],
                prompts: &["a"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::UserStopped,
                delivered: &[],
                old_stop_publishes: false,
                stopped: &["user_stopped"],
            },
            Case {
                name: "second restart carries the earlier carried prompt first",
                carried: &["a"],
                prompts: &["b"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &["a", "b"],
                old_stop_publishes: false,
                stopped: &[],
            },
            Case {
                name: "second restart with nothing newly typed",
                carried: &["a"],
                prompts: &[],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::Takes,
                delivered: &["a"],
                old_stop_publishes: false,
                stopped: &[],
            },
            Case {
                name: "force stop before the restart",
                carried: &[],
                prompts: &["a"],
                assigned_first: false,
                force_stop_first: true,
                replacement: Replacement::Takes,
                delivered: &[],
                old_stop_publishes: true,
                stopped: &["user_forced"],
            },
            Case {
                name: "user stop after the second restart",
                carried: &["a"],
                prompts: &["b"],
                assigned_first: false,
                force_stop_first: false,
                replacement: Replacement::UserStopped,
                delivered: &[],
                old_stop_publishes: false,
                stopped: &["user_stopped"],
            },
        ];
        for case in cases {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut instance = crate::session::Instance::new("carry", "/tmp/aoe-restart-carry");
            instance.runtime = crate::session::View::Structured;
            instance.agent_name = Some("claude".into());
            instance.source_profile = "default".into();
            crate::server::test_support::seed_applied_acp_selection_for_test(&mut instance);
            let id = instance.id.clone();

            let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
            let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel::<()>();
            let resume_rx = Arc::new(std::sync::Mutex::new(Some(resume_rx)));
            let replacement = case.replacement;
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _| {
                let (seen, started) = (seen_tx.clone(), started_tx.clone());
                let resume = resume_rx.lock().unwrap().take();
                Box::pin(async move {
                    let carried = config
                        .launch_lease
                        .and_then(|lease| lease.carried_prompts())
                        .expect("a restart launch owns the carried prompts");
                    started.send(()).expect("test receiver remains open");
                    if matches!(
                        replacement,
                        Replacement::ForceStopped | Replacement::UserStopped
                    ) {
                        resume
                            .expect("one launch")
                            .await
                            .expect("test releases launch");
                    }
                    if replacement != Replacement::Fails {
                        seen.send(carried.take_texts_for_test())
                            .expect("test receiver remains open");
                    }
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "replacement ends the launch".into(),
                    ))
                })
            });
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![instance.clone()],
                launcher,
            );
            crate::server::test_support::seed_native_rows_for_test(&state).await;
            state
                .acp_supervisor
                .test_insert_unassigned_worker(&id)
                .await;
            let old_lease = state
                .acp_supervisor
                .test_current_lease(&id)
                .expect("worker installed");
            state
                .acp_supervisor
                .test_bind_native_scope(&old_lease, &instance);
            old_lease.set_carried_prompts(crate::acp::acp_client::CarriedPrompts::for_test(
                case.carried,
            ));
            for text in case.prompts {
                state
                    .acp_supervisor
                    .send_prompt(&id, text, text, &[])
                    .await
                    .expect("worker accepts the prompt");
            }
            state.acp_supervisor.test_flush_worker_commands(&id).await;
            if case.assigned_first {
                state.acp_supervisor.test_mark_worker_assigned(&id).await;
            }

            if case.force_stop_first {
                state.acp_supervisor.force_end_turn(&id).await;
            }
            let restarting = {
                let state = Arc::clone(&state);
                let id = id.clone();
                tokio::spawn(async move {
                    restart_acp(
                        State(state),
                        Path(id),
                        Ok(Json(SpawnAcpRequest {
                            recovery: None,
                            agent: None,
                            model: None,
                            additional_dirs: Vec::new(),
                            provider_env: Vec::new(),
                        })),
                    )
                    .await
                    .into_response()
                })
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("{}: replacement launch starts", case.name))
                .expect("launcher alive");
            if matches!(
                case.replacement,
                Replacement::ForceStopped | Replacement::UserStopped
            ) {
                if case.replacement == Replacement::ForceStopped {
                    state.acp_supervisor.force_end_turn(&id).await;
                } else {
                    state
                        .acp_supervisor
                        .shutdown(&id)
                        .await
                        .expect("user stop of the starting replacement");
                }
                resume_tx.send(()).expect("launch waits for the force stop");
            }
            tokio::time::timeout(std::time::Duration::from_secs(10), restarting)
                .await
                .unwrap_or_else(|_| panic!("{}: restart finishes", case.name))
                .expect("restart task panicked");

            let delivered = if case.replacement == Replacement::Fails {
                assert!(seen_rx.try_recv().is_err(), "{}", case.name);
                Vec::new()
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(5), seen_rx.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{}: replacement takes prompts", case.name))
                    .expect("replacement reports its prompts")
            };
            assert_eq!(delivered, case.delivered, "{}", case.name);
            state.acp_supervisor.flush_events();
            let stopped: Vec<String> = state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .into_iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    crate::acp::Event::Stopped { reason, .. } => Some(reason.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(stopped, case.stopped, "{}", case.name);
            assert_eq!(
                old_lease.test_stop_publishes(),
                Some(case.old_stop_publishes),
                "{}",
                case.name
            );
        }
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_session_stays_stopped_when_its_agent_switch_is_not_saved() {
        use crate::server::test_support as support;
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = crate::session::Instance::new("claude", project.path().to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.status = crate::session::Status::Stopped;
        row.agent_name = Some("claude".into());
        row.mark_idle_dormant();
        support::select_retained_for_test(&mut row);
        let id = row.id.clone();
        let state = durable_stop_state(row).await;
        leave_stop_intent(&id);
        crate::server::acp_events::retry_test_gate::fail_next_preparation(&id, || {
            anyhow::anyhow!("failed switch preparation")
        });
        let response = switch_for_test(state.clone(), id.clone(), "agent", "codex").await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let stored = support::load_instances_from_disk_for_test("default").remove(0);
        assert_eq!(stored.agent_name.as_deref(), Some("claude"));
        assert!(stored.is_idle_dormant());
        assert!(state.acp_supervisor.take_respawn_requests().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_interrupted_agent_switch_stops_only_its_own_agent() {
        use crate::daemon::AcpWorkerState::{Absent, Running};
        for (replaced, left) in [(false, Absent), (true, Running)] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = crate::session::Instance::new("claude", "/tmp");
            row.runtime = crate::session::View::Structured;
            let state = durable_stop_state(row.clone()).await;
            state.acp_supervisor.test_insert_worker(&row.id).await;
            let original = state.acp_supervisor.current_lease(&row.id).unwrap();
            if replaced {
                state.acp_supervisor.test_remove_worker(&row.id).await;
                state.acp_supervisor.test_insert_worker(&row.id).await;
            }
            if let Some(target) = state.acp_supervisor.capture_owned_retirement(&original) {
                crate::server::acp_events::retire_native_worker(
                    &state,
                    &row.id,
                    target,
                    std::time::Duration::from_secs(5),
                )
                .await
                .unwrap();
            }
            assert_eq!(state.acp_supervisor.worker_state(&row.id).await, left);
        }
    }

    /// Every refusal before anything stops says in plain words that the session is unchanged.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_switch_says_what_became_of_the_session() {
        use crate::session::{Status, View};
        use axum::extract::FromRequest;
        const BOTH: &str = "agent provider";
        for (case, applies, status, code, says) in [
            ("bad body", BOTH, 400, "invalid_body", "read the request"),
            (
                "empty",
                "agent",
                400,
                "target_required",
                "no agent was named",
            ),
            (
                "restarting",
                BOTH,
                409,
                "restart_in_progress",
                "it is restarting",
            ),
            ("missing", BOTH, 404, "not_found", "no longer exists"),
            ("terminal", BOTH, 409, "not_structured", "terminal view"),
            (
                "handoff",
                BOTH,
                409,
                "handoff_pending",
                "moving to the terminal",
            ),
            ("archived", BOTH, 409, "session_archived", "it is archived"),
            ("trashed", BOTH, 409, "session_trashed", "in the trash"),
            (
                "sandbox",
                BOTH,
                409,
                "sandbox_required",
                "outside a sandbox",
            ),
            ("config", BOTH, 500, "load_failed", "read the global config"),
            (
                "creating",
                BOTH,
                409,
                "creation_not_finalized",
                "being created",
            ),
            ("unknown", "agent", 400, "unknown_agent", "no agent named"),
            (
                "unknown",
                "provider",
                400,
                "unknown_provider",
                "no provider named",
            ),
            (
                "not allowed",
                "agent",
                403,
                "agent_not_allowed",
                "allowed_agents",
            ),
            ("same", "agent", 400, "agent_unchanged", "already on claude"),
            (
                "same",
                "provider",
                400,
                "provider_unchanged",
                "already on vertex",
            ),
            (
                "store",
                BOTH,
                503,
                "native_store_unavailable",
                "session data",
            ),
        ] {
            for what in applies.split(' ') {
                let case_name = format!("{case} {what}");
                let _app = crate::session::test_support::isolate_app_dir();
                let mut row = crate::session::Instance::new("claude", "/tmp");
                row.source_profile = "default".into();
                row.runtime = View::Structured;
                row.agent_name = Some("claude".into());
                match case {
                    "terminal" => row.runtime = View::Terminal,
                    "handoff" => {
                        let handoff = crate::session::test_support::launch_owed_handoff(&row);
                        row.terminal_handoff = Some(Box::new(handoff));
                    }
                    "archived" => row.archive(),
                    "trashed" => row.trash(),
                    "creating" => row.status = Status::Creating,
                    "same" => row.agent_provider = Some("vertex".into()),
                    "sandbox" | "not allowed" => crate::session::config::update_config(|config| {
                        config.sandbox.required = case == "sandbox";
                        if case == "not allowed" {
                            config.acp.restrict_agents = true;
                            config.acp.allowed_agents = vec!["claude".into()];
                        }
                    })
                    .unwrap(),
                    _ => {}
                }
                crate::server::test_support::select_retained_for_test(&mut row);
                let id = row.id.clone();
                let state = durable_stop_state(row).await;
                let supervisor = &state.acp_supervisor;
                let mut restart = None;
                match case {
                    "restarting" => {
                        restart = supervisor.try_begin_restart_with_reason(&id).await.ok()
                    }
                    "missing" => state.instances.write().await.clear(),
                    "config" => {
                        let config = crate::session::config::config_path().unwrap();
                        std::fs::write(config, "not toml [").unwrap()
                    }
                    "store" => {
                        *state.canonical_health.write().await =
                            crate::daemon::RuntimeHealth::Degraded {
                                code: crate::daemon::ReloadFailureCode::ProfileData,
                                profiles: vec!["default".into()],
                            }
                    }
                    _ => {}
                }
                let picked = match (case, what) {
                    ("empty", _) => "",
                    ("unknown", _) => "nonesuch",
                    ("same", "agent") => "claude",
                    (_, "agent") => "codex",
                    _ => "vertex",
                };
                let body = match case {
                    "bad body" => "{".to_string(),
                    _ => serde_json::json!({ "target": picked, "provider": picked }).to_string(),
                };
                let request = axum::http::Request::post("/")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap();
                let (at, path) = (State(state.clone()), Path(id.clone()));
                let response = if what == "agent" {
                    let body = Json::from_request(request, &()).await;
                    switch_acp_agent(at, path, body).await.into_response()
                } else {
                    let body = Json::from_request(request, &()).await;
                    switch_acp_provider(at, path, body).await.into_response()
                };
                drop(restart);
                assert_eq!(response.status().as_u16(), status, "{case_name}");
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
                let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
                assert_eq!(body["error"], code, "{case_name}");
                let message = body["message"].as_str().unwrap();
                assert!(
                    message.starts_with("The session "),
                    "{case_name}: {message}"
                );
                assert!(message.contains(says), "{case_name}: {message}");
                assert!(!message.contains(&id), "{case_name}: {message}");
                assert!(!message.contains(code), "{case_name}: {message}");
                assert!(supervisor.take_respawn_requests().is_empty(), "{case_name}");
            }
        }
    }

    /// The answer says where the session is: on the agent and provider it had, or back at its
    /// stop.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_switch_whose_agent_cannot_start_says_where_the_session_is() {
        use crate::acp::acp_client::AcpError;
        use crate::server::test_support as support;
        use crate::session::Status::{Idle, Stopped};
        const KEPT: &str = "The session stays on its current agent, because the new one ";
        const ON: &str = "The session stays on its current provider, because ";
        for (what, limited, status, says, asked_back) in [
            (
                "agent",
                false,
                Idle,
                format!("{KEPT}could not start."),
                true,
            ),
            (
                "agent",
                false,
                Stopped,
                format!("{KEPT}could not start."),
                false,
            ),
            ("agent", true, Idle, format!("{KEPT}has reached"), true),
            (
                "provider",
                false,
                Idle,
                format!("{ON}its agent could not start on the new one."),
                true,
            ),
            (
                "provider",
                true,
                Idle,
                format!("{ON}the new one has reached"),
                true,
            ),
            (
                "provider",
                false,
                Stopped,
                format!("{ON}its agent could not start on the new one."),
                false,
            ),
        ] {
            let case = format!("{what} limited={limited} {status:?}");
            let _tmp = crate::session::test_support::isolate_app_dir();
            let mut row = crate::session::Instance::new("claude", "/tmp");
            row.source_profile = "default".into();
            row.runtime = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
            row.status = status;
            if status == Stopped {
                row.mark_idle_dormant();
            }
            support::select_retained_for_test(&mut row);
            let id = row.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_, _| {
                Box::pin(async move {
                    Err(if limited {
                        AcpError::RateLimited(Box::new(crate::acp::state::RateLimitInfo::undated()))
                    } else {
                        AcpError::Spawn("the adapter is missing".into())
                    })
                })
            });
            let state = support::build_test_app_state_with_launcher(vec![row], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            if status == Idle {
                state.acp_supervisor.test_insert_worker(&id).await;
            } else {
                leave_stop_intent(&id);
            }
            let (at, path) = (State(state.clone()), Path(id.clone()));
            let response = if what == "agent" {
                let body = serde_json::from_value(serde_json::json!({ "target": "codex" }));
                let switch = switch_acp_agent(at, path, Ok(Json(body.unwrap()))).await;
                switch.into_response()
            } else {
                let provider = "vertex".to_string();
                let body = Json(SwitchProviderRequest {
                    provider,
                    switch_id: None,
                });
                switch_acp_provider(at, path, Ok(body))
                    .await
                    .into_response()
            };
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
            let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
            let message = body["message"].as_str().unwrap();
            assert!(message.starts_with(&says), "{case}: {message}");
            assert!(message.contains(" Details: "), "{case}: {message}");
            let respawns = state.acp_supervisor.take_respawn_requests();
            assert_eq!(respawns.contains(&id), asked_back, "{case}");
            // A park would keep the old agent from starting again.
            let parked = matches!(
                state.acp_event_store.rate_limit_park(&id).unwrap(),
                Known(Some(_))
            );
            assert!(!parked, "{case}");
            let row = support::load_instances_from_disk_for_test("default").remove(0);
            assert_eq!(row.agent_name.as_deref(), Some("claude"), "{case}");
            assert_eq!(row.agent_provider, None, "{case}");
            assert_eq!(row.is_idle_dormant(), status == Stopped, "{case}");
            let fenced = crate::process::worker_registry::stop_requested(&id);
            assert_eq!(fenced, status == Stopped, "{case}");
        }
    }

    /// A switch names a provider the session's agent declares, a wrapper's through
    /// its base as its launch routes; an agent that declares none cannot switch.
    #[tokio::test]
    async fn a_provider_switch_accepts_only_a_declared_provider() {
        let mut session = crate::session::config::SessionConfig::default();
        session
            .custom_agents
            .insert("work-claude".into(), "claude".into());
        session
            .agent_detect_as
            .insert("work-claude".into(), "claude".into());
        session
            .agent_acp_cmd
            .insert("work-claude".into(), "work-claude-acp".into());
        for (agent, provider, refusal) in [
            ("claude", "vertex", None),
            ("claude-code", "bedrock", None),
            ("work-claude", "vertex", None),
            (
                "claude",
                "anthropic",
                Some((StatusCode::BAD_REQUEST, "unknown_provider")),
            ),
            (
                "codex",
                "vertex",
                Some((StatusCode::CONFLICT, "provider_switch_unsupported")),
            ),
        ] {
            let providers =
                crate::plugin::agent_integration::session_agent_providers(agent, None, &session);
            let Err(response) = check_declared_provider(agent, provider, &providers) else {
                assert_eq!(refusal, None, "{agent} {provider}");
                continue;
            };
            let (status, code) = refusal.expect("an accepted provider");
            let response = response.into_response();
            assert_eq!(response.status(), status, "{agent} {provider}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], code, "{agent} {provider}");
            if code == "unknown_provider" {
                assert!(body["message"]
                    .as_str()
                    .unwrap()
                    .ends_with("api, bedrock, vertex."));
            }
        }
    }
}
