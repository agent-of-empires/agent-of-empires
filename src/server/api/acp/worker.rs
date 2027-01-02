//! Worker spawn, shutdown, and agent switching.

use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::acp::agent_profiles::Launched;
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
    cityhall_block_non_structured, stop_structured_with_commit, worker_stop_refused,
    StructuredStopTarget,
};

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
    let agent_explicit = explicit.is_some_and(|name| !name.is_empty());
    let agent = pick_agent(&state, &instance, explicit).await;
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let exclusion = match crate::server::acp_sandbox::admit_sandbox_launch(
        native,
        instance.clone(),
        exclusion,
        Some(agent.clone()),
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
        agent_explicit,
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
            Box::pin(restart_acp_inner(state, id, req, None)),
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

/// The public restart route shares this worker admission, not another HTTP handler.
pub(crate) async fn restart_session_recovery(
    state: Arc<AppState>,
    id: String,
    recovery: crate::session::SessionRecoveryRequest,
) -> Response {
    let request = SpawnAcpRequest {
        agent: None,
        model: None,
        recovery: None,
        additional_dirs: Vec::new(),
        provider_env: Vec::new(),
    };
    let work = state.runtime.work.clone();
    let request_state = state.clone();
    let request_id = id.clone();
    // Keep the restart state machine out of by-value moves through the work registry and task spawn.
    let response = match work
        .run(
            "server.session.recovery",
            Box::pin(restart_acp_inner(
                request_state,
                request_id,
                request,
                Some(recovery),
            )),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if !response.status().is_success() {
        return response;
    }
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned();
    let Some(row) = row else {
        return session_not_found();
    };
    crate::server::runtime::session_mutation_response(
        &state,
        &id,
        Some(crate::daemon::RestartOutcome {
            lifecycle_generation: row.lifecycle_generation,
            profile: row.source_profile,
            target: None,
        }),
    )
    .await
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

async fn restart_acp_inner(
    state: Arc<AppState>,
    id: String,
    req: SpawnAcpRequest,
    session_recovery: Option<crate::session::SessionRecoveryRequest>,
) -> Response {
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
    if req.recovery.is_none() && session_recovery.is_none() {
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
    let stop_request = if session_recovery.is_none() {
        Some(
            state
                .acp_supervisor
                .begin_restart_stop_request(&id, &restart)
                .await,
        )
    } else {
        // Shared recovery must admit its selection before cancelling or retiring anything.
        None
    };
    let was_resuming = stop_request
        .as_ref()
        .is_some_and(|stop| stop.cancelled_launch())
        || state.acp_supervisor.worker_state(&id).await == crate::daemon::AcpWorkerState::Resuming;
    if was_resuming && session_recovery.is_some() {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "recovery_unavailable",
            "Native establishment is still in progress; observe its original requests",
        );
    }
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
            None,
            stop_request.as_ref().map(|stop| stop.terminal()),
            stop_request
                .as_ref()
                .and_then(|stop| stop.cancelled_producer()),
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
            session_recovery.clone(),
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
    let agent_explicit = explicit.as_deref().is_some_and(|name| !name.is_empty());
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
                None,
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
        agent_explicit,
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
    session_recovery: Option<crate::session::SessionRecoveryRequest>,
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
    let folded = if session_recovery.is_some() {
        let folded = state
            .session_service
            .fold_control_history(&expected.id)
            .await
            .map_err(|error| restart_retirement_error("recovery observation failed", &error))?;
        let original = state
            .acp_control_cache
            .try_original_decisions(&expected.id, folded.last_seq)
            .await
            .map_err(|error| {
                restart_retirement_error("recovery decision observation failed", &error)
            })?;
        if !original.nonces.is_empty() {
            return Err(restart_retirement_error(
                "recovery refused while a decision is pending",
                &crate::acp::establishment::EstablishmentRefusal::Unconfirmed.into(),
            ));
        }
        Some(folded)
    } else {
        None
    };
    let current = if session_recovery.is_some() {
        state
            .acp_supervisor
            .current_native_availability(&expected.id)
            .await
    } else {
        None
    };
    let fresh = session_recovery
        .as_ref()
        .is_some_and(|request| request.action == crate::session::SessionRecoveryAction::Fresh);
    let owner = state.clone();
    let id = expected.id.clone();
    let preserve_legacy_quota = !fresh
        && recovery.as_ref().is_none_or(|recovery| {
            recovery.action == crate::acp::establishment::EstablishmentRecoveryAction::Same
        })
        && matches!(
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
        let recovery = if let Some(request) = &session_recovery {
            use crate::acp::establishment::{
                EstablishmentExpected, EstablishmentRecovery, EstablishmentRecoveryAction,
                EstablishmentRefusal,
            };
            anyhow::ensure!(
                request.expected
                    == crate::session::projection::recovery_selection(&row, native.storage())?,
                EstablishmentRefusal::Superseded
            );
            let context = crate::acp::state::NativeEventContext::capture(&row, native.storage())?;
            let mut current = current;
            let current_valid = if let Some(current) = current.as_mut() {
                let selected = current
                    .scope
                    .choice
                    .as_ref()
                    .is_some_and(|choice| choice.matches(&row));
                current.scope.context == context
                    && current.refresh(&row.id, selected).unwrap_or(false)
                    && current.qualify_owner(&row.id).unwrap_or(false)
            } else {
                false
            };
            anyhow::ensure!(folded.is_some(), EstablishmentRefusal::Unconfirmed);
            let folded = owner.acp_control_cache.get_or_hydrate(&row.id, || {
                // A previous observation cannot attest current activity after eviction.
                Err(EstablishmentRefusal::Unconfirmed.into())
            })?;
            let historical = folded.native_availability;
            let historical_current = historical
                .is_some_and(|(_, subject)| subject.unavailability_still_applies(&row.id));
            let availability = crate::acp::state::NativeAvailabilityProjection::resolve(
                historical,
                Some(context),
                current.as_ref().filter(|_| current_valid),
                historical_current,
                crate::process::worker_registry::control_admission(&row.id).err(),
            );
            let projected = crate::session::projection::current_recovery(
                &row,
                native.storage(),
                Some(&folded),
                availability,
                true,
            )?
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
            let (admitted, action) = match request.action {
                crate::session::SessionRecoveryAction::Same => (
                    projected.actions.restart_same,
                    EstablishmentRecoveryAction::Same,
                ),
                crate::session::SessionRecoveryAction::Fresh => {
                    (projected.actions.fresh, EstablishmentRecoveryAction::Fresh)
                }
            };
            anyhow::ensure!(admitted, EstablishmentRefusal::Unconfirmed);
            Some(EstablishmentRecovery {
                expected: EstablishmentExpected::capture(&row, native.storage())?,
                action,
            })
        } else {
            recovery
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
        let mut retired_input = Vec::new();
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
                    if let Some(request) = &session_recovery {
                        anyhow::ensure!(
                            request.expected
                                == crate::session::projection::recovery_selection(row, storage)?,
                            crate::acp::establishment::EstablishmentRefusal::Superseded
                        );
                    }
                    attempt = Some(match (&recovery, row.prepared_acp_retry()) {
                        (None, Some(prepared)) => prepared.clone(),
                        _ => row.arm_acp_establishment(native.storage(), recovery.as_ref())?,
                    });
                    if fresh {
                        // Fresh is explicit abandonment, after selection and original retirement custody admission.
                        // Never carry a blocked or possibly accepted AoE input into the replacement.
                        row.pending_initial_turn = None;
                        retired_input = std::mem::take(&mut row.queued_prompts);
                    }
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
        for prompt in retired_input {
            owner
                .acp_event_store
                .delete_pending_attachments_for_ref(&prepare_id, &prompt.id);
        }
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
        if fresh {
            let abandoned = crate::acp::acp_client::CarriedPrompts::default();
            abandoned.extend(carried);
            state
                .acp_supervisor
                .abandon_carried_prompts(&id, &abandoned);
        } else {
            restart.carried().extend(carried);
        }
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
    pub display_name: String,
    /// Other ids, such as its tool, whose launch runs this agent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Whether the Session's live worker runs this row. Absent without a live worker whose
    /// launch was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<bool>,
    /// Whether the target passes switch launch preflight for this Session, not a launch
    /// guarantee. Independent of `current` and absent on the unscoped list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_ready: Option<bool>,
    pub description: String,
    pub command: String,
    #[serde(skip_serializing_if = "crate::agents::AgentLifecycle::is_active")]
    pub lifecycle: crate::agents::AgentLifecycle,
}

#[derive(Debug, Default, Deserialize)]
pub struct AcpAgentsQuery {
    /// Name agents as this session spawns them, not as the served profile does.
    pub session_id: Option<String>,
}

/// Built-in ACP registry entries the operator policy permits.
pub async fn list_acp_agents(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<AcpAgentsQuery>,
) -> Response {
    let scoped = if let Some(id) = query.session_id {
        if let Some(response) = cityhall_block_non_structured(&state, &id).await {
            return response;
        }
        let Some(instance) = find_instance(&state, &id).await else {
            return session_not_found();
        };
        let running = state
            .acp_supervisor
            .pinned(&id)
            .await
            .map(|pin| (pin.execution.launched, pin.agent));
        Some((instance, running))
    } else {
        None
    };
    let registry = state.acp_supervisor.registry_snapshot().await;
    let policy = super::super::agent_policy().await;
    let entries = if let Some((instance, running)) = scoped {
        match tokio::task::spawn_blocking(move || {
            let config = switch_config(&instance);
            let mut entries = acp_agent_entries(
                &registry,
                &policy,
                &config,
                Some(&instance),
                running.as_ref(),
            );
            // Only an unnamed Session spawns its tool's `agent_detect_as` base.
            if instance.agent_name.as_deref().is_none_or(str::is_empty) {
                if let Some(base) = entries
                    .iter_mut()
                    .find(|entry| registry.wraps(&instance.tool, &entry.name, &config.session))
                {
                    base.aliases.push(instance.tool.clone());
                }
            }
            entries
        })
        .await
        {
            Ok(entries) => entries,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("switch target list task failed: {error}"),
                )
                    .into_response();
            }
        }
    } else {
        let config = state
            .blocking_on_served_profile(
                crate::session::config::profile_config::resolve_config_or_warn,
            )
            .await
            .unwrap_or_default();
        acp_agent_entries(&registry, &policy, &config, None, None)
    };
    Json(entries).into_response()
}

fn acp_agent_entries(
    registry: &crate::acp::AgentRegistry,
    policy: &crate::acp::agent_policy::AgentPolicy,
    config: &crate::session::Config,
    instance: Option<&crate::session::Instance>,
    running: Option<&(Option<Launched>, String)>,
) -> Vec<AcpAgentInfo> {
    let session = &config.session;
    let mut entries: Vec<AcpAgentInfo> = registry
        .list()
        .into_iter()
        .filter(|(name, _)| policy.allows(name))
        .map(|(name, spec)| {
            let switch_ready =
                instance.map(|instance| switch_launch(registry, instance, config, name).is_none());
            AcpAgentInfo {
                name: name.clone(),
                display_name: registry.display_name(name, session).to_string(),
                aliases: session_aliases(registry, session, name),
                current: running.map(|(launched, agent)| {
                    let launches = Launched::of(registry, session, name);
                    already_runs(launched.as_ref(), agent, name, &launches)
                }),
                switch_ready,
                description: spec.description.clone(),
                command: spec.command.clone(),
                lifecycle: crate::agents::registry_lifecycle(name),
            }
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// The other ids of row `id` whose sessions spawn it under the user's config.
fn session_aliases(
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    id: &str,
) -> Vec<String> {
    let runs_this = |name: &str| {
        registry
            .launched_row(name, session)
            .is_some_and(|row| row.id == id)
    };
    // The user's own command for the id takes the row's place.
    if !runs_this(id) {
        return Vec::new();
    }
    let mut aliases: Vec<String> = registry
        .agents
        .get(id)
        .into_iter()
        .flat_map(|row| row.launch_names())
        .filter(|name| *name != id && runs_this(name))
        .map(str::to_string)
        .collect();
    aliases.sort();
    aliases.dedup();
    aliases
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

/// Whether the Session's `agent`, launched as `running`, already runs what a switch to `name`
/// launches. A worker that recorded no launch is known by its id alone.
fn already_runs(running: Option<&Launched>, agent: &str, name: &str, launches: &Launched) -> bool {
    running.map_or(name == agent, |running| {
        running.same_adapter(launches)
            && (name == agent || matches!(running, Launched::Row { id, .. } if id == name))
    })
}

/// Why a switch target is certain not to start. Only POST renders the refusal.
enum CannotStart {
    NoDefinition,
    Unusable(String),
    InvalidOverride(SupervisorError),
    NoAdapter(Box<crate::acp::AgentSpec>),
}

fn switch_config(instance: &crate::session::Instance) -> crate::session::Config {
    crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        &instance.source_profile,
        instance.repo_config_path(),
    )
}

/// The launch preflight shared by the Session target list and POST. Never stricter than the
/// launch: a sandboxed Session's adapter is the container's. Call off the runtime.
fn switch_launch(
    registry: &crate::acp::AgentRegistry,
    instance: &crate::session::Instance,
    config: &crate::session::Config,
    target: &str,
) -> Option<CannotStart> {
    let resolved = match registry.resolve_spec(target, &config.session) {
        Ok(Some(resolved)) => resolved,
        Ok(None) => return Some(CannotStart::NoDefinition),
        Err(cause) => return Some(CannotStart::Unusable(cause)),
    };
    let mut spec = resolved.spec;
    if let Some(command) =
        crate::acp::supervisor::command_override_for_spawn(&instance.tool, &instance.command)
    {
        if let Err(error) = crate::acp::supervisor::apply_agent_command_override(
            target,
            resolved.from_registry,
            &command,
            &mut spec,
        ) {
            return Some(CannotStart::InvalidOverride(error));
        }
    }
    if instance.is_sandboxed() {
        return None;
    }
    // A neutral boot can't rescue a missing adapter: it either runs the same command, or the
    // failure is not the proxy's.
    let project = Some(std::path::Path::new(&instance.project_path));
    if crate::session::builder::structured::adapter_reachable(&spec, project, config) {
        return None;
    }
    Some(CannotStart::NoAdapter(Box::new(spec)))
}

fn switch_refusal(
    instance: &crate::session::Instance,
    target: &str,
    label: &str,
    config: &crate::session::Config,
    why: CannotStart,
) -> Response {
    let session = &instance.id;
    let refused = format!("{label} can't start for this Session, so the Session was not switched.");
    let cause: &dyn std::fmt::Display = match &why {
        CannotStart::NoDefinition => &"no agent definition resolves",
        CannotStart::Unusable(cause) => cause,
        CannotStart::InvalidOverride(error) => error,
        CannotStart::NoAdapter(spec) => {
            let project = Some(std::path::Path::new(&instance.project_path));
            let reason =
                crate::session::builder::structured::adapter_block_reason(spec, project, config);
            tracing::warn!(
                target: "acp.switch",
                session = %session,
                to = %target,
                command = %spec.command,
                "refusing agent switch: no adapter to launch"
            );
            let message = match reason {
                Some(reason) => format!("{refused} {}.", reason.trim_end_matches('.')),
                None => format!(
                    "{refused} The command that starts it was not found or can't be run. Check \
                     the setup steps for {label} and try again, or pick another Agent."
                ),
            };
            return super::super::api_error(
                StatusCode::BAD_REQUEST,
                "acp_adapter_missing",
                message,
            );
        }
    };
    tracing::warn!(
        target: "acp.switch",
        session = %session,
        to = %target,
        %cause,
        "refusing agent switch: the target can't be launched"
    );
    crate::server::api::api_error_with_code_header(
        crate::daemon::ApiErrorCode::AgentUnavailable,
        format!(
            "{refused} Its command or plugin can't be used as it is. Check the setup \
             steps for {label} and try again, or pick another Agent."
        ),
    )
}

/// Validate a switch target before the current worker is torn down, returning
/// the agent the session is switching away from.
async fn check_switch_target(
    state: &AppState,
    instance: &crate::session::Instance,
    target: &str,
) -> Result<String, Response> {
    if !state
        .acp_supervisor
        .agent_is_valid_switch_target(
            target,
            &instance.source_profile,
            instance.repo_config_path(),
        )
        .await
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("unknown structured view agent: {target}"),
        )
            .into_response());
    }
    if !super::super::agent_policy().await.allows(target) {
        return Err((
            StatusCode::FORBIDDEN,
            SupervisorError::AgentNotAllowed(target.to_string()).to_string(),
        )
            .into_response());
    }
    // A live worker may run another Agent than the row names, or something other than what
    // that name launches now.
    let (from_agent, running) = match state.acp_supervisor.pinned(&instance.id).await {
        Some(pin) => (pin.agent, pin.execution.launched),
        None => {
            let next = pick_agent(state, instance, instance.agent_name.as_deref()).await;
            (next, None)
        }
    };
    let registry = state.acp_supervisor.registry_snapshot().await;
    let (probe, name) = (instance.clone(), target.to_string());
    tokio::task::spawn_blocking(move || {
        let config = switch_config(&probe);
        let launches = Launched::of(&registry, &config.session, &name);
        if already_runs(running.as_ref(), &from_agent, &name, &launches) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("session is already using {name}"),
            )
                .into_response());
        }
        if let Some(why) = switch_launch(&registry, &probe, &config, &name) {
            let label = registry.display_name(&name, &config.session);
            return Err(switch_refusal(&probe, &name, &label, &config, why));
        }
        Ok(from_agent)
    })
    .await
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("switch check task failed: {error}"),
        )
            .into_response()
    })?
}

