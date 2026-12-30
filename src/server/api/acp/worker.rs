//! Worker spawn, shutdown, and agent switching.

use crate::session::AgentSwitchUndo;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::acp::protocol::{
    StopAcpWorkerBody, StopAcpWorkerReceipt, SwitchAgentRequest, SwitchAgentResponse,
    SwitchProviderRequest, SwitchProviderResponse,
};
use crate::acp::state::StartupCause;
use crate::acp::version_probe::{core_pins, AcpLaunches, PathLaunch};
use crate::server::acp_events::{RetryOrigin, RetryStartingGuard};
use crate::server::acp_reconciler::{
    discard_restart_continuation, install_rate_limit_continuation, prepare_restart_continuation,
};
use crate::server::api::find_instance;
use crate::server::api::sessions::{
    stop_structured_with_commit, worker_stop_refused, StructuredStopTarget,
};

use super::*;
use crate::server::principal::{authorize, Capability, Principal};

#[derive(Debug, Deserialize)]
pub struct SpawnAcpRequest {
    /// Falls back to `Supervisor::pick_agent_for_tool`.
    pub agent: Option<String>,
    pub model: Option<String>,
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
) -> Option<Timestamp> {
    let store = Arc::clone(&state.acp_event_store);
    let id_for_probe = id.to_string();
    tokio::task::spawn_blocking(move || {
        let park = store.rate_limit_park(&id_for_probe);
        rate_limit_resume_marker_resets_at(park.as_ref(), Timestamp::now())
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(target: "http.api.acp", session = %id, "rate-limit resume probe failed: {e}");
        None
    })
}

/// The memory check runs before the handler's awaits, during which a peer such as
/// `aoe session archive` or `aoe rm --purge` can shelve or remove the stored row, so
/// recheck it right before spawning.
async fn refuse_if_stored_row_shelved(
    state: &AppState,
    instance: &crate::session::Instance,
) -> Option<Response> {
    match crate::server::api::load_persisted_instance(state, &instance.source_profile, &instance.id)
        .await
    {
        // A purge removes the row while the cache may still hold it.
        Ok(None) => Some(session_not_found()),
        Ok(Some(stored)) => stored
            .ensure_startable()
            .err()
            .map(crate::server::api::start_blocked_response),
        Err(resp) => Some(resp),
    }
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
    let spawn_request = match state.acp_supervisor.begin_spawn_request(&id) {
        Ok(request) => request,
        Err(error) => return supervisor_error_response("spawn cancelled", &error),
    };
    // A stop must be able to cancel a launch waiting on either exclusion guard.
    let exclusion = tokio::select! {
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
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }
    if !instance.launch_is_finalized() {
        return (StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "creation_not_finalized", "message": "The structured session launch is not finalized",
        }))).into_response();
    }

    // Before the Stop is consumed; this also answers while the switch's target holds the lease.
    if state.acp_supervisor.agent_switch_refuses_launches(&id) {
        return supervisor_error_response("spawn failed", &SupervisorError::SwitchInProgress(id));
    }
    let origin = retry_origin(&instance);
    let instance =
        match crate::server::api::sessions::resume_structured_stop(&state, instance).await {
            Ok(instance) => instance,
            Err(response) => return response,
        };
    let prepared = RetryStartingGuard::prepare(&state, &id, origin).await;
    let explicit = req.agent.clone().or_else(|| instance.agent_name.clone());
    let agent = pick_agent(&state, &instance, explicit.as_deref()).await;
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    // The request's auth payload and the agent it selected count for the sandbox login
    // admission of this launch only: they are passed by value into the check and are never
    // stored. The admission reads the allowlist of the agent the launch below runs.
    let request_env: Vec<(String, String)> = req
        .provider_env
        .iter()
        .map(|p| (p.key.clone(), p.value.clone()))
        .collect();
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
    // A stop that won during preparation is a cancellation, whatever the preparation returned.
    if spawn_request.cancellation().is_cancelled() {
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let (sandbox_info, exclusion) = match ensured {
        Ok(info) => info,
        Err((e, exclusion)) => {
            match prepared {
                Some(prepared) => prepared.fail_preparation(&agent, &e, exclusion),
                None => publish_unreadable_config(&state, &instance, exclusion, &e).await,
            }
            return launch_error_response("sandbox container ensure", &e);
        }
    };
    let rate_limit_resume_resets_at = rate_limit_resume_probe(&state, &id).await;
    if spawn_request.cancellation().is_cancelled() {
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }

    // Explicit resume has settled and consumed only the observed native stop.

    let request = SpawnRequest {
        launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
            store: native,
            generation: instance.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        }),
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
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
        return resp;
    }
    if spawn_request.cancellation().is_cancelled() {
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    // Reserve the lifecycle generation while the preparation exclusion is
    // still held, then release all request locks before spawn configuration
    // and before_session hooks. Hooks may re-enter the API for this session.
    let reservation = match state
        .acp_supervisor
        .reserve_spawn(
            &id,
            request.resume_kind(),
            crate::process::worker_registry::ResumeAuthority::Explicit,
        )
        .await
    {
        Ok(reservation) => Some(reservation),
        Err(SupervisorError::AlreadyRunning(_)) if rate_limit_resume_resets_at.is_some() => None,
        Err(e) => return supervisor_error_response("spawn failed", &e),
    };
    if spawn_request.cancellation().is_cancelled() {
        drop(reservation);
        return supervisor_error_response(
            "spawn cancelled",
            &SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    if reservation.is_some() && !super::super::agent_policy().await.allows(&agent) {
        return supervisor_error_response(
            "spawn failed",
            &SupervisorError::AgentNotAllowed(agent.clone()),
        );
    }
    // Past every refusal: only the launch itself can fail from here.
    let starting = match (&reservation, prepared) {
        (Some(reservation), Some(mut prepared)) => {
            prepared.admit(reservation.lease().epoch()).await;
            Some(prepared)
        }
        (Some(reservation), None) => {
            RetryStartingGuard::begin(&state, &id, origin, reservation.lease().epoch()).await
        }
        (None, _) => None,
    };
    drop(exclusion);
    if let Some(reservation) = reservation {
        // A launch the user asked for may start over, as it could before an MCP reload.
        crate::acp::mcp_stamp::McpStamp::release_reload(&request.session_id);
        if let Err(e) = state.acp_supervisor.spawn_inner(request, reservation).await {
            if let Some(starting) = starting {
                starting.fail(&agent, &e);
            }
            return supervisor_error_response("spawn failed", &e);
        }
    }
    // The worker is installed, so its own frames move the row whatever happens to this request.
    if let Some(starting) = starting {
        starting.disarm();
    }
    #[cfg(test)]
    crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!("{id}#launched")).await;
    if rate_limit_resume_resets_at.is_some() {
        // Reacquire only for installing the continuation. The guard is not
        // held while the adapter launch and its hooks run.
        let exclusion = tokio::select! {
            biased;
            _ = spawn_request.cancellation().cancelled() => {
                return supervisor_error_response(
                    "spawn cancelled",
                    &SupervisorError::spawn_cancelled(id.clone()),
                );
            }
            exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true) => exclusion,
        };
        if let Ok(mut exclusion) = exclusion {
            if spawn_request.cancellation().is_cancelled() {
                return supervisor_error_response(
                    "spawn cancelled",
                    &SupervisorError::spawn_cancelled(id.clone()),
                );
            }
            if let Some(submission) = exclusion.take_submission() {
                let _ = install_rate_limit_continuation(&state, &id, submission).await;
            }
        }
    }
    if let Some(resets_at) = rate_limit_resume_resets_at {
        // The manual breadcrumb is the budget's disarm step, so it fires
        // whether or not a queued prompt superseded the continuation.
        state
            .acp_supervisor
            .publish_rate_limit_auto_resumed(&id, resets_at, true);
    }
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
        .run("server.acp.restart", async move {
            restart_acp_inner(state, id, req).await
        })
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn restart_purge_conflict() -> Response {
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
            return crate::server::api::switch_in_progress_response();
        }
        Err(crate::acp::supervisor::RestartClaimConflict::Restart) => {
            return (
                StatusCode::CONFLICT,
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
    if let Some(refused) = crate::server::api::refuse_host_launch(preflight_instance.is_sandboxed())
    {
        return refused;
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
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &preflight_instance).await {
        return resp;
    }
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

    let stop_request = state
        .acp_supervisor
        .begin_restart_stop_request(&id, &restart)
        .await;
    let was_resuming = stop_request.cancelled_launch();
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
        if let Err(e) = state
            .acp_supervisor
            .shutdown_and_wait_for_restart(
                &id,
                std::time::Duration::from_secs(5),
                &restart,
                stop_request.terminal(),
            )
            .await
        {
            return supervisor_error_response("restart shutdown failed", &e);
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
    // `sandbox.required` may have turned on while this waited: keep the running worker.
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }
    // Running workers are stopped only after the submission barrier is held.
    if !was_resuming {
        // The barrier is held, so no prompt joins the list after this read.
        let (carried, assigned) = state.acp_supervisor.take_unconsumed_prompts(&id).await;
        // An assigned worker may be mid-turn, and that turn's Stopped is its own.
        let handoff = !carried.is_empty() && !assigned;
        let terminal = if handoff {
            crate::acp::runner_lifecycle::StopTerminal::Handoff
        } else {
            crate::acp::runner_lifecycle::StopTerminal::Publish
        };
        restart.carried().extend(carried);
        if let Err(e) = state
            .acp_supervisor
            .shutdown_and_wait_for_restart(
                &id,
                std::time::Duration::from_secs(5),
                &restart,
                terminal,
            )
            .await
        {
            return supervisor_error_response("restart shutdown failed", &e);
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
    let instance =
        match crate::server::api::sessions::resume_structured_stop(&state, instance).await {
            Ok(instance) => instance,
            Err(response) => return response,
        };
    let prepared = RetryStartingGuard::prepare(&state, &id, origin).await;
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
    // A stop that won during preparation is a cancellation, whatever the preparation returned.
    if restart.is_cancelled() {
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let (sandbox_info, exclusion) = match ensured {
        Ok(info) => info,
        Err((error, exclusion)) => {
            match prepared {
                Some(prepared) => prepared.fail_preparation(&agent, &error, exclusion),
                None => publish_unreadable_config(&state, &instance, exclusion, &error).await,
            }
            return launch_error_response("sandbox container ensure", &error);
        }
    };
    if !state.acp_supervisor.settle_owed_stop(&id).await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "the previous worker's stop is not durable",
        )
            .into_response();
    }
    // A worker can retire on a rate limit while restart is settling its stop.
    let park = match tokio::task::spawn_blocking({
        let (state, id) = (state.clone(), id.clone());
        move || {
            state.acp_supervisor.flush_events();
            state.acp_event_store.rate_limit_park_checked(&id)
        }
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    {
        Ok(park) => park,
        Err(error) => return launch_error_response("read rate-limit park for restart", &error),
    };
    let rate_limit_resume_resets_at =
        rate_limit_resume_marker_resets_at(park.as_ref(), Timestamp::now());
    let limit_at_ms = park
        .as_ref()
        .and_then(|park| park.info.as_ref().map(|_| park.recorded_at_ms));
    let request = SpawnRequest {
        launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
            store: native.clone(),
            generation: instance.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        }),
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
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
        return resp;
    }
    if restart.is_cancelled() {
        return supervisor_error_response(
            "restart cancelled by a stop request",
            &crate::acp::supervisor::SupervisorError::spawn_cancelled(id.clone()),
        );
    }
    let mut reservation = match state
        .acp_supervisor
        .reserve_for_restart(
            &id,
            request.resume_kind(),
            crate::process::worker_registry::ResumeAuthority::Explicit,
            &restart,
        )
        .await
    {
        Ok(reservation) => reservation,
        Err(SupervisorError::PurgeInProgress(_)) => return restart_purge_conflict(),
        Err(e) => return supervisor_error_response("restart spawn failed", &e),
    };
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
    if let Some(resets_at) = rate_limit_resume_resets_at {
        let prepared = prepare_restart_continuation(
            &state,
            &id,
            native.clone(),
            restart.cancellation().clone(),
            limit_at_ms,
            &mut installed_turn,
        )
        .await;
        if restart.is_cancelled() {
            drop(reservation);
            drop(exclusion);
            return cancelled(installed_turn).await;
        }
        if let Err(error) = prepared {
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
        reservation.manual_rate_limit_resume = Some(resets_at);
    }
    // Past every refusal, capacity included, and after resume_structured_stop read the row's
    // `Stopped`.
    let starting = match prepared {
        Some(mut prepared) => {
            prepared.admit(reservation.lease().epoch()).await;
            Some(prepared)
        }
        None => RetryStartingGuard::begin(&state, &id, origin, reservation.lease().epoch()).await,
    };
    drop(exclusion);
    // A launch the user asked for may start over, as it could before an MCP reload.
    crate::acp::mcp_stamp::McpStamp::release_reload(&request.session_id);
    match state.acp_supervisor.spawn_inner(request, reservation).await {
        Ok(()) => {
            abandon.armed = false;
            if let Some(starting) = starting {
                starting.disarm();
            }
            let worker = state.acp_supervisor.worker_state(&id).await;
            if restart.is_cancelled() {
                return cancelled(installed_turn).await;
            }
            if worker != crate::daemon::AcpWorkerState::Running {
                return worker_not_ready_response(
                    "worker_not_ready: replacement worker is no longer running",
                );
            }
            state.acp_supervisor.note_restart_succeeded(&id);
            Json(SpawnAcpResponse {
                session_id: id,
                agent,
                status: "running",
            })
            .into_response()
        }
        Err(e) => {
            if let Some(starting) = starting {
                starting.fail(&agent, &e);
            }
            if restart.is_cancelled() {
                return cancelled(installed_turn).await;
            }
            supervisor_error_response("restart spawn failed", &e)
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
        return Err((
            StatusCode::FORBIDDEN,
            SupervisorError::AgentNotAllowed(agent.to_string()).to_string(),
        )
            .into_response());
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
            match stop_structured_with_commit(
                &state,
                instance.source_profile,
                &id,
                StructuredStopTarget::Session {
                    turn: stop_claim.probe(),
                    highest_seq: None,
                },
                None,
            )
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
            return worker_stop_refused("Worker ownership is not available; nothing changed")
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
    let from_agent = match state.acp_supervisor.worker_agent_key(&instance.id).await {
        Some(agent) => agent,
        None => pick_agent(state, instance, instance.agent_name.as_deref()).await,
    };
    if from_agent == target {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("session is already using {target}"),
        )
            .into_response());
    }
    Ok(from_agent)
}

/// What the switch commit changed.
struct SwitchCommit {
    previous: AgentSwitchUndo,
    /// The saved link before this switch.
    older: Option<Box<AgentSwitchUndo>>,
    /// The saved row, when the switch went back to the link's agent and resumes it.
    resumed: Option<crate::session::Instance>,
    /// The saved link now holds `previous`, so a switch back resumes it.
    linked: bool,
    /// Native ids of `previous` and `older` that another row already held.
    shared_native_ids: Vec<String>,
    /// Native ids the commit left on the row. Only a transfer to another row removes one.
    left_native_ids: Vec<String>,
}

async fn persist_agent_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    id: &str,
    from: &str,
    target: &str,
    model: Option<&str>,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
) -> anyhow::Result<(SwitchCommit, crate::server::acp_sandbox::LaunchExclusion)> {
    use crate::session::SessionStore;
    let id = id.to_owned();
    let from = from.to_owned();
    let target = target.to_owned();
    let model = model.map(str::to_owned);
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut saved = None;
        store.commit(&mut |rows, _| {
            let instance = rows
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            let older = instance.agent_switch_undo.take();
            let previous = AgentSwitchUndo::capture(instance, &from);
            let link = older.as_ref().filter(|link| link.agent == target);
            if let Some(link) = link {
                link.apply(instance);
                // A history replay clears the journal, which holds every agent since.
                instance.import_pending = None;
                // The link may hold none, and the default agent can change.
                instance.agent_name = Some(target.clone());
                if model.is_some() {
                    instance.agent_model = model.clone();
                }
            } else {
                instance.agent_name = Some(target.clone());
                instance.acp_session_id = None;
                instance.import_pending = None;
                instance.fork_pending = None;
                // A boot launch would take its Claude store and history from these.
                instance.set_agent_conversation(None, None, None);
                instance.resume_intent = crate::session::ResumeIntent::Default;
                instance.resume_binding = None;
                instance.acp_effort = None;
                instance.acp_model_config.clear();
                instance.agent_model = model.clone();
                if !instance.yolo_mode {
                    instance.acp_mode_id = None;
                }
                // A resumed link keeps its own value: its conversation can go to Terminal.
                instance.terminal_rebind_pending = true;
            }
            // Neither a blank row nor one with only a native id may replace a saved link.
            let linked = previous.acp_session_id.is_some()
                || previous.fork_pending.is_some()
                || older.is_none() && previous.agent_session_id.is_some();
            instance.agent_switch_undo = if linked {
                Some(Box::new(previous.clone()))
            } else {
                older.clone()
            };
            let resumed = link.is_some().then(|| instance.clone());
            let left_native_ids = instance.named_native_ids().map(str::to_owned).collect();
            let shared_native_ids = std::iter::once(&previous)
                .chain(older.as_deref())
                .flat_map(|link| link.native_ids_held_elsewhere(rows, &id))
                .map(str::to_owned)
                .collect();
            saved = Some(SwitchCommit {
                resumed,
                previous,
                older,
                linked,
                shared_native_ids,
                left_native_ids,
            });
            Ok(())
        })?;
        let saved = saved.ok_or(crate::session::SessionGone)?;
        Ok((saved, exclusion))
    })
    .await?
}

fn events_pending_response() -> Response {
    super::super::api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "events_pending",
        "The agent was not switched. The session still uses its old agent, which was stopped. \
         Try the switch again in a moment.",
    )
}

/// A switch write reached disk but the Daemon did not adopt it, so neither value is promised.
fn unconfirmed_write_response(id: &str, error: &anyhow::Error, outcome: &str) -> Response {
    tracing::error!(target: "acp.switch", session = %id, error = %format_args!("{error:#}"),
        "an agent switch write was not adopted");
    super::super::api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persist_failed",
        format!("{outcome} Check which agent the session uses before you retry."),
    )
}

/// The launch failure's status and code, with `outcome` saying which agent the session has.
/// The cause follows it only when it is the agent's own, without the session id.
fn failed_launch_response(id: &str, error: &SupervisorError, outcome: String) -> Response {
    let cause = error.to_string();
    tracing::warn!(target: "acp.switch", session = %id, error = %cause, "the target did not start");
    let shown = matches!(
        error,
        SupervisorError::Acp(_) | SupervisorError::InvalidAgentCommand(_)
    ) && !cause.contains(id);
    let message = if shown {
        format!("{outcome} {cause}")
    } else {
        outcome
    };
    let (mut parts, _) = supervisor_error_response("spawn failed", error).into_parts();
    let header = parts.headers.remove(crate::daemon::ERROR_CODE_HEADER);
    let code = header
        .as_ref()
        .and_then(|code| code.to_str().ok())
        .unwrap_or("agent_switch_failed");
    let mut response = super::super::api_error(parts.status, code, message);
    if let Some(header) = header {
        response
            .headers_mut()
            .insert(crate::daemon::ERROR_CODE_HEADER, header);
    }
    response
}