async fn complete_agent_switch(
    state: &Arc<AppState>,
    store: Arc<crate::server::session_store::NativeSessionStore>,
    id: &str,
    target: &str,
    model: Option<&str>,
    launch_epoch: u64,
    attempt: Option<crate::acp::establishment::AttemptId>,
) -> anyhow::Result<crate::server::acp_sandbox::LaunchExclusion> {
    let exclusion =
        crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), id, true).await?;
    anyhow::ensure!(
        state
            .acp_supervisor
            .is_current_launch(id, launch_epoch)
            .await,
        crate::session::LifecycleReservationError::Superseded
    );
    persist_agent_switch(store, id, target, model, exclusion, attempt).await
}

async fn persist_agent_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    id: &str,
    target: &str,
    model: Option<&str>,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
    attempt: Option<crate::acp::establishment::AttemptId>,
) -> anyhow::Result<crate::server::acp_sandbox::LaunchExclusion> {
    use crate::session::SessionStore;
    let id = id.to_owned();
    let target = target.to_owned();
    let model = model.map(str::to_owned);
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        store.commit(&mut |rows, _| {
            let instance = rows
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            anyhow::ensure!(
                attempt.is_none_or(|id| instance.acp_establishment.as_ref().is_some_and(
                    |authority| {
                        let key = authority.key();
                        key.id == id
                            && key.phase != crate::acp::establishment::AuthorityPhase::Blocked
                    }
                )),
                crate::session::LifecycleReservationError::Superseded
            );
            if instance.agent_name.as_deref() != Some(target.as_str()) {
                instance.acp_session_id = None;
                instance.import_pending = None;
            }
            instance.agent_name = Some(target.clone());
            instance.acp_effort = None;
            if !instance.yolo_mode {
                instance.acp_mode_id = None;
            }
            instance.acp_model_config.clear();
            instance.agent_model = model.clone();
            instance.terminal_rebind_pending = true;
            Ok(())
        })?;
        Ok(exclusion)
    })
    .await?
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
    let Json(req) = match req {
        Ok(req) => req,
        Err(error) => return error.into_response(),
    };
    let target = req.target.trim().to_string();
    if target.is_empty() {
        return (StatusCode::BAD_REQUEST, "target is required").into_response();
    }
    let switch_request = match state.acp_supervisor.begin_switch_request(&id) {
        Ok(request) => request,
        Err(error) => return supervisor_error_response("agent switch failed", &error),
    };
    let work = state.runtime.work.clone();
    match work
        .run(
            "server.acp.switch_agent",
            Box::pin(switch_acp_agent_inner(
                state,
                id,
                target,
                req,
                switch_request,
            )),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn switch_acp_agent_inner(
    state: Arc<AppState>,
    id: String,
    target: String,
    req: SwitchAgentRequest,
    _switch_request: crate::acp::supervisor::SwitchRequestGuard,
) -> Response {
    let exclusion = match crate::server::acp_sandbox::LaunchExclusion::acquire(
        state.clone(),
        &id,
        true,
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(_) => return session_not_found(),
    };
    // Custom agents are profile-specific, so the instance is needed to validate.
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if instance.terminal_handoff.is_some() {
        return (StatusCode::CONFLICT, "terminal handoff is pending").into_response();
    }
    if let Err(blocked) = instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }
    if let Err(refusal) = instance.require_resolved_acp_selection() {
        return supervisor_error_response("agent switch refused", &refusal.into());
    }
    let from_agent = match check_switch_target(&state, &instance, &target).await {
        Ok(agent) => agent,
        Err(resp) => return resp,
    };
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let exclusion = match crate::server::acp_sandbox::admit_sandbox_launch(
        native.clone(),
        instance.clone(),
        exclusion,
        Some(target.clone()),
        Vec::new(),
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(e) => return launch_error_response("sandbox login admission", &e),
    };
    let (instance, resume_reservation) =
        match crate::server::api::sessions::resume_structured_stop_deferred(
            &state,
            instance,
            Some(crate::acp::supervisor::ResumeKind::SpawnFirst),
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
    let before_seq = match state.acp_event_store.highest_seq(&id) {
        Ok(seq) => seq,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    if resume_reservation.is_none() {
        // The policy may have turned on while this waited. Leave the source untouched.
        if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
            return refused;
        }
        if let Err(e) = async {
            let target = state.acp_supervisor.capture_retirement(&id)?;
            crate::server::acp_events::retire_native_worker(
                &state,
                &id,
                target,
                std::time::Duration::from_secs(5),
            )
            .await
        }
        .await
        {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("shutdown failed before agent switch: {e}"),
            )
                .into_response();
        }
    }
    let mut reservation = if let Some(reservation) = resume_reservation {
        reservation
    } else {
        match state
            .acp_supervisor
            .reserve_spawn(
                &id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
        {
            Ok(reservation) => reservation,
            Err(e) => return supervisor_error_response("spawn failed", &e),
        }
    };
    let Some(instance) = find_instance(&state, &id).await.filter(|row| {
        row.created_at == instance.created_at
            && row.lifecycle_generation == instance.lifecycle_generation
            && row.source_profile == instance.source_profile
            && row.agent_name == instance.agent_name
            && row.agent_provider == instance.agent_provider
            && row.project_path == instance.project_path
            && crate::acp::state::NativeBindingState::capture(&instance).matches(row)
            && row.acp_establishment == instance.acp_establishment
    }) else {
        return supervisor_error_response(
            "agent switch source changed",
            &SupervisorError::Superseded(id),
        );
    };
    let model = req.model.clone();
    let attempt = match prepare_agent_switch(
        native.clone(),
        instance.clone(),
        target.clone(),
        model.clone(),
    )
    .await
    {
        Ok(attempt) => attempt,
        Err(error) => return native_retirement_error("agent switch destination", &error),
    };
    let producer = reservation.lease().producer_id();
    let mut admission = crate::acp::supervisor::LaunchAdmission {
        establishment: Some(Arc::clone(&attempt)),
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
        Err(error) => {
            return supervisor_error_response("agent switch admission failed", &error);
        }
    };
    let (sandbox_info, exclusion) =
        match crate::server::acp_sandbox::ensure_container_for_session_with_request_env(
            native.clone(),
            instance.clone(),
            exclusion,
            Some(target.clone()),
            Vec::new(),
        )
        .await
        {
            Ok(info) => info,
            Err(error) => {
                admission.release_unissued_selection(producer).await;
                return launch_error_response("sandbox container ensure", &error);
            }
        };
    if let Some(response) = refuse_if_stored_row_shelved(&state, &instance).await {
        admission.release_unissued_selection(producer).await;
        return response;
    }
    let request = SpawnRequest {
        launch_admission: Some(admission),
        agent_explicit: true,
        sandbox_continuation: crate::acp::supervisor::SandboxContinuation::Fresh,
        model: model.clone(),
        effort: None,
        effort_explicit: false,
        acp_mode_id: if instance.yolo_mode {
            instance.acp_mode_id.clone()
        } else {
            None
        },
        model_config: Default::default(),
        stored_acp_session_id: None,
        fork_from: None,
        seed_history_replay: false,
        prior_conversation: false,
        claude_store_pin: None,
        proxy: None,
        ..spawn_request_for(&instance, target.clone(), sandbox_info)
    };
    let launch_lease = reservation.lease().clone();
    let launch_epoch = launch_lease.epoch();
    drop(exclusion);
    if let Err(e) = state.acp_supervisor.spawn_inner(request, reservation).await {
        return supervisor_error_response("spawn failed", &e);
    }
    let _exclusion = match complete_agent_switch(
        &state,
        native,
        &id,
        &target,
        model.as_deref(),
        launch_epoch,
        Some(attempt.id),
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(error) if is_store_write_failure(&error) => {
            return persist_failure_response(&state, &id, &launch_lease, "agent switch", &error)
                .await;
        }
        Err(error) => return launch_error_response("agent switch completion", &error),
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

    Json(SwitchAgentResponse {
        session_id: id,
        agent: target,
        before_seq,
        switch_seq,
        status: "running".to_string(),
    })
    .into_response()
}

/// The adapter's always-present model entry, which the CLI resolves to the
/// running provider's own default.
const PROVIDER_DEFAULT_MODEL: &str = crate::session::Instance::ACP_PROVIDER_DEFAULT_MODEL;

/// Pin the provider default explicitly so a loaded transcript cannot restore
/// a model id that belongs to the previous provider.
async fn persist_provider_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    expected: &crate::session::Instance,
    provider: &str,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
) -> anyhow::Result<(
    crate::server::acp_sandbox::LaunchExclusion,
    Arc<crate::acp::establishment::EstablishmentAttempt>,
)> {
    use crate::session::SessionStore;
    let expected = expected.clone();
    let provider = provider.to_owned();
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
            prepared = Some(row.arm_acp_provider_switch(store.storage(), &provider)?);
            Ok(())
        })?;
        let attempt = prepared
            .ok_or_else(|| anyhow::anyhow!("provider switch establishment was not committed"))?;
        Ok((exclusion, Arc::new(attempt)))
    })
    .await?
}