/// Undo the switch commit after a failed launch, while the row is still as the
/// commit left it. The switch claim keeps other launches out.
async fn restore_previous_agent(
    state: &Arc<AppState>,
    launched: &crate::session::Instance,
    target: &str,
    saved: SwitchCommit,
) -> anyhow::Result<bool> {
    use crate::session::SessionStore;
    let id = launched.id.clone();
    let target = target.to_owned();
    let (left_name, left_session) = match &saved.resumed {
        Some(row) => (row.agent_name.clone(), row.acp_session_id.clone()),
        None => (Some(target), None),
    };
    let exclusion =
        crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true).await?;
    let profile = launched.source_profile.clone();
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let _exclusion = exclusion;
        // Not the launch store: it refuses a row archived during the launch.
        let store = crate::server::session_store::NativeSessionStore::open(
            state,
            &profile,
            Some(id.clone()),
        )?;
        let mut restored = false;
        store.commit(&mut |rows, _| {
            // A peer's pin can take a native id while the launch holds the row.
            let now: Vec<&str> = rows
                .iter()
                .filter(|row| row.id == id)
                .flat_map(crate::session::Instance::named_native_ids)
                .collect();
            let mut previous = saved.previous.clone();
            let mut older = saved.older.clone();
            for link in std::iter::once(&mut previous).chain(older.as_deref_mut()) {
                let taken: Vec<String> = link
                    .native_ids_held_elsewhere(rows, &id)
                    // Shared before the switch counts once this row's own copy is gone.
                    .filter(|sid| {
                        !saved.shared_native_ids.iter().any(|shared| shared == sid)
                            || saved.left_native_ids.iter().any(|left| left == sid)
                                && !now.contains(sid)
                    })
                    .map(str::to_owned)
                    .collect();
                for sid in taken {
                    link.forget_native(&sid);
                }
            }
            if let Some(row) = rows.iter_mut().find(|row| {
                row.id == id
                    && row.agent_name == left_name
                    && row.acp_session_id == left_session
                    && row.is_structured()
            }) {
                previous.apply(row);
                // Its conversation stays with the agent that ran it, when the row would pick
                // another now or a configuration change could make it.
                let ran = &previous.agent;
                if (row.acp_session_id.is_some() || row.fork_pending.is_some())
                    && (row.spawned_acp_agent(&row.effective_profile(), row.agent_name.clone())
                        != *ran
                        || *ran == row.tool && !crate::session::tool_names_agent(&row.tool, ran))
                {
                    row.agent_name = Some(ran.clone());
                }
                row.agent_switch_undo = older.clone();
                restored = true;
            }
            Ok(())
        })?;
        Ok(restored)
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
    // Runtime-owned so a dropped request can't skip the restore after a failed launch.
    let work = state.runtime.work.clone();
    match work
        .run("server.acp.switch_agent", async move {
            switch_acp_agent_inner(state, id, req).await
        })
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn switch_acp_agent_inner(
    state: Arc<AppState>,
    id: String,
    req: SwitchAgentRequest,
) -> Response {
    let target = req.target.trim().to_string();
    if target.is_empty() {
        return (StatusCode::BAD_REQUEST, "target is required").into_response();
    }
    let switch_request = match state.acp_supervisor.begin_agent_switch_request(&id) {
        Ok(request) => request,
        Err(error) => return supervisor_error_response("agent switch failed", &error),
    };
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
    let from_agent = match check_switch_target(&state, &instance, &target).await {
        Ok(agent) => agent,
        Err(resp) => return resp,
    };
    switch_request.refuse_other_launches();
    let instance =
        match crate::server::api::sessions::resume_structured_stop(&state, instance).await {
            Ok(instance) => instance,
            Err(response) => return response,
        };
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    // Sandbox login admission of the launch below, which runs `target`: refused here, a
    // switch leaves the running worker alone. The container ensure after the stop checks
    // again, on the same target. It resolves a `before_start` hook the cheap decision cannot
    // see, once per session (the resolution is the session's, not this copy's), so the
    // launch below reuses it.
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
    let before_seq = state.acp_event_store.highest_seq(&id);
    // `sandbox.required` may have turned on while this waited: keep the running worker.
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }

    let lags = crate::server::acp_events::listener_lags(&state);
    if let Err(e) = state
        .acp_supervisor
        .shutdown_and_wait(&id, std::time::Duration::from_secs(5))
        .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("shutdown failed before agent switch: {e}"),
        )
            .into_response();
    }
    // The old worker's last frames must reach the row before it is saved. The listener takes
    // the session lock to apply them.
    drop(exclusion);
    if let Err(error) = crate::server::acp_events::listener_catch_up(&state, lags).await {
        tracing::warn!(target: "acp.switch", session = %id, error = %format_args!("{error:#}"),
            "the old agent's events are not applied yet");
        return events_pending_response();
    }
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
    {
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
            inst.acp_load_session_capable = None;
        }
    }

    // Admitted on the allowlist of `target`: the row names the old agent until
    // `persist_agent_switch`.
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
            Err(e) => return launch_error_response("sandbox container ensure", &e),
        };

    let model = req.model.clone();
    let resumes = instance
        .agent_switch_undo
        .as_ref()
        .is_some_and(|link| link.agent == target && link.acp_session_id.is_some());
    let mut switched = instance.clone();
    switched.agent_name = Some(target.clone());

    // A new backend starts a fresh session. Effort and mode vocabularies are
    // adapter-specific, so the old picks are dropped too. A yolo session keeps
    // its mode: clearing it would fall back to the new agent's bypass mode.
    let admission = crate::acp::supervisor::LaunchAdmission {
        store: native.clone(),
        generation: instance.lifecycle_generation,
        namespace: Some(state.profile_namespace.clone()),
    };
    let resume_sandbox = sandbox_info.clone();
    let mut request = SpawnRequest {
        account: crate::server::acp_reconciler::launch_account(&switched),
        launch_admission: Some(admission.clone()),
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
        sandbox_continuation: crate::acp::supervisor::SandboxContinuation::Fresh,
        claude_store_pin: None,
        proxy: None,
        ..spawn_request_for(&instance, target.clone(), sandbox_info)
    };
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &instance).await {
        return resp;
    }
    let reservation = match state
        .acp_supervisor
        .reserve_for_switch(
            &id,
            crate::acp::supervisor::ResumeKind::spawn(resumes),
            crate::process::worker_registry::ResumeAuthority::Explicit,
            &switch_request,
        )
        .await
    {
        Ok(reservation) => reservation,
        Err(e) => return supervisor_error_response("spawn failed", &e),
    };
    // Saved before the launch, so nothing the target reports is overwritten.
    let (saved, exclusion) = match persist_agent_switch(
        native,
        &id,
        &from_agent,
        &target,
        model.as_deref(),
        exclusion,
    )
    .await
    {
        Ok(saved) => saved,
        Err(error) => {
            drop(reservation);
            if error.is::<crate::session::SessionCommitApplied>() {
                state.acp_supervisor.request_respawn(&id);
                let outcome = format!(
                    "The switch to {target} may have been saved, but that could not be \
                         confirmed."
                );
                return unconfirmed_write_response(&id, &error, &outcome);
            }
            if is_store_write_failure(&error) {
                return persist_failure_response(&state, &id, "agent switch", &error).await;
            }
            return launch_error_response("agent switch", &error);
        }
    };
    drop(exclusion);
    if let Some(row) = &saved.resumed {
        request = SpawnRequest {
            launch_admission: Some(admission),
            ..spawn_request_for(row, target.clone(), resume_sandbox)
        };
    }
    let linked = saved.linked;
    if let Err(e) = state.acp_supervisor.spawn_inner(request, reservation).await {
        return match restore_previous_agent(&state, &instance, &target, saved).await {
            Ok(true) => {
                let outcome =
                    format!("{target} did not start, so the session is back on {from_agent}.");
                failed_launch_response(&id, &e, outcome)
            }
            Ok(false) => {
                tracing::warn!(target: "acp.switch", session = %id,
                    "previous agent not restored: the session changed during the launch");
                let outcome = format!(
                    "{target} did not start, and the session changed meanwhile. Check which \
                     agent it uses before you retry."
                );
                failed_launch_response(&id, &e, outcome)
            }
            Err(error) if error.is::<crate::session::SessionCommitApplied>() => {
                tracing::warn!(target: "acp.switch", session = %id, error = %e,
                    "the target did not start");
                let outcome = format!(
                    "{target} did not start. The old agent may have been restored, but that \
                     could not be confirmed."
                );
                unconfirmed_write_response(&id, &error, &outcome)
            }
            Err(error) => {
                tracing::error!(target: "acp.switch", session = %id, cause = %e,
                    error = %format_args!("{error:#}"),
                    "failed to restore the previous agent");
                let recovery = if linked {
                    format!(
                        " Switch back to {from_agent} before {target} starts, or that \
                         conversation is lost."
                    )
                } else {
                    String::new()
                };
                super::super::api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "persist_failed",
                    format!(
                        "{target} did not start, and the old agent could not be restored. The \
                         session now uses {target} without its earlier conversation.{recovery}"
                    ),
                )
            }
        };
    }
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
const PROVIDER_DEFAULT_MODEL: &str = "default";

/// Pin the provider default explicitly so a loaded transcript cannot restore
/// a model id that belongs to the previous provider.
async fn persist_provider_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    expected: &crate::session::Instance,
    provider: &str,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
) -> anyhow::Result<crate::server::acp_sandbox::LaunchExclusion> {
    use crate::session::SessionStore;
    let expected = expected.clone();
    let provider = provider.to_owned();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let _lifecycle = store
            .storage()
            .acquire_instance_lifecycle_lock(&expected.id)?;
        store.commit(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == expected.id)
                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_generation == expected.lifecycle_generation
                    && row.title == expected.title
                    && row.agent_provider == expected.agent_provider
                    && row.is_structured()
                    && row.launch_is_finalized()
                    && row.terminal_handoff.is_none(),
                crate::session::LifecycleReservationError::Superseded
            );
            row.ensure_startable()?;
            row.agent_provider = Some(provider.clone());
            row.agent_model = Some(PROVIDER_DEFAULT_MODEL.to_owned());
            Ok(())
        })?;
        Ok(exclusion)
    })
    .await?
}

/// Re-route a structured session to another LLM provider, keeping the
/// transcript: the worker stops between turns and the respawn resumes the
/// stored ACP session.
///
/// The pick is persisted before the respawn, because both the sandbox container
/// reconcile and the spawn request read it from the row. Unlike an agent switch,
/// a failed spawn leaves the pick in place, which is what lets
/// the user see the error and switch back rather than silently landing on the
/// old provider.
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
    let _switch_request = match state.acp_supervisor.begin_switch_request(&id) {
        Ok(request) => request,
        Err(error) => return supervisor_error_response("provider switch failed", &error),
    };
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
    let agent = pick_agent(&state, &instance, instance.agent_name.as_deref()).await;
    // The routing flags are Claude-specific; no other adapter reads them.
    if !matches!(agent.as_str(), "claude" | "claude-code") {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "provider_switch_unsupported",
            format!("provider switching is Claude-only; this session runs {agent}"),
        );
    }
    if instance.agent_provider.as_deref() == Some(provider.as_str()) {
        return super::super::api_error(
            StatusCode::BAD_REQUEST,
            "provider_unchanged",
            format!("session is already pinned to {provider}"),
        );
    }
    // The submission guard keeps new prompts out but does not wait for the
    // running one, and the shutdown below aborts it.
    let control = state.session_service.fold_control_state(&id).await;
    if control.turn_active || control.has_active_background_agent() {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "turn_active",
            "the session is mid-turn; switch providers once it finishes",
        );
    }
    let instance =
        match crate::server::api::sessions::resume_structured_stop(&state, instance).await {
            Ok(instance) => instance,
            Err(response) => return response,
        };
    let (native, exclusion) = match launch_store_for(&state, &instance, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    // `sandbox.required` may have turned on while this waited: keep the running worker.
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }
    if let Err(e) = state
        .acp_supervisor
        .shutdown_and_wait(&id, std::time::Duration::from_secs(5))
        .await
    {
        if matches!(e, SupervisorError::TeardownPending(_)) {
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
    // No provider mutation until the previous runner is proven absent.
    if state.acp_supervisor.worker_state(&id).await != crate::daemon::AcpWorkerState::Absent {
        return super::super::api_error(
            StatusCode::CONFLICT,
            "worker_not_stopped",
            "the previous worker has not finished stopping; retry the switch shortly",
        );
    }

    let model_cleared = instance
        .agent_model
        .as_deref()
        .is_some_and(|model| model != PROVIDER_DEFAULT_MODEL);
    let exclusion =
        match persist_provider_switch(native.clone(), &instance, &provider, exclusion).await {
            Ok(exclusion) => exclusion,
            Err(error) => {
                if is_store_write_failure(&error) {
                    state.acp_supervisor.request_respawn(&id);
                }
                return launch_error_response("persisting the provider switch", &error);
            }
        };
    drop(native);

    let Some(updated) = find_instance(&state, &id).await.filter(|row| {
        row.lifecycle_generation == instance.lifecycle_generation
            && row.source_profile == instance.source_profile
    }) else {
        return session_not_found();
    };
    let (native, exclusion) = match launch_store_for(&state, &updated, exclusion).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let (sandbox_info, exclusion) = match crate::server::acp_sandbox::ensure_container_for_session(
        native.clone(),
        updated.clone(),
        exclusion,
    )
    .await
    {
        Ok(info) => info,
        Err(e) => return launch_error_response("sandbox container ensure", &e),
    };

    let request = SpawnRequest {
        launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
            store: native,
            generation: instance.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        }),
        ..spawn_request_for(&updated, agent, sandbox_info)
    };
    if let Some(resp) = refuse_if_stored_row_shelved(&state, &updated).await {
        return resp;
    }
    let reservation = match state
        .acp_supervisor
        .reserve_spawn(
            &id,
            request.resume_kind(),
            crate::process::worker_registry::ResumeAuthority::Explicit,
        )
        .await
    {
        Ok(reservation) => reservation,
        Err(e) => return supervisor_error_response("spawn failed after provider switch", &e),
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
            &mut std::collections::HashSet::new(),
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
        use crate::session::{Instance, Status, Storage, View};
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let row = |id: &str| {
            let mut row = Instance::new(id, project.path().to_str().unwrap());
            row.id = id.into();
            row.source_profile = "default".into();
            row.view = View::Structured;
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
        assert!(crate::process::worker_registry::load_strict(&target.id)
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
        row.view = View::Structured;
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
            row.view = View::Structured;
            row.status = status;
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

            let resumed = crate::server::api::sessions::resume_structured_stop(&state, stopped)
                .await
                .unwrap_or_else(|response| panic!("resume failed: {}", response.status()));
            assert_eq!(resumed.status, Status::Idle);
            assert!(!resumed.is_idle_dormant());
            let admission = crate::acp::supervisor::LaunchAdmission {
                store: Arc::new(Storage::open_unwatched("default").unwrap()),
                generation: resumed.lifecycle_generation,
                namespace: None,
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
    #[tokio::test]
    #[serial_test::serial]
    async fn late_assigned_frame_preserves_acknowledged_stop_and_selected_store() {
        use crate::acp::protocol::AcpBroadcastFrame;
        use crate::session::{
            ConversationBinding, ConversationProvenance, ExecutionBinding, Instance, Status,
            Storage, View,
        };
        use std::time::Duration;

        for (first_assignment, retire) in
            [(true, true), (false, true), (true, false), (false, false)]
        {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let selected_store = project.path().join("selected-claude-store");
            std::fs::create_dir(&selected_store).unwrap();
            let sid = "11111111-1111-4111-8111-111111111111";
            let binding = ConversationBinding {
                session_id: sid.into(),
                execution: Some(ExecutionBinding {
                    agent: "claude".into(),
                    stores: vec![selected_store.clone()],
                    configuration: Vec::new(),
                    cwd: project.path().to_path_buf(),
                    cwd_filesystem: "host".into(),
                    filesystem: "host".into(),
                    exported_default_store: Some(false),
                }),
                provenance: ConversationProvenance::Observed,
                transcript_path: None,
            };
            let mut row = Instance::new("late assignment", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.view = View::Structured;
            row.status = Status::Running;
            row.lifecycle_generation = 37;
            row.agent_session_id = Some(sid.into());
            row.agent_session_binding = Some(binding.clone());
            row.acp_session_id = (!first_assignment).then(|| sid.to_owned());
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
            let old_epoch = state.acp_supervisor.running_lease(&row.id).unwrap().epoch();
            let (native, ()) = crate::server::session_store::NativeSessionStore::open_for_launch(
                state.clone(),
                &row,
                (),
            )
            .await
            .unwrap();
            state
                .acp_supervisor
                .running_lease(&row.id)
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: native,
                    generation: row.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                }));
            let gate = crate::server::acp_events::pause_assignment_listener_for_test(&row.id, 1);
            let listener =
                tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
            tokio::time::timeout(Duration::from_secs(5), async {
                while state.acp_events_tx.receiver_count() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("listener subscribed");
            let event = crate::acp::Event::AcpSessionAssigned {
                acp_session_id: sid.into(),
            };
            state.acp_event_store.record(&row.id, 1, &event).unwrap();
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    session_id: row.id.clone(),
                    seq: 1,
                    event: Arc::new(event),
                    worker_generation: Some(old_epoch),
                    sidebar_status: Some(Status::Idle),
                    recorded_at: None,
                })
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), gate.arrived)
                .await
                .expect("original tagged assignment reached listener")
                .unwrap();
            assert!(
                state
                    .acp_supervisor
                    .is_current_worker_generation(&row.id, old_epoch)
                    .await
            );

            // The refusal's body is fixed text; only the log names the retirement error.
            let (_logs_guard, logs) = crate::server::test_helpers::capture_logs();
            let _diag = crate::test_diag::on_panic("late assignment after a stop", move || {
                format!(
                    "first_assignment={first_assignment} retire={retire}\n{}",
                    String::from_utf8_lossy(&logs.lock().unwrap())
                )
            });

            let storage = Storage::open_unwatched("default").unwrap();
            let expected_status = if retire {
                let stopped = shutdown_acp(
                    State(state.clone()),
                    Path(row.id.clone()),
                    axum::extract::Query(Default::default()),
                )
                .await
                .into_response();
                assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
                let exit = tokio::time::timeout(Duration::from_secs(5), runner.wait())
                    .await
                    .expect("original runner retired")
                    .unwrap();
                assert!(!exit.success());
                assert!(!state.acp_supervisor.is_owned(&row.id).await);
                assert!(crate::process::worker_registry::load(&row.id)
                    .unwrap()
                    .is_none());
                Status::Stopped
            } else {
                // Idle retirement persists its marker before claiming the still-current lease.
                {
                    let _lifecycle = storage.acquire_instance_lifecycle_lock(&row.id).unwrap();
                    storage
                        .update(|rows, _| {
                            rows.iter_mut()
                                .find(|instance| instance.id == row.id)
                                .unwrap()
                                .mark_idle_dormant();
                            Ok(())
                        })
                        .unwrap();
                }
                state
                    .instances
                    .write()
                    .await
                    .iter_mut()
                    .find(|instance| instance.id == row.id)
                    .unwrap()
                    .mark_idle_dormant();
                assert!(
                    state
                        .acp_supervisor
                        .is_current_worker_generation(&row.id, old_epoch)
                        .await
                );
                assert!(runner.try_wait().unwrap().is_none());
                Status::Running
            };
            let committed = storage.load().unwrap().remove(0);
            assert_eq!(committed.status, expected_status);
            assert!(committed.is_idle_dormant());
            assert!(committed.lifecycle_reservation.is_none());
            let stop_generation = committed.lifecycle_generation;
            assert_eq!(committed.agent_session_id.as_deref(), Some(sid));
            assert_eq!(committed.agent_session_binding.as_ref(), Some(&binding));
            {
                let rows = state.instances.read().await;
                let cached_stop = rows.iter().find(|instance| instance.id == row.id).unwrap();
                assert_eq!(cached_stop.status, expected_status);
                assert!(cached_stop.is_idle_dormant());
                assert_eq!(cached_stop.lifecycle_generation, stop_generation);
            }

            gate.release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), gate.applied)
                .await
                .expect("assignment application and persistence finished")
                .unwrap();
            listener.abort();
            let _ = listener.await;
            let cached = state
                .instances
                .read()
                .await
                .iter()
                .find(|instance| instance.id == row.id)
                .unwrap()
                .clone();
            let durable = storage.load().unwrap().remove(0);
            for (source, retained) in [("cache", &cached), ("disk", &durable)] {
                assert_eq!(retained.status, expected_status,
                    "{source}, first_assignment={first_assignment}, retired={retire}: observed SID is not wake authority");
                assert!(retained.is_idle_dormant(),
                    "{source}, first_assignment={first_assignment}, retired={retire}: assignment consumed Stop/dormancy");
                assert_eq!(retained.lifecycle_generation, stop_generation);
                assert_eq!(retained.acp_session_id.as_deref(), Some(sid));
                assert_eq!(retained.agent_session_id.as_deref(), Some(sid));
                assert_eq!(retained.agent_session_binding.as_ref(), Some(&binding));
                assert_eq!(
                    retained
                        .agent_session_binding
                        .as_ref()
                        .unwrap()
                        .execution
                        .as_ref()
                        .unwrap()
                        .exported_default_store,
                    Some(false)
                );
            }

            let resumed =
                match crate::server::api::sessions::resume_structured_stop(&state, cached).await {
                    Ok(resumed) => resumed,
                    Err(response) => {
                        let status = response.status();
                        let body = axum::body::to_bytes(response.into_body(), 4096)
                            .await
                            .unwrap();
                        panic!(
                            "manual resume failed: {status} {}",
                            String::from_utf8_lossy(&body)
                        );
                    }
                };
            assert_eq!(resumed.status, Status::Idle);
            assert!(!resumed.is_idle_dormant());
            if !retire {
                let exit = tokio::time::timeout(Duration::from_secs(5), runner.wait())
                    .await
                    .expect("explicit resume retired the dormant original")
                    .unwrap();
                assert!(!exit.success());
            }
            assert!(resumed.lifecycle_generation > stop_generation);
            let reservation = state
                .acp_supervisor
                .reserve_spawn(
                    &row.id,
                    crate::acp::supervisor::ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
                .unwrap();
            assert_ne!(reservation.lease().epoch(), old_epoch);
            assert!(!state
                .acp_supervisor
                .test_cancel_requested(reservation.lease()));
            let mut child = crate::acp::supervisor::with_durable_launch(
                Some(crate::acp::supervisor::LaunchAdmission {
                    store: Arc::new(Storage::open_unwatched("default").unwrap()),
                    generation: resumed.lifecycle_generation,
                    namespace: None,
                }),
                row.id.clone(),
                || {
                    std::process::Command::new("true")
                        .spawn()
                        .map_err(|error| crate::acp::acp_client::AcpError::Spawn(error.to_string()))
                },
            )
            .await
            .expect("explicit resume passes the actual native birth gate");
            assert!(child.wait().unwrap().success());
            let after_resume = storage.load().unwrap().remove(0);
            assert_eq!(after_resume.agent_session_id.as_deref(), Some(sid));
            assert_eq!(after_resume.agent_session_binding.as_ref(), Some(&binding));
            drop(reservation);
            assert_eq!(
                state.acp_supervisor.worker_state(&row.id).await,
                crate::daemon::AcpWorkerState::Absent,
                "dropping an unpublished construction abandons its lease; no worker needs shutdown"
            );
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
            row.view = View::Structured;
            row.status = Status::Running;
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
                store: Arc::new(Storage::open_unwatched("default").unwrap()),
                generation: old_generation,
                namespace: None,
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
    async fn explicit_resume_cannot_consume_a_newer_native_stop() {
        use crate::session::{Instance, Status, Storage, View};
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("newer stop", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.view = View::Structured;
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
        let response = crate::server::api::sessions::resume_structured_stop(&state, observed)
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
        let response = crate::server::api::sessions::resume_structured_stop(&state, newer)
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
        state.instances.write().await[0].view = crate::session::View::Structured;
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
    async fn restart_returns_purge_conflict_at_claim_and_replacement_admission() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row =
            crate::session::Instance::new("restart during purge", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.agent_name = Some("claude".into());
        let id = row.id.clone();
        let state = durable_stop_state(row).await;
        let request = || SpawnAcpRequest {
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
        row.view = View::Structured;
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
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance = crate::session::Instance::new("restart", "/tmp/aoe-restart-api");
        instance.view = crate::session::View::Structured;
        instance.source_profile = "default".into();
        let id = instance.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );

        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let launcher: crate::acp::supervisor::Launcher = {
            let calls = Arc::clone(&calls);
            Arc::new(move |config, _session_id| {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                let started = started_tx.clone();
                Box::pin(async move {
                    let lease = config
                        .launch_lease
                        .expect("supervisor retains launch lease");
                    started.send(call).expect("test receiver remains open");
                    lease.cancellation().cancelled().await;
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "launch cancelled before runner birth".into(),
                    ))
                })
            })
        };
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
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), started_rx.recv())
                .await
                .expect("initial spawn reaches its blocked launcher"),
            Some(0)
        );

        let restarting = {
            let state = Arc::clone(&state);
            let id = id.clone();
            tokio::spawn(async move {
                restart_acp(
                    State(state),
                    Path(id),
                    Ok(Json(SpawnAcpRequest {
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
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), started_rx.recv())
                .await
                .expect("restart cancels the first launch and starts its replacement"),
            Some(1)
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), first)
            .await
            .expect("the cancelled spawn request releases its guards")
            .expect("initial spawn handler panicked");

        let duplicate = restart_acp(
            State(Arc::clone(&state)),
            Path(id.clone()),
            Ok(Json(SpawnAcpRequest {
                agent: None,
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
            })),
        )
        .await
        .into_response();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);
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
        instance.view = crate::session::View::Structured;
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
            instance.view = crate::session::View::Structured;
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
                    agent: Some(agent.into()),
                    model: None,
                    additional_dirs: Vec::new(),
                    provider_env: Vec::new(),
                })),
            )
            .await
            .into_response();
            assert_eq!(response.status(), expected, "agent={agent}");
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
        instance.view = crate::session::View::Structured;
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
        // A submission in flight, which restart waits for before it stops the worker.
        let submission = state
            .session_service
            .prompt_submission_for_session(&id)
            .await;
        let restarting = {
            let (state, id) = (Arc::clone(&state), id.clone());
            let request = SpawnAcpRequest {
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
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !state.acp_supervisor.stop_in_flight(&id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "restart passed its first check"
            );
            tokio::task::yield_now().await;
        }
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        drop(submission);

        let response = tokio::time::timeout(std::time::Duration::from_secs(10), restarting)
            .await
            .expect("restart finishes")
            .expect("restart task panicked");
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "sandbox_required"
        );
        let worker = state.acp_supervisor.worker_state(&id).await;
        assert_eq!(worker, crate::daemon::AcpWorkerState::Running);
        state.acp_supervisor.test_flush_worker_commands(&id).await;
        assert!(
            commands.lock().unwrap().is_empty(),
            "no shutdown reached the worker"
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
            instance.view = crate::session::View::Structured;
            instance.agent_name = Some("claude".into());
            instance.source_profile = "default".into();
            let id = instance.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![instance.clone()],
            );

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
                vec![instance],
                launcher,
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            state
                .acp_supervisor
                .test_insert_unassigned_worker(&id)
                .await;
            let old_lease = state
                .acp_supervisor
                .test_current_lease(&id)
                .expect("worker installed");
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
            if matches!(
                case.replacement,
                Replacement::ForceStopped | Replacement::UserStopped
            ) {
                tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
                    .await
                    .expect("the replacement launch starts")
                    .expect("launcher alive");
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
                Vec::new()
            } else {
                seen_rx
                    .recv()
                    .await
                    .unwrap_or_else(|| panic!("{}: replacement launched", case.name))
            };
            assert_eq!(delivered, case.delivered, "{}", case.name);
            let stopped: Vec<String> = state
                .acp_event_store
                .replay_from(&id, 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    crate::acp::Event::Stopped { reason, .. } => Some(reason),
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
    async fn restart_survives_request_cancellation_after_worker_retirement() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance =
            crate::session::Instance::new("restart-disconnect", "/tmp/aoe-restart-disconnect");
        instance.view = crate::session::View::Structured;
        instance.agent_name = Some("claude".into());
        instance.source_profile = "default".into();
        let id = instance.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![instance],
            crate::server::test_support::succeeding_launcher(),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.test_insert_worker(&id).await;
        let lock = state.instance_lock(&id).await;
        let guard = lock.lock().await;
        let request = {
            let state = Arc::clone(&state);
            let id = id.clone();
            tokio::spawn(async move {
                restart_acp(
                    State(state),
                    Path(id),
                    Ok(Json(SpawnAcpRequest {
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
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while state.acp_supervisor.worker_state(&id).await
                != crate::daemon::AcpWorkerState::Absent
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("old worker retires");
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while state.acp_supervisor.worker_state(&id).await
                != crate::daemon::AcpWorkerState::Running
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replacement runs after request cancellation");
        assert_eq!(
            shutdown_acp(
                State(Arc::clone(&state)),
                Path(id),
                axum::extract::Query(Default::default())
            )
            .await
            .into_response()
            .status(),
            StatusCode::NO_CONTENT
        );
    }

    /// Both stores get the switch, and nothing adapter-specific survives it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_persists_its_model_to_both_stores() {
        use crate::session::test_support::isolate_app_dir;
        let profile = "default";

        // (requested model, yolo, what both stores must hold afterwards)
        for (requested, yolo, expected) in [
            (Some("gpt-5.6-sol"), false, Some("gpt-5.6-sol")),
            (None, true, None),
        ] {
            let _tmp = isolate_app_dir();
            let mut inst = crate::session::Instance::new("claude", "/tmp/aoe-switch-model");
            inst.view = crate::session::View::Structured;
            inst.source_profile = profile.into();
            inst.agent_name = Some("claude".to_string());
            inst.agent_model = Some("claude-fable-5-1".to_string());
            inst.acp_effort = Some("high".to_string());
            inst.acp_mode_id = Some("plan".to_string());
            inst.yolo_mode = yolo;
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
            let _exclusion =
                persist_agent_switch(native, &id, "claude", "codex", requested, exclusion)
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
            // yolo keeps the explicit mode, else the new agent's bypass mode wins
            let kept = yolo.then(|| "plan".to_string());
            assert_eq!(stored.acp_mode_id, kept);
            assert!(stored.terminal_rebind_pending);

            let memory = state.instances.read().await;
            let live = memory.iter().find(|i| i.id == id).expect("instance");
            assert_eq!(live.agent_model.as_deref(), expected);
            assert_eq!(live.agent_name.as_deref(), Some("codex"));
        }
    }

    /// A `claude` session on conversation `acp-old`, stored and served with `launcher`.
    async fn switch_fixture(
        launcher: crate::acp::supervisor::Launcher,
    ) -> (tempfile::TempDir, Arc<AppState>, String) {
        use crate::server::test_support as support;
        let project = tempfile::tempdir().unwrap();
        let mut inst = crate::session::Instance::new("claude", project.path().to_str().unwrap());
        inst.view = crate::session::View::Structured;
        inst.source_profile = "default".to_string();
        inst.agent_name = Some("claude".to_string());
        inst.acp_session_id = Some("acp-old".to_string());
        let id = inst.id.clone();
        support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = support::build_test_app_state_with_launcher(vec![inst], launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        (project, state, id)
    }

    /// The overwritten conversation outlives a Daemon that dies mid-launch, and a
    /// switch back to its agent resumes it without clearing the journal.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_switch_back_resumes_the_conversation_an_unfinished_switch_overwrote() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, entered, _release) = held_launcher();
        let (_project, old_daemon, id) = switch_fixture(launcher).await;
        let _switching = tokio::spawn(switch_to_codex(old_daemon, id.clone()));
        within("the target launches", entered.notified()).await;
        let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
        let saved = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(saved["agent_switch_undo"]["acp_session_id"], "acp-old");

        // A row that never named its agent: the link then holds no `agent_name`.
        let mut rows = rows;
        rows[0].agent_switch_undo.as_mut().unwrap().agent_name = None;
        // An import that never established: the link still asks for a history replay.
        rows[0].agent_switch_undo.as_mut().unwrap().import_pending = Some(true);
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());

        // A new Daemon: one failed switch back, which keeps the link, then one that launches.
        let resumed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = resumed.clone();
        let (succeed, senders) = crate::server::test_support::succeeding_launcher_with_senders();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, id| {
            let mut seen = seen.lock().unwrap();
            // The saved row is what a boot after a Daemon stop would launch from.
            let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
            seen.push((config.stored_acp_session_id.clone(), rows[0].import_pending));
            if seen.len() == 1 {
                Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
            } else {
                succeed(config, id)
            }
        });
        let state = crate::server::test_support::build_test_app_state_with_launcher(rows, launcher);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.publish_agent_switched(
            &id,
            "claude".into(),
            "codex".into(),
            "earlier-history".into(),
        );
        for expected in [pick("codex", None), pick("claude", Some("acp-old"))] {
            switch_agent(state.clone(), id.clone(), "claude").await;
            assert_eq!(stored_pick(), expected);
            let journal = format!("{:?}", state.acp_event_store.replay_from(&id, 0));
            assert!(journal.contains("earlier-history"), "journal cleared");
        }
        assert_eq!(
            *resumed.lock().unwrap(),
            vec![(Some("acp-old".to_string()), None); 2]
        );
        let link = || {
            let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
            assert!(!rows[0].terminal_rebind_pending);
            rows[0].agent_switch_undo.clone()
        };
        // The launch returns before session/new: only an established session drops the link.
        assert!(link().is_some(), "after spawn");
        let listener = tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
        let sender = senders.lock().unwrap()[0].clone();
        let acp_session_id = "acp-old".into();
        let assigned = crate::acp::Event::AcpSessionAssigned { acp_session_id };
        sender.send(assigned).await.unwrap();
        within("the established session drops the link", async {
            while link().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        listener.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_links_the_running_owner_after_configuration_changes() {
        use crate::server::test_support as support;
        for (selector, fails) in [
            ("[session.agent_detect_as]\nhelper", false),
            ("[acp]\ndefault_agent", false),
            ("[acp]\ndefault_agent", true),
        ] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let config = crate::session::get_app_dir().unwrap().join("config.toml");
            std::fs::write(&config, format!("{selector} = \"claude\"\n")).unwrap();
            let project = tempfile::tempdir().unwrap();
            let mut row = crate::session::Instance::new("helper", project.path().to_str().unwrap());
            row.tool = "helper".into();
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("acp-old".into());
            let id = row.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
            let (succeed, _senders) = support::succeeding_launcher_with_senders();
            let loads = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = loads.clone();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, id| {
                let mut seen = seen.lock().unwrap();
                seen.push(config.stored_acp_session_id.clone());
                // The second launch is the switch target.
                if fails && seen.len() == 2 {
                    Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
                } else {
                    succeed(config, id)
                }
            });
            let state = support::build_test_app_state_with_launcher(vec![row], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            let request = serde_json::from_value(serde_json::json!({})).unwrap();
            let response = spawn_acp(State(state.clone()), Path(id.clone()), Ok(Json(request)))
                .await
                .into_response();
            assert!(response.status().is_success());
            assert_eq!(
                state.acp_supervisor.worker_agent_key(&id).await.as_deref(),
                Some("claude")
            );
            assert_eq!(stored_pick().0, None);

            std::fs::write(&config, format!("{selector} = \"codex\"\n")).unwrap();
            let response = switch_to_codex(state.clone(), id.clone()).await;
            assert_eq!(response.status().is_success(), !fails);
            if fails {
                assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
                continue;
            }
            let rows = support::load_instances_from_disk_for_test("default");
            assert_eq!(rows[0].agent_switch_undo.as_ref().unwrap().agent, "claude");
            let response = switch_agent(state.clone(), id.clone(), "claude").await;
            assert!(response.status().is_success());
            assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
            assert_eq!(
                loads.lock().unwrap().last().unwrap().as_deref(),
                Some("acp-old")
            );
            state
                .acp_supervisor
                .shutdown_and_wait(&id, std::time::Duration::from_secs(5))
                .await
                .unwrap();
        }
    }

    /// A launch refused by the switch fence must not consume a Stop first.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_session_stays_stopped_while_an_agent_switch_refuses_launches() {
        use crate::session::Status;
        // With the target's lease held the row is not Stopped, and the refusal must still
        // name the switch rather than the running worker.
        // A prompt waits only when a lease is held; a refused one writes nothing.
        for (status, target_running) in [
            (Status::Stopped, false),
            (Status::Idle, false),
            (Status::Idle, true),
        ] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let launcher = crate::server::test_support::succeeding_launcher();
            let (_project, state, id) = switch_fixture(launcher).await;
            for row in state.instances.write().await.iter_mut() {
                row.status = status;
                row.snooze(60);
            }
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                state.instances.read().await.clone(),
            );
            if target_running {
                state.acp_supervisor.test_insert_worker(&id).await;
            }
            let claim = state
                .acp_supervisor
                .begin_agent_switch_request(&id)
                .unwrap();
            claim.refuse_other_launches();

            let request = serde_json::from_value(serde_json::json!({})).unwrap();
            let response = spawn_acp(State(state.clone()), Path(id.clone()), Ok(Json(request)))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let expected = crate::daemon::SWITCH_IN_PROGRESS_MESSAGE;
            assert_eq!(message_of(response).await, expected);
            use crate::server::session_service::PromptTouch;
            let woke = state
                .session_service
                .touch_and_wake_on_prompt(&id, false)
                .await;
            let refused = matches!(woke, PromptTouch::WorkerNotReady);
            assert_eq!(refused, !target_running);
            let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
            assert_eq!(rows[0].status, status);
            assert_eq!(rows[0].is_snoozed(), refused);
        }
    }

    async fn switch_to_codex(state: Arc<AppState>, id: String) -> Response {
        switch_agent(state, id, "codex").await
    }

    async fn switch_agent(state: Arc<AppState>, id: String, target: &str) -> Response {
        let request = crate::acp::protocol::SwitchAgentRequest {
            target: target.to_string(),
            model: None,
            reason: None,
        };
        switch_acp_agent(State(state), Path(id), Ok(Json(request)))
            .await
            .into_response()
    }

    fn stored_pick() -> (Option<String>, Option<String>) {
        let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
        (rows[0].agent_name.clone(), rows[0].acp_session_id.clone())
    }

    fn pick(agent: &str, session: Option<&str>) -> (Option<String>, Option<String>) {
        (Some(agent.to_string()), session.map(str::to_string))
    }

    /// The target's row is saved before it launches, so the id it reports is never
    /// erased, and a failed launch puts the old agent and conversation back.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_saves_the_target_before_launch_and_restores_on_failure() {
        for launch_fails in [false, true] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let seen = Arc::new(std::sync::Mutex::new(None));
            let launched = seen.clone();
            let (succeed, senders) =
                crate::server::test_support::succeeding_launcher_with_senders();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, id| {
                *launched.lock().unwrap() = Some(stored_pick());
                if launch_fails {
                    Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
                } else {
                    succeed(config, id)
                }
            });
            let (_project, state, id) = switch_fixture(launcher).await;
            let listener =
                tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
            let resp = switch_to_codex(state.clone(), id).await;

            assert_eq!(resp.status().is_success(), !launch_fails);
            let target = pick("codex", None);
            assert_eq!(*seen.lock().unwrap(), Some(target.clone()), "at launch");
            if !launch_fails {
                let sender = senders.lock().unwrap()[0].clone();
                let assigned = crate::acp::Event::AcpSessionAssigned {
                    acp_session_id: "acp-new".into(),
                };
                sender.send(assigned).await.unwrap();
                within("the listener stores the new id", async {
                    while stored_pick().1.is_none() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await;
            }
            let after = if launch_fails {
                pick("claude", Some("acp-old"))
            } else {
                pick("codex", Some("acp-new"))
            };
            assert_eq!(stored_pick(), after);
            listener.abort();
        }
    }

    /// A launcher that signals `entered`, then fails once `release` is notified.
    fn held_launcher() -> (
        crate::acp::supervisor::Launcher,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (launching, held) = (entered.clone(), release.clone());
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_config, _id| {
            let (launching, held) = (launching.clone(), held.clone());
            Box::pin(async move {
                launching.notify_one();
                held.notified().await;
                Err(crate::acp::acp_client::AcpError::Spawn("no".into()))
            })
        });
        (launcher, entered, release)
    }

    /// A peer's pin takes a native id while the switch holds the row; the rollback must not
    /// give it back to this Session too. An id both held before the switch stays.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_switch_does_not_restore_a_native_id_another_session_took() {
        use crate::server::test_support as support;
        use crate::session::{AgentSwitchUndo, ConversationBinding, ConversationProvenance};
        use crate::session::{ExecutionBinding, Instance, ResumeIntent, Storage};
        let sid = "11111111-2222-4333-8444-555555555555";
        let pinned = |intent: &ResumeIntent| match intent {
            ResumeIntent::Use(sid) => Some(sid.clone()),
            _ => None,
        };
        // Live id, pin, linked id, linked pin.
        let native = |row: &Instance| {
            let link = row.agent_switch_undo.as_deref();
            [
                row.agent_session_id.clone(),
                pinned(&row.resume_intent),
                link.and_then(|link| link.agent_session_id.clone()),
                link.and_then(|link| pinned(&link.resume_intent)),
            ]
        };
        // The id is on the row, or only in the link an earlier switch left, which this
        // switch keeps in memory alone.
        for (in_older_link, peer_held, taken) in [
            (false, false, true),
            (true, false, true),
            (false, true, false),
            (false, true, true),
        ] {
            let case = format!("older={in_older_link} peer_held={peer_held} taken={taken}");
            let _tmp = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let path = project.path().to_str().unwrap();
            let mut binding = ConversationBinding::unknown(sid);
            binding.provenance = ConversationProvenance::Asserted;
            binding.execution = Some(ExecutionBinding {
                agent: "claude".into(),
                stores: vec![project.path().join("store")],
                configuration: Vec::new(),
                cwd: project.path().into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            });
            let mut row = Instance::new("claude", path);
            row.view = crate::session::View::Structured;
            row.source_profile = "default".into();
            row.acp_session_id = Some("acp-old".into());
            row.set_agent_conversation(Some(sid.into()), Some(binding.clone()), None);
            row.resume_intent = ResumeIntent::Use(sid.into());
            if in_older_link {
                let link = AgentSwitchUndo::capture(&row, "pi");
                row.agent_switch_undo = Some(Box::new(link));
                row.set_agent_conversation(None, None, None);
                row.resume_intent = ResumeIntent::Default;
            }
            let mut peer = Instance::new("peer", path);
            peer.source_profile = "default".into();
            if peer_held {
                peer.set_agent_conversation(Some(sid.into()), Some(binding.clone()), None);
            }
            let id = row.id.clone();
            let rows = vec![row, peer];
            support::seed_instances_on_disk_for_test("default", rows.clone());
            let (launcher, entered, release) = held_launcher();
            let state = support::build_test_app_state_with_launcher(rows, launcher);
            support::refresh_canonical_metadata_for_test(&state).await;

            let switching = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
            within("the target launches", entered.notified()).await;
            if taken {
                // What a consumed pin writes: the old owner loses the id and its link's pin.
                let transfer = Storage::new_unwatched("default")
                    .unwrap()
                    .update(|rows, _| {
                        rows[0].set_agent_conversation(None, None, None);
                        if let Some(link) = rows[0].agent_switch_undo.as_mut() {
                            link.forget_native(sid);
                        }
                        rows[1].set_agent_conversation(Some(sid.into()), Some(binding), None);
                        Ok(())
                    });
                transfer.unwrap();
            }
            release.notify_one();
            let response = within("the switch answers", switching).await.unwrap();
            assert!(!response.status().is_success(), "{case}");

            let rows = support::load_instances_from_disk_for_test("default");
            let row = rows.iter().find(|row| row.id == id).unwrap();
            // An unfinished switch's link is put back as it was; the live row had none.
            let kept = (!taken).then(|| sid.to_string());
            let expected = if in_older_link {
                [None, None, kept.clone(), kept]
            } else {
                [kept.clone(), kept, None, None]
            };
            assert_eq!(native(row), expected, "{case}");
            assert_eq!(row.acp_session_id.as_deref(), Some("acp-old"), "{case}");
        }
    }

    /// A custom ACP tool names its own agent only through its override, so a rollback records it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_switch_names_a_custom_tools_own_agent() {
        use crate::server::test_support as support;
        let _tmp = crate::session::test_support::isolate_app_dir();
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::write(config, "[session.agent_acp_cmd]\nhelper = \"helper-acp\"\n").unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut row = crate::session::Instance::new("helper", project.path().to_str().unwrap());
        row.tool = "helper".into();
        row.view = crate::session::View::Structured;
        row.source_profile = "default".into();
        row.acp_session_id = Some("acp-old".into());
        let id = row.id.clone();
        support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let launcher: crate::acp::supervisor::Launcher = Arc::new(|_config, _id| {
            Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
        });
        let state = support::build_test_app_state_with_launcher(vec![row], launcher);
        support::refresh_canonical_metadata_for_test(&state).await;

        let response = switch_to_codex(state.clone(), id).await;

        assert!(!response.status().is_success());
        assert_eq!(stored_pick(), pick("helper", Some("acp-old")));
    }

    async fn message_of(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("a JSON refusal");
        body["message"].as_str().expect("a message").to_string()
    }

    async fn within<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), future)
            .await
            .expect(what)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_cancelled_agent_switch_request_still_restores_after_a_failed_launch() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, entered, release) = held_launcher();
        let (_project, state, id) = switch_fixture(launcher).await;
        let request = tokio::spawn(switch_to_codex(state.clone(), id));
        within("target launch starts", entered.notified()).await;
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        release.notify_one();
        within("switch work finishes", state.runtime.work.drain()).await;

        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
    }

    /// The restore opens the launch profile, so nothing may take the row out of it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_row_cannot_change_profile_while_its_agent_switch_launches() {
        use crate::daemon::{ApiErrorCode, GroupLocation, MoveGroupBody};
        let mut answers = Vec::new();
        for mover in ["group move", "session move", "profile rename"] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let (launcher, entered, release) = held_launcher();
            let (_project, state, id) = switch_fixture(launcher).await;
            let mut rows = state.instances.read().await.clone();
            rows[0].group_path = "team".into();
            state.instances.write().await.clone_from(&rows);
            crate::server::test_support::seed_instances_on_disk_for_test("default", rows);
            crate::server::test_support::seed_instances_on_disk_for_test("other", vec![]);
            // Without it a profile rename fails before it moves anything.
            let app_dir = crate::session::get_app_dir().unwrap();
            crate::session::purge_owners::initialize(&app_dir).unwrap();
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let switch = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
            within("target launch starts", entered.notified()).await;

            let at = |profile: &str| GroupLocation {
                profile: profile.into(),
                path: "team".into(),
            };
            let moved = match mover {
                "group move" => {
                    let body = MoveGroupBody {
                        source: at("default"),
                        target: at("other"),
                        expected_session_ids: None,
                    };
                    crate::server::api::move_group(State(state), Ok(Json(body))).await
                }
                "session move" => {
                    let body = serde_json::from_value(serde_json::json!({"profile": "other"}));
                    crate::server::api::rename_session(
                        State(state),
                        Path(id),
                        Default::default(),
                        Ok(Json(body.unwrap())),
                    )
                    .await
                    .into_response()
                }
                _ => {
                    let body = crate::daemon::RenameProfileBody {
                        new_name: "moved".into(),
                    };
                    crate::server::api::rename_profile(
                        State(state),
                        Path("default".into()),
                        Ok(Json(body)),
                    )
                    .await
                    .into_response()
                }
            };
            let status = moved.status();
            let code = ApiErrorCode::from_headers(status, moved.headers(), false);
            answers.push((mover, code));
            release.notify_one();
            within("switch returns", switch).await.unwrap();
            if code == Some(ApiErrorCode::SwitchInProgress) {
                assert_eq!(stored_pick(), pick("claude", Some("acp-old")), "{mover}");
            }
        }
        let refused = Some(ApiErrorCode::SwitchInProgress);
        assert_eq!(
            answers,
            [
                ("group move", refused),
                ("session move", refused),
                ("profile rename", refused)
            ]
        );
    }

    /// A Daemon death mid-launch must not fork the old agent's session on the target.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pending_fork_stays_off_the_switch_target() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, entered, release) = held_launcher();
        let (_project, state, id) = switch_fixture(launcher).await;
        let mut rows = state.instances.read().await.clone();
        rows[0].acp_session_id = None;
        rows[0].fork_pending = Some("parent".into());
        state.instances.write().await.clone_from(&rows);
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let stored =
            || crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);

        let switch = tokio::spawn(switch_to_codex(state.clone(), id));
        within("target launch starts", entered.notified()).await;
        let row = stored();
        assert_eq!(row.fork_pending, None);
        let link = row.agent_switch_undo.as_ref().expect("saved link");
        assert_eq!(link.fork_pending.as_deref(), Some("parent"));
        let boot = super::super::spawn_request_for(&row, "codex".into(), None);
        assert_eq!(boot.fork_from, None);
        release.notify_one();
        within("switch returns", switch).await.unwrap();

        assert_eq!(stored().fork_pending.as_deref(), Some("parent"));
    }

    /// A boot between the commit and the first launch builds the target from the stored row,
    /// which must not carry the outgoing conversation or its Claude store.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_switch_target_boots_without_the_outgoing_native_conversation() {
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, entered, release) = held_launcher();
        let (project, state, id) = switch_fixture(launcher).await;
        let mut rows = state.instances.read().await.clone();
        rows[0].agent_name = Some("codex".into());
        rows[0].agent_session_id = Some("native".into());
        rows[0].agent_session_binding = Some(ConversationBinding {
            session_id: "native".into(),
            execution: Some(ExecutionBinding {
                agent: "claude".into(),
                stores: vec![project.path().join("other-store")],
                configuration: Vec::new(),
                cwd: project.path().to_path_buf(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: ConversationProvenance::Observed,
            transcript_path: None,
        });
        assert!(rows[0].selected_claude_store_pin().is_some());
        state.instances.write().await.clone_from(&rows);
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let stored =
            || crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);

        let switch = tokio::spawn(switch_agent(state.clone(), id, "claude"));
        within("target launch starts", entered.notified()).await;
        let row = stored();
        let boot = super::super::spawn_request_for(&row, "claude".into(), None);
        assert!(boot.claude_store_pin.is_none());
        // What the reconciler derives `prior_conversation` from.
        assert_eq!((row.agent_session_id, row.pi_session_path), (None, None));
        release.notify_one();
        within("switch returns", switch).await.unwrap();

        assert!(stored().selected_claude_store_pin().is_some());
    }

    /// A pick made during the launch would be lost by the restore, so it is refused.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_selector_pick_is_refused_while_an_agent_switch_launches() {
        use crate::daemon::ApiErrorCode;
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, entered, release) = held_launcher();
        let (_project, state, id) = switch_fixture(launcher).await;
        let mut rows = state.instances.read().await.clone();
        rows[0].agent_model = Some("old-model".into());
        rows[0].acp_mode_id = Some("plan".into());
        state.instances.write().await.clone_from(&rows);
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let picks = || {
            let row =
                crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);
            (row.agent_model, row.acp_mode_id)
        };

        let switch = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
        within("target launch starts", entered.notified()).await;
        let saved = picks();
        let body = serde_json::json!({"config_id": "model", "value": "new-model"});
        let option = super::super::acp_set_config_option(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(serde_json::from_value(body).unwrap())),
        )
        .await
        .into_response();
        let body = serde_json::json!({"mode_id": "default"});
        let mode = super::super::acp_set_mode(
            State(state),
            Path(id),
            Ok(Json(serde_json::from_value(body).unwrap())),
        )
        .await
        .into_response();
        for refused in [option, mode] {
            let code = ApiErrorCode::from_headers(refused.status(), refused.headers(), false);
            assert_eq!(
                code,
                Some(ApiErrorCode::SwitchInProgress),
                "{}",
                refused.status()
            );
        }
        assert_eq!(picks(), saved);
        release.notify_one();
        within("switch returns", switch).await.unwrap();

        assert_eq!(picks(), (Some("old-model".into()), Some("plan".into())));
    }

    /// A stop advances the lifecycle generation, which must not block the restore.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_during_the_target_launch_still_restores_after_it_fails() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, entered, release) = held_launcher();
        let (_project, state, id) = switch_fixture(launcher).await;
        let generation = || {
            crate::server::test_support::load_instances_from_disk_for_test("default")[0]
                .lifecycle_generation
        };
        let before = generation();
        let switch = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
        within("target launch starts", entered.notified()).await;
        let stop = tokio::spawn({
            let state = state.clone();
            async move {
                shutdown_acp(
                    State(state),
                    Path(id),
                    axum::extract::Query(Default::default()),
                )
                .await
                .into_response()
            }
        });
        within("stop commits", async {
            while generation() == before {
                tokio::task::yield_now().await;
            }
        })
        .await;
        release.notify_one();
        within("stop returns", stop).await.unwrap();
        within("switch returns", switch).await.unwrap();

        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
    }

    /// The restore would drop a resume target chosen during the launch, so it is refused.
    /// What the launch itself writes is restored.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_switch_back_refuses_a_resume_target_and_drops_launch_writes() {
        use crate::daemon::{ApiErrorCode, SetSessionIdBody};
        use crate::session::{ConversationBinding, ResumeIntent, Storage};
        let _tmp = crate::session::test_support::isolate_app_dir();
        // The handler resolves the native program before it links the conversation.
        let _claude = crate::session::test_support::install_login_shell_path_command(
            _tmp.path(),
            "claude",
            "#!/bin/sh\nexit 0\n",
        );
        let (launcher, entered, release) = held_launcher();
        let (_project, state, id) = switch_fixture(launcher).await;
        let store = _tmp.path().join("store");
        let cwd = _project.path().canonicalize().unwrap();
        let transcripts =
            store
                .join("projects")
                .join(crate::session::capture::encode_claude_project_path(
                    cwd.to_str().unwrap(),
                ));
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(transcripts.join("codex-old.jsonl"), "{}\n").unwrap();
        let mut rows = state.instances.read().await.clone();
        rows[0].agent_switch_undo = Some(Box::new(AgentSwitchUndo {
            agent: "codex".into(),
            acp_session_id: Some("codex-old".into()),
            ..Default::default()
        }));
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows);

        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;

        let switch = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
        within("target launch starts", entered.notified()).await;
        let storage = Storage::open_unwatched("default").unwrap();
        let row =
            crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(crate::daemon::RUNTIME_EPOCH_HEADER, "test".parse().unwrap());
        let response = crate::server::api::set_resume_target(
            State(state),
            Path(id),
            headers,
            Some(axum::Extension(
                crate::server::principal::Principal::LocalPeer { uid: 0 },
            )),
            None,
            None,
            Json(SetSessionIdBody {
                expected_profile: "default".into(),
                expected_title: row.title.clone(),
                expected_created_at: row.created_at.to_rfc3339(),
                expected_generation: row.lifecycle_generation,
                expected_view: row.view,
                session_id: "codex-old".into(),
                store: Some(store),
            }),
        )
        .await;
        assert_eq!(
            (
                response.status(),
                ApiErrorCode::from_headers(response.status(), response.headers(), false)
            ),
            (StatusCode::CONFLICT, Some(ApiErrorCode::SwitchInProgress))
        );
        let chosen = &crate::server::test_support::load_instances_from_disk_for_test("default")[0];
        assert_eq!(chosen.resume_intent, row.resume_intent);
        storage
            .update(|rows, _| {
                rows[0].resume_intent = ResumeIntent::Use("codex-old".into());
                rows[0].resume_binding = Some(ConversationBinding::unknown("codex-old"));
                Ok(())
            })
            .unwrap();
        release.notify_one();
        within("switch returns", switch).await.unwrap();

        let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
        assert_eq!(rows[0].resume_intent, ResumeIntent::Default);
        assert_eq!(rows[0].resume_binding, None);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_is_refused_while_another_switch_is_in_progress() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (_project, state, id) =
            switch_fixture(crate::server::test_support::succeeding_launcher()).await;
        let _other = state.acp_supervisor.begin_switch_request(&id).unwrap();
        let resp = switch_to_codex(state, id).await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_restore_refused_by_the_store_says_the_session_stays_on_the_target() {
        for fork in [None, Some("parent")] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let (launcher, entered, release) = held_launcher();
            let (_project, state, id) = switch_fixture(launcher).await;
            if fork.is_some() {
                let mut rows = state.instances.read().await.clone();
                rows[0].acp_session_id = None;
                rows[0].fork_pending = fork.map(str::to_string);
                state.instances.write().await.clone_from(&rows);
                crate::server::test_support::seed_instances_on_disk_for_test("default", rows);
                crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            }
            let switch = tokio::spawn(switch_to_codex(state.clone(), id));
            within("target launch starts", entered.notified()).await;
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::ProfileData,
                profiles: Vec::new(),
            };
            release.notify_one();
            let resp = within("switch returns", switch).await.unwrap();

            assert_eq!(
                message_of(resp).await,
                "codex did not start, and the old agent could not be restored. \
                 The session now uses codex without its earlier conversation. \
                 Switch back to claude before codex starts, or that conversation is lost."
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_agent_switch_says_which_agent_the_session_has() {
        for (changed, outcome) in [
            (
                false,
                "codex did not start, so the session is back on claude.",
            ),
            (
                true,
                "codex did not start, and the session changed meanwhile. \
                 Check which agent it uses before you retry.",
            ),
        ] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_config, _id| {
                if changed {
                    crate::session::Storage::new_unwatched("default")
                        .unwrap()
                        .update(|rows, _| {
                            rows[0].acp_session_id = Some("acp-other".into());
                            Ok(())
                        })
                        .unwrap();
                }
                Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
            });
            let (_project, state, id) = switch_fixture(launcher).await;
            let message = message_of(switch_to_codex(state, id).await).await;

            assert!(message.starts_with(outcome), "{message}");
            assert!(message.ends_with("agent spawn failed: no"), "{message}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_view_switch_is_refused_while_an_agent_switch_is_in_progress() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (_project, state, id) =
            switch_fixture(crate::server::test_support::succeeding_launcher()).await;
        let _switch = state
            .acp_supervisor
            .begin_agent_switch_request(&id)
            .unwrap();
        let resp = crate::server::api::acp::acp_disable(State(state), Path(id), Default::default())
            .await
            .into_response();

        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("a JSON refusal");
        assert_eq!(
            body["message"],
            "Another agent or provider switch is still running for this session. \
             Wait for it to finish, then try again."
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_session_restart_is_refused_while_an_agent_switch_is_in_progress() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (_project, state, id) =
            switch_fixture(crate::server::test_support::succeeding_launcher()).await;
        let _switch = state
            .acp_supervisor
            .begin_agent_switch_request(&id)
            .unwrap();
        let body = crate::daemon::RestartSessionBody {
            tool: Some("codex".into()),
            ..Default::default()
        };
        let resp = crate::server::api::sessions::restart_session(
            State(state),
            Path(id),
            Default::default(),
            Ok(Some(Json(body))),
        )
        .await
        .into_response();

        // The TUI reads no body over the Unix socket: the code alone must name the cause.
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(resp.status(), resp.headers(), false),
            Some(crate::daemon::ApiErrorCode::SwitchInProgress)
        );
        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
        let rows = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(rows[0].tool, "claude");
    }

    /// The claim alone must not fail a launch already under way.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_launch_holding_the_exclusion_reserves_while_an_agent_switch_waits() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (_project, state, id) =
            switch_fixture(crate::server::test_support::succeeding_launcher()).await;
        let exclusion =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, true)
                .await
                .unwrap();
        let switch = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
        within("switch claims", async {
            while !state.acp_supervisor.agent_switch_in_progress(&id) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let reserved = state
            .acp_supervisor
            .reserve_spawn(
                &id,
                crate::acp::runner_lifecycle::ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await;

        assert!(reserved.is_ok(), "{:?}", reserved.err());
        drop(reserved);
        drop(exclusion);
        let resp = within("switch returns", switch).await.unwrap();
        assert!(resp.status().is_success());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_unconfirmed_switch_write_does_not_claim_which_agent_the_session_has() {
        use crate::server::session_store::FAIL_ADOPTION;
        for (restoring, outcome) in [
            (
                false,
                "The switch to codex may have been saved, but that could not be confirmed.",
            ),
            (
                true,
                "codex did not start. The old agent may have been restored, but that could not \
                 be confirmed.",
            ),
        ] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(|_config, _id| {
                *FAIL_ADOPTION.lock().unwrap() = Some(|_| true);
                Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
            });
            let (_project, state, id) = switch_fixture(launcher).await;
            if !restoring {
                *FAIL_ADOPTION.lock().unwrap() =
                    Some(|rows| rows[0].agent_name.as_deref() == Some("codex"));
            }
            let message = message_of(switch_to_codex(state, id).await).await;

            assert_eq!(
                message,
                format!("{outcome} Check which agent the session uses before you retry.")
            );
        }
    }

    /// The listener may still hold the old worker's frames when the switch saves; the switch
    /// waits for them, so a failed launch restores what they say.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_agent_switch_applies_the_old_workers_queued_frames_first() {
        use crate::acp::Event;
        let assigned = |id: &str| Event::AcpSessionAssigned {
            acp_session_id: id.into(),
        };
        for (frames, restored) in [
            (vec![assigned("acp-new")], Some("acp-new")),
            (vec![assigned("acp-old"), Event::SessionCleared], None),
        ] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(|_config, _id| {
                Box::pin(async { Err(crate::acp::acp_client::AcpError::Spawn("no".into())) })
            });
            let (_project, state, id) = switch_fixture(launcher).await;
            let generation = state.acp_supervisor.test_insert_worker(&id).await;
            let listener =
                tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
            let gate = crate::server::acp_events::pause_assignment_listener_for_test(&id, 1);
            for (seq, event) in (1..).zip(frames) {
                let frame = crate::acp::protocol::AcpBroadcastFrame {
                    session_id: id.clone(),
                    seq,
                    event: Arc::new(event),
                    worker_generation: Some(generation),
                    sidebar_status: None,
                    recorded_at: None,
                };
                state.acp_events_tx.send(frame).unwrap();
            }
            within("assignment reached the listener", gate.arrived)
                .await
                .unwrap();

            let mut switch = tokio::spawn(switch_to_codex(state, id));
            within(
                "the switch asks for a catch-up",
                crate::server::acp_events::BARRIER_QUEUED.notified(),
            )
            .await;
            let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut switch);
            assert!(early.await.is_err(), "the switch waits for the listener");
            gate.release.send(()).unwrap();
            within("the switch ends", switch).await.unwrap();

            assert_eq!(stored_pick(), pick("claude", restored));
            listener.abort();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_gives_up_on_a_stalled_event_writer_without_saving() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let launcher = crate::server::test_support::succeeding_launcher();
        let (_project, state, id) = switch_fixture(launcher).await;
        let (release, held) = std::sync::mpsc::channel::<()>();
        state.acp_supervisor.test_run_on_writer(move || {
            let _ = held.recv();
        });

        let switch = tokio::spawn(switch_to_codex(state.clone(), id.clone()));
        let response = tokio::time::timeout(std::time::Duration::from_secs(30), switch)
            .await
            .expect("the switch ends while the writer is stalled")
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            message_of(response).await,
            "The agent was not switched. The session still uses its old agent, which was \
             stopped. Try the switch again in a moment."
        );
        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
        drop(
            state
                .acp_supervisor
                .begin_agent_switch_request(&id)
                .unwrap(),
        );
        drop(release);
    }

    /// A refused identity append reaches the listener as a startup error, not as the id.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_agent_switch_gives_up_when_the_event_store_drops_an_identity() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let (launcher, launched) = crate::server::test_support::succeeding_launcher_with_senders();
        let (_project, state, id) = switch_fixture(launcher).await;
        let listener = tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
        let (entered, held) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let supervisor = &state.acp_supervisor;
        supervisor.test_run_on_writer(move || {
            let _ = entered.send(());
            let _ = gate.recv();
        });
        within("writer is held", held).await.unwrap();
        let store = state.acp_event_store.clone();
        supervisor.test_run_on_writer(move || store.test_set_writes_failing(true));
        let assigned = crate::acp::Event::AcpSessionAssigned {
            acp_session_id: "acp-new".into(),
        };
        supervisor.test_publish_from_worker(&id, 1000, &assigned);
        let store = state.acp_event_store.clone();
        supervisor.test_run_on_writer(move || store.test_set_writes_failing(false));

        let switch = tokio::spawn(switch_to_codex(state.clone(), id));
        within("the switch flushes behind the append", async {
            while supervisor.test_queued_writes() < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        release.send(()).unwrap();
        let response = within("switch returns", switch).await.unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(launched.lock().unwrap().is_empty());
        assert_eq!(stored_pick(), pick("claude", Some("acp-old")));
        listener.abort();
    }

    /// The stored write fails on a valid row: the caller gets the 500, no target
    /// launches, nothing announces a switch, and neither store moves. Once
    /// storage recovers the retry lands.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_agent_switch_write_launches_nothing_and_a_retry_recovers() {
        use crate::server::test_support as support;
        let profile = "default";
        let _tmp = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut inst = crate::session::Instance::new("claude", project.path().to_str().unwrap());
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.source_profile = profile.to_string();
        inst.agent_name = Some("claude".to_string());
        inst.acp_effort = Some("high".to_string());
        let id = inst.id.clone();
        support::seed_instances_on_disk_for_test(profile, vec![inst.clone()]);
        let (launcher, launched) = support::succeeding_launcher_with_senders();
        let state = support::build_test_app_state_with_launcher(vec![inst], launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.test_insert_worker(&id).await;
        let switch = || async {
            switch_acp_agent(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(crate::acp::protocol::SwitchAgentRequest {
                    target: "codex".to_string(),
                    model: None,
                    reason: None,
                })),
            )
            .await
            .into_response()
        };
        let switched = || {
            state
                .acp_event_store
                .replay_from(&id, 0)
                .iter()
                .filter(|(_, event)| {
                    matches!(event, crate::acp::state::Event::AgentSwitched { .. })
                })
                .count()
        };

        let failure = support::fail_session_writes_for_test(profile);
        let resp = switch().await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(
            body.contains("persist_failed") && body.contains("agent switch"),
            "{body}"
        );
        assert_eq!(
            state.acp_supervisor.worker_state(&id).await,
            crate::daemon::AcpWorkerState::Absent,
            "no worker is left"
        );
        assert!(launched.lock().unwrap().is_empty());
        assert_eq!(switched(), 0);
        assert_eq!(
            state
                .telemetry_structured
                .agent_switches
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        let memory = state.instances.read().await;
        assert_eq!(memory[0].agent_name.as_deref(), Some("claude"));
        assert_eq!(memory[0].acp_effort.as_deref(), Some("high"));
        drop(memory);
        let stored = support::load_instances_from_disk_for_test(profile);
        assert_eq!(stored[0].agent_name.as_deref(), Some("claude"));
        assert_eq!(stored[0].acp_effort.as_deref(), Some("high"));

        drop(failure);
        // The failed commit left the store degraded until the next reload.
        support::accept_runtime_read_cache_for_test(&state).await;
        let resp = switch().await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(switched(), 1);
        assert_eq!(
            state
                .telemetry_structured
                .agent_switches
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let stored = support::load_instances_from_disk_for_test(profile);
        assert_eq!(stored[0].agent_name.as_deref(), Some("codex"));
        assert_eq!(stored[0].acp_effort, None);
        assert_eq!(
            state.instances.read().await[0].agent_name.as_deref(),
            Some("codex")
        );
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
            inst.view = crate::session::View::Structured;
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

    /// The switch tears the worker down, so a busy worker, or one whose last
    /// teardown is unproven, is refused before the row or container changes.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_refuses_a_busy_or_unsettled_worker() {
        use crate::session::test_support::isolate_app_dir;
        let profile = "default";

        for (case, code) in [
            ("mid-turn", "turn_active"),
            ("unproven stop", "worker_not_stopped"),
        ] {
            let _tmp = isolate_app_dir();
            let mut inst = crate::session::Instance::new("claude", "/tmp/aoe-switch-provider-gate");
            inst.source_profile = profile.into();
            inst.view = crate::session::View::Structured;
            inst.agent_name = Some("claude".to_string());
            inst.agent_model = Some("claude-fable-5-1".to_string());
            let id = inst.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                profile,
                vec![inst.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            if code == "turn_active" {
                state.acp_supervisor.test_insert_worker(&id).await;
                let prompt = crate::acp::state::Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    prompt_id: None,
                    text: "still working".to_string(),
                    attachments: Vec::new(),
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                };
                state
                    .acp_event_store
                    .record_at(&id, 1, &prompt, Timestamp::now().as_millis())
                    .unwrap();
            } else {
                state.acp_supervisor.test_hold_stopping(&id);
            }

            let response = switch_acp_provider(
                State(Arc::clone(&state)),
                Path(id.clone()),
                Ok(Json(SwitchProviderRequest {
                    provider: "vertex".to_string(),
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
            if code == "turn_active" {
                assert!(
                    state.acp_supervisor.is_running(&id).await,
                    "{case}: the worker must keep its turn"
                );
            }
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
        inst.view = crate::session::View::Structured;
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
        inst.view = crate::session::View::Structured;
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
            inst.view = crate::session::View::Structured;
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

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_restart_refused_for_an_agent_switch_runs_no_before_start_hook() {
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
        let hook = app_dir.path().join("hook-ran");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
            c.host_hooks.before_start = vec![format!("touch '{}'", hook.display())];
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let project = app_dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut inst = crate::session::Instance::new("hook switch", project.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.view = crate::session::View::Structured;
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
        let _switch = state
            .acp_supervisor
            .begin_agent_switch_request(&id)
            .unwrap();
        let response = crate::server::api::sessions::restart_session(
            State(state),
            Path(id),
            Default::default(),
            Ok(Some(Json(Default::default()))),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(
            !hook.exists(),
            "the before_start hook ran before the refusal"
        );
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
        inst.view = crate::session::View::Structured;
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
}