/// Re-route a structured session to another LLM provider, keeping the
/// transcript: the worker stops between turns and the respawn resumes the
/// stored ACP session.
///
/// Unlike an agent switch the pick is persisted before the respawn, because
/// both the sandbox container reconcile and the spawn request read it from the
/// row. Restore the source only while the durable attempt proves no
/// establishment RPC could have been sent.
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
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let provider = req.provider.trim().to_string();
    if !crate::session::environment::AGENT_PROVIDERS.contains(&provider.as_str()) {
        return super::super::api_error(
            StatusCode::BAD_REQUEST,
            "unknown_provider",
            format!(
                "unknown provider {provider:?}; expected one of {}",
                crate::session::environment::AGENT_PROVIDERS.join(", ")
            ),
        );
    }
    let switch_request = match state.acp_supervisor.begin_switch_request(&id) {
        Ok(request) => request,
        Err(error) => return supervisor_error_response("provider switch failed", &error),
    };
    let work = state.runtime.work.clone();
    match work
        .run(
            "server.acp.switch_provider",
            Box::pin(switch_acp_provider_inner(
                state,
                id,
                provider,
                switch_request,
            )),
        )
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn switch_acp_provider_inner(
    state: Arc<AppState>,
    id: String,
    provider: String,
    _switch_request: crate::acp::supervisor::SwitchRequestGuard,
) -> Response {
    let exclusion = match crate::server::acp_sandbox::LaunchExclusion::acquire(
        state.clone(),
        &id,
        true,
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(_) => return session_not_found(),
    };
    // Held from the first read through the respawn, as `spawn_acp` takes it:
    // between the shutdown and the persisted pick the reconciler would
    // otherwise resume the worker off the old row, and win.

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
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }
    if !instance.launch_is_finalized() {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "creation_not_finalized",
            "The structured session launch is not finalized",
        );
    }
    let is_claude = |name: &str| matches!(name, "claude" | "claude-code");
    let is_claude_adapter =
        |launched: &Launched| matches!(launched, Launched::Row { id, .. } if is_claude(id));
    // The adapter decides whether it reads Claude's routing flags. The spawn key still
    // decides what to restart: a neutral boot can replace the adapter but keep its alias.
    let (agent, agent_explicit, supports_provider_switch) =
        match state.acp_supervisor.pinned(&id).await {
            Some(pin) => {
                let supports = match pin.execution.launched.as_ref() {
                    Some(launched) => is_claude_adapter(launched),
                    // A legacy pin has only its launch key; don't infer past execution
                    // from the current registry or from a display name.
                    None => !pin.execution.own_command && is_claude(&pin.agent),
                };
                // Only captured logical-tool presentation proves this backend came from the
                // implicit wrapper. An older pin without presentation must not invent one.
                let agent_explicit = pin
                    .execution
                    .presentation
                    .as_ref()
                    .is_none_or(|presentation| presentation.agent != instance.tool);
                (pin.agent, agent_explicit, supports)
            }
            None => {
                let agent = pick_agent(&state, &instance, instance.agent_name.as_deref()).await;
                let agent_explicit = instance
                    .agent_name
                    .as_deref()
                    .is_some_and(|name| !name.is_empty());
                let supports = is_claude(&agent);
                (agent, agent_explicit, supports)
            }
        };
    if !supports_provider_switch {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "provider_switch_unsupported",
            format!("provider switching requires a Claude adapter (selected agent: {agent})"),
        );
    }
    if instance.agent_provider.as_deref() == Some(provider.as_str()) {
        return super::super::api_error(
            StatusCode::BAD_REQUEST,
            "provider_unchanged",
            format!("session is already pinned to {provider}"),
        );
    }
    if let Err(error) = instance.require_resolved_acp_selection() {
        return supervisor_error_response("provider switch refused", &error.into());
    }
    // The submission guard keeps new prompts out but does not wait for the
    // running one, and the shutdown below aborts it.
    let control = match state.session_service.fold_control_state(&id).await {
        Ok(control) => control,
        Err(_) => return super::prompt::control_state_unavailable(),
    };
    if control.turn_active
        || control.native_autonomous_active
        || control.has_active_background_agent()
    {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "turn_active",
            "the session is mid-turn; switch providers once it finishes",
        );
    }
    let (instance, resume_reservation) =
        match crate::server::api::sessions::resume_structured_stop_deferred(&state, instance, None)
            .await
        {
            Ok(instance) => instance,
            Err(response) => return response,
        };
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    if resume_reservation.is_none() {
        // The policy may have turned on while this waited. Leave the source untouched.
        if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
            return refused;
        }
        if let Err(e) = async {
            let target = state.acp_supervisor.capture_retirement(&id)?;
            crate::server::acp_events::retire_native_worker(
                &state,
                &id,
                target,
                std::time::Duration::from_secs(5),
            )
            .await
        }
        .await
        {
            if matches!(
                e.downcast_ref::<SupervisorError>(),
                Some(SupervisorError::TeardownPending(_))
            ) {
                return super::super::api_error(
                    StatusCode::CONFLICT,
                    "worker_not_stopped",
                    "the previous worker has not finished stopping; retry the switch shortly",
                );
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("shutdown failed before provider switch: {e}"),
            )
                .into_response();
        }
    }
    // No provider mutation until the previous runner is proven absent.
    if resume_reservation.is_none()
        && state.acp_supervisor.worker_state(&id).await != crate::daemon::AcpWorkerState::Absent
    {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "worker_not_stopped",
            "the previous worker has not finished stopping; retry the switch shortly",
        );
    }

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
            Err(e) => return supervisor_error_response("spawn failed after provider switch", &e),
        }
    };
    let producer = reservation.lease().producer_id();
    let model_cleared = instance
        .agent_model
        .as_deref()
        .is_some_and(|model| model != PROVIDER_DEFAULT_MODEL);
    let (exclusion, attempt) =
        match persist_provider_switch(native.clone(), &instance, &provider, exclusion).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if is_store_write_failure(&error) {
                    drop(reservation);
                    state.acp_supervisor.request_respawn(&id);
                }
                return launch_error_response("persisting the provider switch", &error);
            }
        };
    let mut admission = crate::acp::supervisor::LaunchAdmission {
        establishment: Some(attempt),
        store: native,
        generation: instance.lifecycle_generation,
        namespace: Some(state.profile_namespace.clone()),
        native_scope: None,
    };
    let Some(updated) = find_instance(&state, &id).await.filter(|row| {
        row.lifecycle_generation == instance.lifecycle_generation
            && row.source_profile == instance.source_profile
    }) else {
        admission.release_unissued_selection(producer).await;
        return session_not_found();
    };
    let (native, exclusion) = match launch_store_for(&state, &updated, exclusion).await {
        Ok(store) => store,
        Err(response) => {
            admission.release_unissued_selection(producer).await;
            return response;
        }
    };
    admission.store = native.clone();
    let updated = match exclusion
        .prepare_native_establishment(&state.acp_supervisor, &mut admission, &mut reservation)
        .await
    {
        Ok(row) => row,
        Err(error) => return supervisor_error_response("provider switch admission failed", &error),
    };
    let ensured = match preparation_fault(&id) {
        Some(error) => Err((error, Some(exclusion))),
        None => {
            crate::server::acp_sandbox::ensure_container_holding_exclusion(
                native,
                updated.clone(),
                exclusion,
                Some(agent.clone()),
                Vec::new(),
            )
            .await
        }
    };
    let (sandbox_info, exclusion) = match ensured {
        Ok(info) => info,
        Err((error, _exclusion)) => {
            admission.release_unissued_selection(producer).await;
            return launch_error_response("sandbox container ensure", &error);
        }
    };
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &updated).await {
        admission.release_unissued_selection(producer).await;
        return resp;
    }
    let request = SpawnRequest {
        launch_admission: Some(admission),
        agent_explicit,
        ..spawn_request_for(&updated, agent, sandbox_info)
    };
    drop(exclusion);
    if let Err(e) = state.acp_supervisor.spawn_inner(request, reservation).await {
        return supervisor_error_response("spawn failed after provider switch", &e);
    }
    tracing::info!(
        target: "acp.switch",
        session = %id,
        provider = %provider,
        model_cleared,
        "provider switched"
    );

    Json(SwitchProviderResponse {
        session_id: id,
        provider,
        model_cleared,
        status: "running".to_string(),
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionStore as _;

    const ZETA_MANIFEST: &str = "id = \"acme.zeta\"\nname = \"Zeta\"\nversion = \"1.0.0\"\n\
         api_version = 37\ncapabilities = [\"acp.agent.provide\"]\n\
         [[agent_integrations]]\ntool = \"zeta\"\n\
         [agent_integrations.acp]\nid = \"zeta-acp\"\ndisplay_name = \"Zeta Agent\"\n\
         failure_policy = \"refuse\"\n[agent_integrations.acp.proxy]\n\
         command = \"bin/proxy\"\nprotocol_version = 2\nprimitive_schema_version = 4\n";

    #[test]
    fn acp_agent_entries_carry_the_declared_plugin_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        crate::session::test_support::write_stub_adapter(&dir.path().join("bin"), "proxy");
        let plugin = crate::plugin::LoadedPlugin {
            manifest: toml::from_str(ZETA_MANIFEST).unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: Some(dir.path().to_path_buf()),
            manifest_hash: String::new(),
            granted: true,
        };
        let registry = crate::acp::AgentRegistry::with_snapshot(
            &crate::plugin::PluginRegistry::from_test_plugins(vec![plugin]),
        );
        let policy = crate::acp::agent_policy::AgentPolicy::for_test(false, &[]);
        let mut config = crate::session::Config::default();
        let entry = |config: &_, id: &str| {
            let entries = acp_agent_entries(&registry, &policy, config, None, None);
            entries.into_iter().find(|e| e.name == id).unwrap()
        };
        let zeta = entry(&config, "zeta-acp");
        assert_eq!(zeta.display_name, "Zeta Agent");
        assert_eq!(zeta.aliases, ["zeta"]);
        for (id, other) in [("claude", "claude-code"), ("claude-code", "claude")] {
            assert!(!entry(&config, id).aliases.iter().any(|a| a == other));
        }

        for name in ["zeta", "zeta-acp"] {
            config.session.agent_acp_cmd = [(name.to_string(), "my-zeta acp".to_string())].into();
            assert!(entry(&config, "zeta-acp").aliases.is_empty(), "{name}");
        }

        // `config` now gives `zeta-acp` the user's own command.
        let row = Launched::of(&registry, &Default::default(), "zeta-acp");
        // A built-in adapter that ran under the id before the plugin's row did.
        let builtin = Launched::Row {
            id: "zeta-acp".into(),
            source: crate::acp::resolved_agent::AcpAgentSource::Builtin,
            display_name: None,
        };
        let plain = crate::session::Config::default();
        // The launch name doesn't decide what a worker runs.
        let mut renamed = row.clone();
        if let Launched::Row { display_name, .. } = &mut renamed {
            *display_name = Some("Old Name".into());
        }
        for (config, launched, agent, current) in [
            (&plain, Some(renamed), "zeta-acp", true),
            (&plain, Some(row.clone()), "zeta", true),
            (&plain, Some(builtin), "zeta-acp", false),
            (&config, Some(row), "zeta-acp", false),
            (&config, Some(Launched::OwnCommand), "zeta-acp", true),
            (&config, Some(Launched::OwnCommand), "claude", false),
            (&plain, None, "zeta-acp", true),
        ] {
            let running = (launched, agent.to_string());
            let entries = acp_agent_entries(&registry, &policy, config, None, Some(&running));
            let zeta = entries.iter().find(|e| e.name == "zeta-acp").unwrap();
            assert_eq!(zeta.current, Some(current), "{running:?}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn agent_names_follow_the_sessions_own_profile() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let proxy = crate::plugin::plugins_dir().unwrap().join("acme.zeta/bin");
        std::fs::create_dir_all(&proxy).unwrap();
        crate::session::test_support::write_stub_adapter(&proxy, "proxy");
        crate::session::test_support::install_agent_plugin("acme.zeta", ZETA_MANIFEST);
        let work = toml::from_str("[session.agent_acp_cmd]\nzeta = \"my-zeta acp\"").unwrap();
        crate::session::save_profile_config("work", &work).unwrap();
        let project = tempfile::tempdir().unwrap();
        let rows = ["work", "default"].map(|profile| {
            let mut row = crate::session::Instance::new("zeta", project.path().to_str().unwrap());
            row.tool = "zeta".into();
            row.runtime = crate::session::View::Structured;
            row.source_profile = profile.into();
            row
        });
        let id = rows[0].id.clone();
        let state = crate::server::test_support::build_test_app_state(rows.into());

        let workers = Default::default();
        let listed =
            crate::server::api::sessions::project_sessions(&state, &workers, &Default::default())
                .await
                .unwrap();
        let names = listed.iter().map(|s| s.acp_agent_display_name.as_deref());
        assert!(names.eq([Some("zeta"), Some("Zeta Agent")]));

        for (session_id, aliases) in [(Some(id.clone()), 0), (None, 1)] {
            let scoped = session_id.is_some();
            let query = axum::extract::Query(AcpAgentsQuery { session_id });
            let response = list_acp_agents(State(state.clone()), query).await;
            let body = axum::body::to_bytes(response.into_body(), usize::MAX);
            let entries: serde_json::Value = serde_json::from_slice(&body.await.unwrap()).unwrap();
            let mut entries = entries.as_array().unwrap().iter();
            let zeta = entries.find(|e| e["name"] == "zeta-acp").unwrap();
            let found = zeta["aliases"].as_array().map_or(0, Vec::len);
            assert_eq!(found, aliases, "{zeta}");
            assert_eq!(zeta.get("switch_ready").is_some(), scoped, "{zeta}");
        }

        // The live plugin launch and the configured replacement have the same ID.
        let registry = state.acp_supervisor.registry_snapshot().await;
        let launched = Launched::of(&registry, &Default::default(), "zeta-acp");
        state.acp_supervisor.test_insert_worker(&id).await;
        state
            .acp_supervisor
            .test_pin(
                &id,
                "zeta-acp",
                crate::acp::agent_profiles::Execution {
                    launched: Some(launched),
                    ..Default::default()
                },
            )
            .await;
        let bin = tempfile::tempdir().unwrap();
        let command = bin.path().join("replacement");
        let command = shell_words::quote(command.to_str().unwrap());
        let work = toml::from_str(&format!(
            "[session.agent_acp_cmd]\nzeta = \"my-zeta acp\"\nzeta-acp = {}\n",
            toml::Value::String(command.into_owned())
        ))
        .unwrap();
        crate::session::save_profile_config("work", &work).unwrap();

        for ready in [false, true] {
            if ready {
                crate::session::test_support::write_stub_adapter(bin.path(), "replacement");
            }
            let query = axum::extract::Query(AcpAgentsQuery {
                session_id: Some(id.clone()),
            });
            let response = list_acp_agents(State(state.clone()), query).await;
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let entries: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
            let zeta = entries.iter().find(|e| e["name"] == "zeta-acp").unwrap();
            assert_eq!(zeta["current"], false, "{zeta}");
            assert_eq!(zeta["switch_ready"], ready, "{zeta}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_worker_keeps_its_launch_name_after_its_takeover_is_disabled() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let bin = crate::plugin::plugins_dir().unwrap().join("aoe.zeta/bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::session::test_support::write_stub_adapter(&bin, "proxy");
        let manifest = ZETA_MANIFEST
            .replace("acme.zeta", "aoe.zeta")
            .replace("tool = \"zeta\"", "tool = \"claude\"")
            .replace("id = \"zeta-acp\"", "id = \"claude\"")
            // A takeover that inherits the built-in env needs a grant the fixture doesn't give.
            + "[agent_integrations.acp.env]\nallowlist = [\"ZZ_KEY\"]\n";
        crate::session::test_support::install_agent_plugin("aoe.zeta", &manifest);
        let mut row = crate::session::Instance::new("claude", "/tmp/aoe-zeta");
        row.runtime = crate::session::View::Structured;
        row.source_profile = "default".into();
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        state.acp_supervisor.test_insert_worker(&id).await;
        let registry = crate::acp::AgentRegistry::with_defaults();
        let row = registry.resolved("claude").unwrap();
        assert_eq!(row.display_name, "Zeta Agent", "{:?}", row.unavailable);
        let execution = crate::acp::agent_profiles::Execution {
            launched: Some(Launched::of(&registry, &Default::default(), "claude")),
            ..Default::default()
        };
        state
            .acp_supervisor
            .test_pin(&id, "claude", execution)
            .await;

        crate::session::update_config(|config| {
            config.plugins.get_mut("aoe.zeta").unwrap().enabled = false;
        })
        .unwrap();
        crate::plugin::reload_registry();

        let workers = Default::default();
        let listed =
            crate::server::api::sessions::project_sessions(&state, &workers, &Default::default())
                .await
                .unwrap();
        let name = listed[0].acp_agent_display_name.as_deref();
        assert_eq!(name, Some("Zeta Agent"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_worker_on_another_agent_than_the_row_is_what_runs() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            for name in ["alpha", "beta"] {
                let command = format!("/nonexistent/{name}-acp");
                config.session.agent_acp_cmd.insert(name.into(), command);
            }
        })
        .unwrap();
        let mut row = crate::session::Instance::new("alpha", "/tmp/aoe-alpha");
        row.agent_name = Some("alpha".into());
        row.runtime = crate::session::View::Structured;
        row.source_profile = "default".into();
        crate::server::test_support::select_retained_for_test(&mut row);
        let id = row.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        state.acp_supervisor.test_insert_worker(&id).await;
        let execution = crate::acp::agent_profiles::Execution {
            launched: Some(Launched::OwnCommand),
            ..Default::default()
        };
        state.acp_supervisor.test_pin(&id, "beta", execution).await;

        let workers = Default::default();
        let listed =
            crate::server::api::sessions::project_sessions(&state, &workers, &Default::default())
                .await
                .unwrap();
        assert_eq!(listed[0].acp_agent_display_name.as_deref(), Some("beta"));
        let wire = serde_json::to_value(&listed[0]).unwrap();
        assert_eq!(wire["acp_worker_agent"], "beta");
        for (target, refusal) in [("alpha", "was not found"), ("beta", "already using beta")] {
            let request = SwitchAgentRequest {
                target: target.into(),
                model: None,
                reason: None,
            };
            let response =
                switch_acp_agent(State(state.clone()), Path(id.clone()), Ok(Json(request)))
                    .await
                    .into_response();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX);
            let body = String::from_utf8(body.await.unwrap().to_vec()).unwrap();
            assert!(body.contains(refusal), "{target}: {body}");
        }
    }

    /// A wrapper spawns as its `agent_detect_as` base and is still named as itself.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_running_wrapper_keeps_its_own_name() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            let detect_as = &mut config.session.agent_detect_as;
            detect_as.insert("claude-a".into(), "claude".into());
        })
        .unwrap();
        let registry = crate::acp::AgentRegistry::with_defaults();
        // Legacy evidence identifies only the base; an explicit base launch names that base.
        for (stored, presentation, shown, worker) in [
            (None, Some("claude-a"), "claude-a", None),
            (None, None, "Claude Code", Some("claude")),
            (
                Some("claude-a"),
                Some("claude"),
                "Claude Code",
                Some("claude"),
            ),
        ] {
            let mut row = crate::session::Instance::new("claude-a", "/tmp/aoe-wrapper");
            row.tool = "claude-a".into();
            row.agent_name = stored.map(str::to_string);
            row.runtime = crate::session::View::Structured;
            row.source_profile = "default".into();
            let id = row.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![row]);
            state.acp_supervisor.test_insert_worker(&id).await;
            let execution = crate::acp::agent_profiles::Execution {
                launched: Some(Launched::of(&registry, &Default::default(), "claude")),
                presentation: presentation.map(|agent| crate::acp::agent_profiles::Presentation {
                    agent: agent.into(),
                    display_name: shown.into(),
                }),
                ..Default::default()
            };
            state
                .acp_supervisor
                .test_pin(&id, "claude", execution)
                .await;

            for mapping in [Some("claude"), None, Some("codex")] {
                crate::session::config::update_config(|config| {
                    let detect_as = &mut config.session.agent_detect_as;
                    detect_as.remove("claude-a");
                    if let Some(base) = mapping {
                        detect_as.insert("claude-a".into(), base.into());
                    }
                })
                .unwrap();
                let (workers, controls) = Default::default();
                let listed =
                    crate::server::api::sessions::project_sessions(&state, &workers, &controls)
                        .await
                        .unwrap();
                assert_eq!(listed[0].acp_agent_display_name.as_deref(), Some(shown));
                assert_eq!(listed[0].acp_worker_agent.as_deref(), worker);

                let query = axum::extract::Query(AcpAgentsQuery {
                    session_id: Some(id.clone()),
                });
                let response = list_acp_agents(State(state.clone()), query).await;
                let body = axum::body::to_bytes(response.into_body(), usize::MAX);
                let entries: serde_json::Value =
                    serde_json::from_slice(&body.await.unwrap()).unwrap();
                let claude = entries
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["name"] == "claude")
                    .unwrap();
                assert_eq!(claude["current"], true);
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn agent_list_refuses_a_terminal_session_in_cityhall() {
        let _home = crate::session::test_support::isolate_app_dir();
        let row = crate::session::Instance::new("terminal", "/tmp/aoe-terminal");
        let session_id = Some(row.id.clone());
        let state = crate::server::test_support::build_test_app_state_cityhall(vec![row]);
        let query = axum::extract::Query(AcpAgentsQuery { session_id });
        let response = list_acp_agents(State(state), query).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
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
    async fn spawn_request_agent_override_captures_base_presentation_without_changing_row() {
        use crate::acp::agent_profiles::Presentation;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_detect_as
                .insert("wrapped".into(), "omp".into());
            // No installed adapter is needed to reach the controlled launcher.
            config.host_hooks.before_session = vec!["true".into()];
        })
        .unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut row =
            crate::session::Instance::new("spawn presentation", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.tool = "wrapped".into();
        row.agent_name = None;
        crate::server::test_support::select_retained_for_test(&mut row);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let (captured, mut launches) = tokio::sync::mpsc::unbounded_channel();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row.clone()],
            Arc::new(move |config, _| {
                captured.send(config.execution.unwrap()).unwrap();
                Box::pin(async {
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "captured presentation".into(),
                    ))
                })
            }),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut implicit_adapter = None;
        for (agent, expected) in [
            (
                None,
                Presentation {
                    agent: "wrapped".into(),
                    display_name: "wrapped".into(),
                },
            ),
            (
                Some("omp"),
                Presentation {
                    agent: "omp".into(),
                    display_name: crate::acp::display_name_for("omp").unwrap().into(),
                },
            ),
        ] {
            let response = spawn_acp(
                State(state.clone()),
                Path(row.id.clone()),
                Ok(Json(SpawnAcpRequest {
                    recovery: None,
                    agent: agent.map(str::to_owned),
                    model: None,
                    additional_dirs: Vec::new(),
                    provider_env: Vec::new(),
                })),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let execution = launches
                .try_recv()
                .expect("API request reaches the launch capture");
            assert_eq!(execution.presentation, Some(expected));
            if agent.is_none() {
                implicit_adapter = Some(execution.launched);
            } else {
                assert_eq!(Some(execution.launched), implicit_adapter);
            }
            let stored = crate::session::Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .remove(0);
            assert_eq!(
                stored.agent_name, None,
                "request selection is not persisted"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provider_switch_keeps_pinned_base_or_wrapper_selection_with_unset_row_agent() {
        use crate::acp::agent_profiles::{Execution, Launched, Presentation};
        for (presentation, captured_adapter) in [
            (Some("wrapped"), true),
            (Some("claude"), true),
            (None, true),
            (None, false),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config
                    .session
                    .agent_detect_as
                    .insert("wrapped".into(), "claude".into());
                config.host_hooks.before_session = vec!["true".into()];
            })
            .unwrap();
            let project = tempfile::tempdir().unwrap();
            let mut row = crate::session::Instance::new(
                "provider presentation",
                project.path().to_str().unwrap(),
            );
            row.source_profile = "default".into();
            row.runtime = crate::session::View::Structured;
            row.tool = "wrapped".into();
            row.agent_name = None;
            row.agent_provider = Some("anthropic".into());
            crate::server::test_support::select_retained_for_test(&mut row);
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let (captured, mut launches) = tokio::sync::mpsc::unbounded_channel();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                Arc::new(move |config, _| {
                    captured.send(config.execution.unwrap()).unwrap();
                    Box::pin(async {
                        Err(crate::acp::acp_client::AcpError::Spawn(
                            "captured provider launch".into(),
                        ))
                    })
                }),
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let registry = crate::acp::AgentRegistry::with_defaults();
            state.acp_supervisor.test_insert_worker(&row.id).await;
            state
                .acp_supervisor
                .test_pin(
                    &row.id,
                    "claude",
                    Execution {
                        launched: captured_adapter
                            .then(|| Launched::of(&registry, &Default::default(), "claude")),
                        presentation: presentation
                            .map(|agent| Presentation::of(&registry, &Default::default(), agent)),
                        ..Default::default()
                    },
                )
                .await;
            let response = switch_acp_provider(
                State(state.clone()),
                Path(row.id.clone()),
                Ok(Json(SwitchProviderRequest {
                    provider: "vertex".into(),
                })),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let execution = launches
                .try_recv()
                .expect("provider replacement reaches launch");
            let expected = presentation.unwrap_or("claude");
            assert_eq!(
                execution.presentation,
                Some(Presentation::of(&registry, &Default::default(), expected)),
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provider_switch_restarts_a_registered_alias_after_bundled_claude_fallback() {
        use crate::acp::acp_client::{AcpClient, IncompatibleAgentError, SpawnConfig};
        use crate::acp::event_store::EventStore;
        use crate::acp::resolved_agent::AcpAgentSource;
        use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
        use crate::acp::state::StartupErrorDetail;
        use crate::acp::supervisor::test_support::{
            attested_test_identity, save_attested_test_record,
        };
        use crate::acp::supervisor::{ChannelSink, Launcher, Supervisor};
        use crate::process::worker_registry::{ResumeAuthority, ScopeOwnership};
        use crate::server::test_support as support;
        use crate::session::Instance;
        use std::sync::atomic::{AtomicU32, Ordering};

        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let bin = crate::plugin::plugins_dir().unwrap().join("aoe.zeta/bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::session::test_support::write_stub_adapter(&bin, "proxy");
        let manifest = ZETA_MANIFEST
            .replace("acme.zeta", "aoe.zeta")
            .replace("tool = \"zeta\"", "tool = \"claude\"")
            .replace(
                "id = \"zeta-acp\"",
                "id = \"claude\"\naliases = [\"zeta-claude\"]",
            )
            .replace(
                "failure_policy = \"refuse\"",
                "failure_policy = \"neutral_boot\"",
            )
            + "[agent_integrations.acp.env]\nallowlist = [\"ZZ_KEY\"]\n";
        crate::session::test_support::install_agent_plugin("aoe.zeta", &manifest);

        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("provider fallback", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.tool = "claude".into();
        row.agent_provider = Some("anthropic".into());
        row.agent_model = Some("old-model".into());
        row.acp_session_id = Some(uuid::Uuid::new_v4().to_string());
        support::select_retained_for_test(&mut row);
        support::seed_instances_on_disk_for_test("default", vec![row.clone()]);

        let control = Arc::new(FakeProcessControl::default());
        let process = control.clone();
        let (captured, mut launches) = tokio::sync::mpsc::unbounded_channel();
        let launch_number = AtomicU32::new(0);
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, id| {
            let pid = 4401 + launch_number.fetch_add(1, Ordering::Relaxed);
            let lease = config.launch_lease.as_ref().unwrap();
            lease.record_scope(ScopeOwnership::Unscoped);
            assert!(lease.record_runner(attested_test_identity(pid, config.generation)));
            save_attested_test_record(&id.0, pid, config.generation);
            process.alive(pid);
            let proxy = config.proxy.is_some();
            captured.send(config).unwrap();
            Box::pin(async move {
                if proxy {
                    let detail = StartupErrorDetail::InvalidProxyHello {
                        reason: "fixture rejected the proxy hello".into(),
                    };
                    Err(AcpError::IncompatibleAgent(Box::new(
                        IncompatibleAgentError {
                            message: detail.user_message(),
                            detail,
                        },
                    )))
                } else {
                    let (client, tx) = AcpClient::fake_for_test(id);
                    Ok(client
                        .with_runner_pid(pid)
                        .with_test_owned_event_producer(tx))
                }
            })
        });
        // Generate the pin through the real fallback path. The launch fixture stops at
        // connection (it does not issue native Load), so use a separate retained row for POST.
        let (events, _rx) = tokio::sync::broadcast::channel(8);
        let store = Arc::new(EventStore::temporary_for_test(100).unwrap());
        let source = Supervisor::new(Arc::new(ChannelSink::new(events, store)))
            .with_process_control(control.clone())
            .with_launcher(launcher.clone());
        let request = SpawnRequest {
            session_id: "provider-alias-fallback-source".into(),
            source_profile: None,
            agent_explicit: true,
            ..spawn_request_for(&row, "zeta-claude".into(), None)
        };
        let source_id = request.session_id.clone();
        source
            .spawn(request, ResumeAuthority::Explicit)
            .await
            .unwrap();
        let primary = launches
            .try_recv()
            .expect("registered alias reaches the plugin proxy");
        assert_eq!(primary.agent_key, "zeta-claude");
        assert!(primary.proxy.is_some());
        let fallback = launches
            .try_recv()
            .expect("proxy failure relaunches bundled Claude");
        assert_eq!(fallback.agent_key, "zeta-claude");
        assert_eq!(fallback.spec.command, "claude-agent-acp");
        assert_eq!(fallback.degraded.as_deref(), Some("Zeta Agent"));
        assert!(fallback.proxy.is_none());
        let pin = source.pinned(&source_id).await.unwrap();
        assert_eq!(pin.agent, "zeta-claude");
        assert!(
            matches!(pin.execution.launched.as_ref(), Some(Launched::Row {
            id, source: AcpAgentSource::Builtin, ..
        }) if id == "claude")
        );
        source.shutdown(&source_id).await.unwrap();

        let state = support::build_test_app_state_impl(
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            None,
            false,
            |_| {},
            |supervisor| {
                supervisor
                    .with_process_control(control)
                    .with_launcher(launcher)
            },
        );
        support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.test_insert_worker(&row.id).await;
        state
            .acp_supervisor
            .test_pin(&row.id, &pin.agent, pin.execution)
            .await;
        let response = post_provider_switch(&state, &row.id).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let switched: SwitchProviderResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(switched.session_id, row.id);
        assert_eq!(switched.provider, "vertex");
        assert!(switched.model_cleared);
        assert_eq!(switched.status, "running");

        let readmitted = launches
            .try_recv()
            .expect("provider switch restarts the alias's primary launch");
        assert_eq!(readmitted.agent_key, "zeta-claude");
        assert!(readmitted.proxy.is_some());
        let replacement = launches
            .try_recv()
            .expect("replacement falls back to bundled Claude");
        assert_eq!(replacement.agent_key, "zeta-claude");
        assert_eq!(replacement.stored_acp_session_id, row.acp_session_id);
        assert!(replacement
            .provider_routing
            .iter()
            .any(|(key, value)| { key == "CLAUDE_CODE_USE_VERTEX" && value == "1" }));
        assert_eq!(
            replacement.default_model.as_deref(),
            Some(PROVIDER_DEFAULT_MODEL)
        );
        assert!(launches.try_recv().is_err());
        let stored = support::load_instances_from_disk_for_test("default").remove(0);
        assert_eq!(stored.agent_provider.as_deref(), Some("vertex"));
        assert_eq!(stored.agent_model.as_deref(), Some(PROVIDER_DEFAULT_MODEL));
        assert_eq!(stored.agent_name, row.agent_name);
        assert_eq!(stored.resume_intent, row.resume_intent);
        state.acp_supervisor.shutdown(&row.id).await.unwrap();
    }

    async fn post_provider_switch(state: &Arc<AppState>, id: &str) -> Response {
        use tower::ServiceExt;

        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{id}/acp/switch-provider"))
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"provider":"vertex"}"#))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            crate::server::peer::ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
        ));
        crate::server::test_support::build_router_for_test(state.clone())
            .oneshot(request)
            .await
            .unwrap()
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
                    retire_restart_worker(&state, &row, &restart, None, None, None, None).await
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
            // Any `before_session` hook lets the switch pass without a host `codex-acp`.
            crate::session::config::update_config(|c| {
                c.host_hooks.before_session = vec!["true".into()];
            })
            .unwrap();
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
                    Ok(Json(SwitchProviderRequest { provider })),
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
        let provider = crate::session::environment::AGENT_PROVIDERS
            .iter()
            .find(|provider| **provider != "anthropic")
            .unwrap()
            .to_string();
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
            Ok(Json(SwitchProviderRequest { provider })),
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
    async fn switch_rejects_a_target_that_cannot_start_without_stopping_the_worker() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            for (name, command) in [
                ("ghost", "/nonexistent/ghost-acp"),
                ("folder", "/tmp"),
                ("broken", "broken-acp \"unterminated"),
            ] {
                session.agent_acp_cmd.insert(name.into(), command.into());
            }
            session
                .agent_detect_as
                .insert("broken".into(), "claude".into());
        })
        .unwrap();
        #[cfg(unix)]
        let prebuilt = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let _prebuilt = {
            use std::os::unix::fs::PermissionsExt;
            let adapter = prebuilt.path().join("codex-acp");
            std::fs::write(&adapter, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o644)).unwrap();
            crate::session::test_support::EnvGuard::set(&[(
                "AOE_ACP_ADAPTERS_DIR",
                prebuilt.path(),
            )])
        };
        for (target, code, message) in [
            #[cfg(unix)]
            ("codex", "acp_adapter_missing", "not an executable file"),
            ("ghost", "acp_adapter_missing", "was not found"),
            ("folder", "acp_adapter_missing", "can't be run"),
            ("broken", "agent_unavailable", "can't be used"),
        ] {
            let mut instance = crate::session::Instance::new(target, "/tmp/aoe-missing");
            instance.agent_name = Some("claude".into());
            instance.runtime = crate::session::View::Structured;
            instance.source_profile = "default".into();
            crate::server::test_support::select_retained_for_test(&mut instance);
            let id = instance.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![instance.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![instance]);
            state.acp_supervisor.test_insert_worker(&id).await;
            let request = SwitchAgentRequest {
                target: target.into(),
                model: None,
                reason: None,
            };
            let response =
                switch_acp_agent(State(state.clone()), Path(id.clone()), Ok(Json(request)))
                    .await
                    .into_response();
            assert!(state.acp_supervisor.is_running(&id).await, "{target}");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{target}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], code, "{target}");
            assert!(
                body["message"].as_str().unwrap().contains(message),
                "{body}"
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
            let (native, exclusion) = launch_store_for(&state, &launch_row, exclusion)
                .await
                .unwrap();
            let _exclusion = persist_agent_switch(native, &id, "codex", requested, exclusion, None)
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

        for provider in crate::session::environment::AGENT_PROVIDERS {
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
            persist_provider_switch(native, &expected, provider, exclusion)
                .await
                .expect("persisting the pick");

            let on_disk = crate::server::test_support::load_instances_from_disk_for_test(profile);
            let stored = on_disk.iter().find(|i| i.id == id).expect("seeded row");
            assert_eq!(
                stored.agent_provider.as_deref(),
                Some(*provider),
                "the disk row is what a restart reads"
            );
            assert_eq!(stored.agent_model.as_deref(), Some(PROVIDER_DEFAULT_MODEL));
            assert_eq!(stored.acp_session_id.as_deref(), Some("acp-old"));
            assert_eq!(stored.acp_effort.as_deref(), Some("high"));

            let memory = state.instances.read().await;
            let live = memory.iter().find(|i| i.id == id).expect("instance");
            assert_eq!(live.agent_provider.as_deref(), Some(*provider));
            assert_eq!(live.agent_model.as_deref(), Some(PROVIDER_DEFAULT_MODEL));
        }
    }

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
            persist_provider_switch(store.clone(), source, "vertex", exclusion)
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
        let codex = Launched::Row {
            id: "codex".into(),
            source: crate::acp::resolved_agent::AcpAgentSource::Builtin,
            display_name: None,
        };
        for (case, pin, code) in [
            ("unproven stop", None, "worker_not_stopped"),
            (
                "legacy codex",
                Some(("codex", None)),
                "provider_switch_unsupported",
            ),
            (
                "Claude key with a Codex adapter",
                Some(("claude", Some(codex))),
                "provider_switch_unsupported",
            ),
            (
                "Claude key with a custom command",
                Some(("claude", Some(Launched::OwnCommand))),
                "provider_switch_unsupported",
            ),
        ] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let mut inst = crate::session::Instance::new("claude", "/tmp/aoe-switch-provider-gate");
            inst.source_profile = profile.into();
            inst.runtime = crate::session::View::Structured;
            inst.agent_name = Some("claude".to_string());
            inst.agent_model = Some("claude-fable-5-1".to_string());
            support::select_retained_for_test(&mut inst);
            let id = inst.id.clone();
            support::seed_instances_on_disk_for_test(profile, vec![inst.clone()]);
            let state = support::build_test_app_state_with_launcher(
                vec![inst],
                Arc::new(|_, _| panic!("a refused provider switch must not launch")),
            );
            support::refresh_canonical_metadata_for_test(&state).await;
            let lease = if let Some((agent, launched)) = pin {
                state.acp_supervisor.test_insert_worker(&id).await;
                state
                    .acp_supervisor
                    .test_pin(
                        &id,
                        agent,
                        crate::acp::agent_profiles::Execution {
                            launched,
                            ..Default::default()
                        },
                    )
                    .await;
                None
            } else {
                state.acp_supervisor.test_hold_stopping(&id)
            };

            let response = post_provider_switch(&state, &id).await;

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
            match lease {
                Some(lease) => state.acp_supervisor.test_settle_stopping(&lease),
                None => assert!(state.acp_supervisor.is_running(&id).await, "{case}"),
            }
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
}
