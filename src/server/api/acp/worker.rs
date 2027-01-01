//! Worker spawn, shutdown, and agent switching.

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

use super::switch_refused::{Left, SwitchRefused};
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
            .map(crate::server::api::start_blocked_response)
            .or_else(|| {
                stored
                    .require_sandbox_cleanup_resolved()
                    .err()
                    .map(super::sandbox_cleanup_blocked_response)
            }),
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
    if let Err(blocked) = instance.require_sandbox_cleanup_resolved() {
        return super::sandbox_cleanup_blocked_response(blocked);
    }
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }
    if !instance.launch_is_finalized() {
        return (StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "creation_not_finalized", "message": "The structured session launch is not finalized",
        }))).into_response();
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
            return (
                StatusCode::CONFLICT,
                "switch_in_progress: an agent switch is already in progress for this session",
            )
                .into_response();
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
    if let Err(blocked) = preflight_instance.require_sandbox_cleanup_resolved() {
        return super::sandbox_cleanup_blocked_response(blocked);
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
    if let Err(blocked) = instance.require_sandbox_cleanup_resolved() {
        return super::sandbox_cleanup_blocked_response(blocked);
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
    if let Err(blocked) = instance.require_sandbox_cleanup_resolved() {
        return super::sandbox_cleanup_blocked_response(blocked);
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
                Some(agent.clone()),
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
    instance
        .require_sandbox_cleanup_resolved()
        .map_err(|blocked| SwitchRefused::sandbox_cleanup(left, blocked))?;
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
    let stored =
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
            .ok_or_else(SwitchRefused::gone)?;
    stored
        .ensure_startable()
        .map_err(|blocked| SwitchRefused::blocked(left, blocked))?;
    stored
        .require_sandbox_cleanup_resolved()
        .map_err(|blocked| SwitchRefused::sandbox_cleanup(left, blocked))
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
    let control = state.session_service.try_fold_control_state(id).await;
    if let Some(control) = control.filter(|control| control.turn_active) {
        supervisor.publish_stopped_if_seq(id, "delivery_failed", control.last_seq);
    }
}

/// Saves a switch with `change`, the conversation its agent reported and the container it
/// started, while its launch is current.
async fn complete_switch(
    state: &Arc<AppState>,
    store: Arc<crate::server::session_store::NativeSessionStore>,
    id: &str,
    (launch_epoch, conversation): (u64, String),
    container: Option<crate::server::acp_sandbox::UnsavedContainer>,
    change: impl Fn(&mut crate::session::Instance) + Send + 'static,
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
    let observed = state
        .acp_supervisor
        .native_handoff_store(id, &conversation)
        .await;
    let change = move |row: &mut crate::session::Instance| {
        change(row);
        crate::server::acp_events::adopt_conversation(row, &conversation, observed.as_ref());
    };
    persist_switch(store, id, container, exclusion, change).await
}

async fn persist_switch(
    store: Arc<crate::server::session_store::NativeSessionStore>,
    id: &str,
    container: Option<crate::server::acp_sandbox::UnsavedContainer>,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
    change: impl Fn(&mut crate::session::Instance) + Send + 'static,
) -> anyhow::Result<crate::server::acp_sandbox::LaunchExclusion> {
    use crate::session::SessionStore;
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        store.commit(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            change(row);
            if let Some(container) = &container {
                container.record(row);
            }
            Ok(())
        })?;
        if let Some(container) = container {
            container.settle();
        }
        Ok(exclusion)
    })
    .await?
}

/// What an agent switch saves.
fn agent_change(target: &str, model: Option<&str>) -> impl Fn(&mut crate::session::Instance) {
    let (target, model) = (target.to_owned(), model.map(str::to_owned));
    move |row| {
        row.agent_name = Some(target.clone());
        row.acp_session_id = None;
        row.import_pending = None;
        row.acp_effort = None;
        if !row.yolo_mode {
            row.acp_mode_id = None;
        }
        row.acp_model_config.clear();
        row.agent_model.clone_from(&model);
        row.terminal_rebind_pending = true;
    }
}

/// What a provider switch saves. Everything that names the conversation stays: the provider
/// changes where the tokens come from, not which transcript is resumed.
fn provider_change(
    provider: &str,
    model: Option<String>,
) -> impl Fn(&mut crate::session::Instance) {
    let provider = provider.to_owned();
    move |row| {
        row.agent_provider = Some(provider.clone());
        row.agent_model.clone_from(&model);
    }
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
    // Custom agents are profile-specific, so the instance is needed to validate.
    let instance = find_instance(&state, &id)
        .await
        .ok_or_else(SwitchRefused::gone)?;
    ensure_switchable(&instance, "agent")?;
    let from_agent = check_switch_target(&state, &instance, &target).await?;
    refuse_switch_before_stop(&instance, &target, None).await?;
    let (native, exclusion) =
        switch_store_for(&state, &instance, exclusion, Left::On("agent")).await?;
    let mut before = BeforeSwitch::capture(&state, &instance).await;
    let mut unsaved = None;
    // Admitting `target` stores it on the row: a failure below leaves the row's agent the
    // outgoing one, so the admission must not keep steering its container to the target.
    let switched = async {
        // Sandbox login admission of the launch below, which runs `target`: refused here, a
        // switch leaves the running worker, or the stop of a stopped session, alone. The
        // container ensure after the stop checks again, on the same target. It resolves a
        // `before_start` hook the cheap decision cannot see, once per session (the resolution
        // is the session's, not this copy's), so the launch below reuses it.
        let exclusion = crate::server::acp_sandbox::admit_sandbox_launch(
            native.clone(),
            instance.clone(),
            exclusion,
            (Some(target.clone()), None),
            Vec::new(),
        )
        .await
        .map_err(|error| SwitchRefused::undone(&id, "agent", &error))?;
        let before_seq = state.acp_event_store.highest_seq(&id);
        // `sandbox.required` may have turned on while this waited: keep the running worker.
        ensure_sandbox_policy(&instance, "agent")?;
        let instance = before.resume(&state, "agent").await?;
        let (native, exclusion) =
            switch_store_for(&state, &instance, exclusion, Left::On("agent")).await?;

        if let Err(e) = state
            .acp_supervisor
            .shutdown_for_switch(&id, std::time::Duration::from_secs(5))
            .await
        {
            return Err(before.not_stopped(&state, "agent", &e));
        }
        {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                inst.acp_load_session_capable = None;
            }
        }

        // Admitted on the allowlist of `target`, the agent this launch runs: the stored agent
        // changes only after the spawn, in `complete_switch`.
        let (sandbox_info, container, exclusion) =
            match crate::server::acp_sandbox::ensure_container_for_switch(
                native.clone(),
                instance.clone(),
                exclusion,
                target.clone(),
                None,
            )
            .await
            {
                Ok(ensured) => ensured,
                Err(error) => {
                    before.ask_back(&state);
                    return Err(SwitchRefused::undone(&id, "agent", &error));
                }
            };
        unsaved = container
            .clone()
            .map(|container| (container, native.clone()));

        let model = req.model.clone();
        let mut switched = instance.clone();
        switched.agent_name = Some(target.clone());

        // A new backend starts a fresh session. Effort and mode vocabularies are
        // adapter-specific, so the old picks are dropped too. A yolo session keeps
        // its mode: clearing it would fall back to the new agent's bypass mode.
        let request = SpawnRequest {
            account: crate::server::acp_reconciler::launch_account(&switched),
            launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
                store: native.clone(),
                generation: instance.lifecycle_generation,
                namespace: Some(state.profile_namespace.clone()),
            }),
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
        ensure_stored_row_startable(&state, &instance, Left::On("agent"))
            .await
            .inspect_err(|_| before.ask_back(&state))?;
        let reservation = state
            .acp_supervisor
            .reserve_spawn(
                &id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
            .map_err(|error| before.not_started(&state, "agent", &error))?;
        let launch_epoch = reservation.lease().epoch();
        let started = state
            .acp_supervisor
            .note_switch(reservation.lease(), &instance);
        drop(exclusion);
        let spawned = state.acp_supervisor.spawn_inner(request, reservation).await;
        if let Err(error) = spawned {
            end_unanswered_turn(&state, &id).await;
            return Err(before.not_started(&state, "agent", &error));
        }
        let conversation = match agent_started(&state, &id, started).await {
            Ok(conversation) => conversation,
            Err(error) => {
                return Err(before
                    .not_established(&state, "agent", launch_epoch, &error)
                    .await)
            }
        };
        let _exclusion = match complete_switch(
            &state,
            native,
            &id,
            (launch_epoch, conversation.id),
            container,
            agent_change(&target, model.as_deref()),
        )
        .await
        {
            Ok(exclusion) => exclusion,
            Err(error) => {
                return Err(before
                    .unsaved(&state, ("agent", &target), launch_epoch, &error)
                    .await);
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
    .await;
    if switched.is_err() {
        before.put_back(&state, &target, unsaved).await;
    }
    switched
}

/// The container of a switch, and the store its launch runs on.
type UnsavedLaunch = (
    crate::server::acp_sandbox::UnsavedContainer,
    Arc<crate::server::session_store::NativeSessionStore>,
);

/// The session before a switch.
struct BeforeSwitch {
    row: crate::session::Instance,
    /// Whether it had an agent running, which a switch that fails starts again.
    ran: bool,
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
            resumed: None,
        }
    }

    /// Consumes the stop of a stopped session, which [`Self::put_stop_back`] undoes.
    async fn resume(
        &mut self,
        state: &Arc<AppState>,
        what: &str,
    ) -> Result<crate::session::Instance, SwitchRefused> {
        // An unreadable intent refuses the resume.
        let intent = crate::process::worker_registry::stop_intent(&self.row.id)
            .ok()
            .flatten();
        let row = crate::server::api::sessions::try_resume_structured_stop(state, self.row.clone())
            .await
            .map_err(|refused| SwitchRefused::not_woken(&self.row.id, what, &refused))?;
        self.resumed = Self::stopped(&self.row).then_some((row.lifecycle_generation, intent));
        Ok(row)
    }

    /// Puts the old container and the stop back. Runs after every failed switch, while its
    /// request still holds off the reconciler, which starts the old agent.
    async fn put_back(self, state: &Arc<AppState>, agent: &str, unsaved: Option<UnsavedLaunch>) {
        let mut instances = state.instances.write().await;
        if let Some(row) = instances.iter_mut().find(|row| row.id == self.row.id) {
            row.forget_switch_admission(agent);
        }
        drop(instances);
        if let Some((container, native)) = unsaved {
            container.undo(state, native).await;
        }
        if let Some((generation, intent)) = self.resumed {
            crate::server::session_store::put_stop_back(state, self.row, generation, intent).await;
        }
    }

    fn stopped(row: &crate::session::Instance) -> bool {
        row.status == crate::session::Status::Stopped || row.is_idle_dormant()
    }

    fn ask_back(&self, state: &AppState) {
        if self.ran {
            state.acp_supervisor.request_respawn(&self.row.id);
        }
    }

    /// The answer to a switch that did nothing yet, because the old agent did not stop.
    fn not_stopped(&self, state: &AppState, what: &str, error: &SupervisorError) -> SwitchRefused {
        self.ask_back(state);
        SwitchRefused::not_stopped(&self.row.id, Left::On(what), "worker_not_stopped", error)
    }

    /// Goes back to what the row still names after the new agent, or the agent on the new
    /// provider, failed to start with `error`, unless another operation has the session.
    fn not_started(&self, state: &AppState, what: &str, error: &SupervisorError) -> SwitchRefused {
        use SupervisorError::*;
        if !matches!(
            error,
            SpawnCancelled(_)
                | Superseded(_)
                | StopSuperseded(_)
                | SessionGone(_)
                | UnknownSession(_)
                | Blocked(_)
                | SandboxCleanupBlocked(_)
                | AlreadyRunning(_)
                | RestartInProgress(_)
                | PurgeInProgress(_)
        ) {
            self.ask_back(state);
        }
        SwitchRefused::start_failed(&self.row.id, what, error)
    }

    /// [`Self::not_started`] for an agent that answered but opened no conversation. It, or its
    /// runner, may still be up, and would keep the container of the switch.
    async fn not_established(
        &self,
        state: &Arc<AppState>,
        what: &str,
        launch_epoch: u64,
        error: &SupervisorError,
    ) -> SwitchRefused {
        let id = &self.row.id;
        if !matches!(error, SupervisorError::SpawnCancelled(_)) {
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), id, true).await;
            let supervisor = &state.acp_supervisor;
            if supervisor.is_current_launch(id, launch_epoch).await
                || supervisor.current_lease(id).is_none()
            {
                let deadline = std::time::Duration::from_secs(5);
                if let Err(error) = supervisor.shutdown_and_wait(id, deadline).await {
                    tracing::warn!(target: "acp.switch", session = %id, %error, "could not stop the runner of a switch whose agent did not start");
                }
            }
            end_unanswered_turn(state, id).await;
            drop(exclusion);
        }
        self.not_started(state, what, error)
    }

    /// Stops the agent of a switch to `picked` that could not be saved, unless another launch
    /// has replaced it since `launch_epoch`.
    async fn unsaved(
        &self,
        state: &Arc<AppState>,
        (what, picked): (&str, &str),
        launch_epoch: u64,
        error: &anyhow::Error,
    ) -> SwitchRefused {
        let id = &self.row.id;
        let exclusion =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), id, true).await;
        let ours = state
            .acp_supervisor
            .is_current_launch(id, launch_epoch)
            .await;
        let stopped = if ours {
            stop_unsaved_worker(state, id, &format!("{what} switch"), error, self.ran).await
        } else {
            self.ask_back(state);
            true
        };
        drop(exclusion);
        if error.is::<crate::session::SessionCommitApplied>() {
            return SwitchRefused::unfinished(id, Left::MovedTo(what, picked), error);
        }
        if !stopped {
            tracing::warn!(target: "acp.switch", session = %id, error = %format_args!("{error:#}"), "could not save a switch, and its agent may still run; restart the session, fix the cause, then switch again");
            let runs = match what {
                "provider" => "its agent may still be running on the new one",
                _ => "the new one may still be running",
            };
            return SwitchRefused::new(
                Left::On(what),
                StatusCode::INTERNAL_SERVER_ERROR,
                "persist_failed",
                format!(
                    "but {runs}, because AoE could not save the switch. Restart the session. \
                     The Daemon log has the cause and what to do."
                ),
            );
        }
        let left = Left::On(what);
        SwitchRefused::typed(id, left, error).unwrap_or_else(|| {
            SwitchRefused::failed(
                id,
                left,
                StatusCode::INTERNAL_SERVER_ERROR,
                "persist_failed",
                "save the switch",
                format_args!("{error:#}"),
            )
        })
    }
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

/// Re-route a structured session to another LLM provider, keeping the
/// transcript: the worker stops between turns and the respawn resumes the
/// stored ACP session.
///
/// As in an agent switch, the row keeps the old provider and its container until the agent
/// runs on the new one, so any failure goes back to them.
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
    // The submission guard keeps new prompts out but does not wait for the
    // running one, and the shutdown below aborts it.
    refuse_while_working(&state, &id).await?;
    refuse_switch_before_stop(&instance, &agent, Some(&provider)).await?;
    let model = agents.provider_switch_model(&agent, &session);
    let mut before = BeforeSwitch::capture(&state, &instance).await;
    let mut unsaved = None;
    let mut progress = ProviderSwitchProgress::Preparing;
    let switched = switch_provider_checked(
        state.clone(),
        id.clone(),
        (agent.clone(), provider),
        &switch_id,
        model,
        (&mut before, &mut unsaved, &mut progress),
        exclusion,
    )
    .await;
    if switched.is_err() && progress == ProviderSwitchProgress::Admitted {
        // Only this attempt owns rollback; a replay or a native commit cannot be undone here.
        // Explicit Stop owns interruption; daemon shutdown leaves recovery its original row.
        if !state.acp_supervisor.stop_in_flight(&id)
            && !crate::process::worker_registry::stop_requested(&id)
            && !state.shutdown.is_cancelled()
        {
            if let Err(error) = state
                .acp_supervisor
                .provider_switch_command(crate::acp::provider_switch::ProviderSwitchCommand::Fail {
                    session_id: id,
                    switch_id,
                })
                .await
            {
                tracing::warn!(target: "acp.switch", %error, "could not record failed provider switch");
            }
        }
        before.put_back(&state, &agent, unsaved).await;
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

async fn refuse_while_working(state: &AppState, id: &str) -> Result<(), SwitchRefused> {
    let control = state.session_service.fold_control_state(id).await;
    if control.turn_active || control.has_active_background_agent() {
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

/// The part of [`switch_acp_provider`] that changes the session.
async fn switch_provider_checked(
    state: Arc<AppState>,
    id: String,
    (agent, provider): (String, String),
    switch_id: &str,
    model: Option<String>,
    (before, unsaved, progress): (
        &mut BeforeSwitch,
        &mut Option<UnsavedLaunch>,
        &mut ProviderSwitchProgress,
    ),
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
    if current.lifecycle_generation != instance.lifecycle_generation
        || state.acp_supervisor.worker_owner(&id) != owner
        // A folder rename advances neither. A stopped Session is reloaded by `resume` below.
        || (!BeforeSwitch::stopped(&instance) && current.project_path != instance.project_path)
    {
        return Err(SwitchRefused::changed("provider"));
    }
    ensure_switchable(&current, "provider")?;
    ensure_sandbox_policy(&current, "provider")?;
    refuse_while_working(&state, &id).await?;
    let instance = before.resume(&state, "provider").await?;
    if instance.lifecycle_generation != generation {
        return Err(SwitchRefused::changed("provider"));
    }
    let (native, exclusion) =
        switch_store_for(&state, &instance, exclusion, Left::On("provider")).await?;
    let native = native.switching_to(&provider);
    if let Err(e) = state
        .acp_supervisor
        .shutdown_for_switch(&id, std::time::Duration::from_secs(5))
        .await
    {
        return Err(before.not_stopped(&state, "provider", &e));
    }
    // No other launch until the previous runner is proven absent.
    if state.acp_supervisor.worker_state(&id).await != crate::daemon::AcpWorkerState::Absent {
        let pending = SupervisorError::TeardownPending(id);
        return Err(before.not_stopped(&state, "provider", &pending));
    }

    let (sandbox_info, container, exclusion) =
        match crate::server::acp_sandbox::ensure_container_for_switch(
            native.clone(),
            instance.clone(),
            exclusion,
            agent.clone(),
            Some(provider.clone()),
        )
        .await
        {
            Ok(ensured) => ensured,
            Err(error) => {
                before.ask_back(&state);
                return Err(SwitchRefused::undone(&id, "provider", &error));
            }
        };
    *unsaved = container
        .clone()
        .map(|container| (container, native.clone()));

    let model_cleared = instance.agent_model.is_some() && instance.agent_model != model;
    let change = provider_change(&provider, model);
    let mut switched = instance.clone();
    change(&mut switched);
    let request = SpawnRequest {
        launch_admission: Some(crate::acp::supervisor::LaunchAdmission {
            store: native.clone(),
            generation: instance.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        }),
        ..spawn_request_for(&switched, agent, sandbox_info)
    };
    ensure_stored_row_startable(&state, &instance, Left::On("provider"))
        .await
        .inspect_err(|_| before.ask_back(&state))?;
    let reservation = state
        .acp_supervisor
        .reserve_spawn(
            &id,
            request.resume_kind(),
            crate::process::worker_registry::ResumeAuthority::Explicit,
        )
        .await
        .map_err(|error| before.not_started(&state, "provider", &error))?;
    let launch_epoch = reservation.lease().epoch();
    let started =
        state
            .acp_supervisor
            .note_provider_switch(reservation.lease(), &instance, switch_id);
    drop(exclusion);
    let spawned = state.acp_supervisor.spawn_inner(request, reservation).await;
    if let Err(error) = spawned {
        end_unanswered_turn(&state, &id).await;
        return Err(before.not_started(&state, "provider", &error));
    }
    let conversation = match agent_started(&state, &id, started).await {
        Ok(conversation) => conversation,
        Err(error) => {
            return Err(before
                .not_established(&state, "provider", launch_epoch, &error)
                .await)
        }
    };
    let context_reset = conversation.context_reset;
    let launched = (launch_epoch, conversation.id);
    let exclusion = match complete_switch(&state, native, &id, launched, container, change).await {
        Ok(exclusion) => exclusion,
        Err(error) => {
            if error.is::<crate::session::SessionCommitApplied>() {
                *progress = ProviderSwitchProgress::NativeCommitted;
            }
            return Err(before
                .unsaved(&state, ("provider", &provider), launch_epoch, &error)
                .await);
        }
    };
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
            let _ = entered.send(());
            let _ = release.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            row.view = crate::session::View::Structured;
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
        row.view = crate::session::View::Structured;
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

    /// A stop while the new agent opens its conversation is not a failure of that agent, and the
    /// old one must not come back.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_while_a_switch_waits_for_its_agent_cancels_the_switch() {
        use crate::server::test_support as support;
        let (what, pick) = ("agent", "codex");
        {
            let _app = crate::session::test_support::isolate_app_dir();
            let mut row = crate::session::Instance::new("claude", "/tmp");
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
            let id = row.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
            // Its workers never report a conversation.
            let launcher = support::succeeding_launcher();
            let state = support::build_test_app_state_with_launcher(vec![row], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;

            let switch = tokio::spawn(switch_for_test(state.clone(), id.clone(), what, pick));
            let limit = std::time::Duration::from_secs(20);
            let waits = async {
                let supervisor = &state.acp_supervisor;
                while !supervisor
                    .running_lease(&id)
                    .is_some_and(|l| l.switch_awaits_start())
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(limit, waits).await.expect(what);
            let query = axum::extract::Query(Default::default());
            let stop = shutdown_acp(State(state.clone()), Path(id.clone()), query).await;
            assert!(stop.into_response().status().is_success(), "{what}");

            let answer = tokio::time::timeout(limit, switch).await.expect(what);
            let body = axum::body::to_bytes(answer.unwrap().into_body(), usize::MAX).await;
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            assert!(!body.contains("exited"), "{what}: {body}");
            let respawns = state.acp_supervisor.take_respawn_requests();
            assert!(respawns.is_empty(), "{what}: {body}");
            let stored = support::load_instances_from_disk_for_test("default").remove(0);
            assert_eq!(stored.agent_name.as_deref(), Some("claude"), "{what}");
            assert_eq!(stored.agent_provider, None, "{what}");
        }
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
            row.view = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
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
                };
                // The connection ends with it.
                let sender = senders.lock().unwrap().pop().unwrap();
                sender.try_send(error).unwrap();
            } else if end == "integration lost" {
                let reason = crate::acp::state::IntegrationLostReason::ProxyExited;
                // Its connection stays open: a broken contract alone does not close one.
                let sender = senders.lock().unwrap().last().cloned().unwrap();
                sender.try_send(Event::IntegrationLost { reason }).unwrap();
            }
            let answer = tokio::time::timeout(limit, switch).await.expect(&case);
            let body = axum::body::to_bytes(answer.unwrap().into_body(), usize::MAX).await;
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            let stays = format!("The session stays on its current {what}, because");
            assert!(
                body.contains(&stays) && body.contains(says),
                "{case}: {body}"
            );

            let events = state.acp_event_store.replay_from(&id, 0);
            let told = |(_, event): &(u64, Event)| {
                use Event::{AgentStartupError, IntegrationLost};
                matches!(event, AgentStartupError { .. } | IntegrationLost { .. })
            };
            assert!(!events.iter().any(told), "{case}: {events:?}");
            let control = state.session_service.fold_control_state(&id).await;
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
        let provider = "vertex".to_string();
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
            let _exclusion = persist_switch(
                native,
                &id,
                None,
                exclusion,
                agent_change("codex", requested),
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

    /// The target spawns, then the stored write fails on a valid row: the
    /// caller gets the 500, the new worker is stopped, nothing announces a
    /// switch, and neither store moves. Once storage recovers the retry lands.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_agent_switch_write_stops_the_target_and_a_retry_recovers() {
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
        let state =
            support::build_test_app_state_with_launcher(vec![inst], support::assigning_launcher());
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
            body.contains("persist_failed") && body.contains("stays on its current agent"),
            "{body}"
        );
        assert_eq!(
            state.acp_supervisor.worker_state(&id).await,
            crate::daemon::AcpWorkerState::Absent,
            "the target worker is stopped"
        );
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

    /// The stop was consumed before the save failed. It holds at once, and is stored once the
    /// disk takes writes again.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_session_stays_stopped_when_its_agent_switch_is_not_saved() {
        use crate::server::test_support as support;
        let _tmp = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("claude", "/tmp");
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.agent_name = Some("claude".into());
        row.status = crate::session::Status::Stopped;
        row.mark_idle_dormant();
        let id = row.id.clone();
        support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let failure = Arc::new(std::sync::Mutex::new(None));
        let (held, start) = (failure.clone(), support::assigning_launcher());
        let state = support::build_test_app_state_with_launcher(
            vec![row],
            Arc::new(move |config, id| {
                *held.lock().unwrap() = Some(support::fail_session_writes_for_test("default"));
                start(config, id)
            }),
        );
        support::refresh_canonical_metadata_for_test(&state).await;
        let body = serde_json::from_value(serde_json::json!({ "target": "codex" }));
        let (at, path) = (State(state.clone()), Path(id.clone()));
        let response = switch_acp_agent(at, path, Ok(Json(body.unwrap()))).await;
        let status = response.into_response().status();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(state.acp_supervisor.take_respawn_requests().is_empty());
        assert!(find_instance(&state, &id).await.unwrap().is_idle_dormant());

        let stored = || support::load_instances_from_disk_for_test("default").remove(0);
        assert!(!stored().is_idle_dormant(), "precondition");
        drop(failure.lock().unwrap().take());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !stored().is_idle_dormant() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the stop is stored again");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_interrupted_agent_switch_stops_only_its_own_agent() {
        use crate::daemon::AcpWorkerState::{Absent, Running};
        for (ours, left) in [(true, Absent), (false, Running)] {
            let _tmp = crate::session::test_support::isolate_app_dir();
            let mut row = crate::session::Instance::new("claude", "/tmp");
            row.view = crate::session::View::Structured;
            let state = durable_stop_state(row.clone()).await;
            let epoch = state.acp_supervisor.test_insert_worker(&row.id).await;
            let before = BeforeSwitch::capture(&state, &row).await;
            let error = crate::session::LifecycleReservationError::Superseded.into();
            let launch = if ours { epoch } else { epoch + 1 };
            before
                .unsaved(&state, ("agent", "codex"), launch, &error)
                .await;
            let worker = state.acp_supervisor.worker_state(&row.id).await;
            assert_eq!(worker, left, "ours={ours}");
            let respawns = state.acp_supervisor.take_respawn_requests();
            assert_eq!(respawns, [row.id], "ours={ours}");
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
            ("mid-turn", "provider", 409, "turn_active", "still working"),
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
                row.view = View::Structured;
                row.agent_name = Some("claude".into());
                match case {
                    "terminal" => row.view = View::Terminal,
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
                    "mid-turn" => {
                        let prompt = crate::acp::state::test_support::prompt("go");
                        let now = Timestamp::now().as_millis();
                        state
                            .acp_event_store
                            .record_at(&id, 1, &prompt, now)
                            .unwrap();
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
            row.view = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
            row.status = status;
            if status == Stopped {
                row.mark_idle_dormant();
            }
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
            let parked = state.acp_event_store.rate_limit_park(&id).is_some();
            assert!(!parked, "{case}");
            let row = support::load_instances_from_disk_for_test("default").remove(0);
            assert_eq!(row.agent_name.as_deref(), Some("claude"), "{case}");
            assert_eq!(row.agent_provider, None, "{case}");
            assert_eq!(row.is_idle_dormant(), status == Stopped, "{case}");
            let fenced = crate::process::worker_registry::stop_requested(&id);
            assert_eq!(fenced, status == Stopped, "{case}");
        }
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

        for provider in crate::plugin::bundled_agents::providers("claude")
            .iter()
            .map(|provider| provider.id.as_str())
        {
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
            let model = crate::acp::AgentRegistry::with_defaults()
                .provider_switch_model("claude", &crate::session::config::SessionConfig::default());
            persist_switch(
                native,
                &id,
                None,
                exclusion,
                provider_change(provider, model),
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
            assert_eq!(stored.agent_model.as_deref(), Some("default"));
            assert_eq!(stored.acp_session_id.as_deref(), Some("acp-old"));
            assert_eq!(stored.acp_effort.as_deref(), Some("high"));

            let memory = state.instances.read().await;
            let live = memory.iter().find(|i| i.id == id).expect("instance");
            assert_eq!(live.agent_provider.as_deref(), Some(provider));
            assert_eq!(live.agent_model.as_deref(), Some("default"));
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
        assert_eq!(
            body["message"],
            "The session stays on its current agent, because the before_start hook failed. Fix \
             the hook, then switch again."
        );
        assert!(!body.to_string().contains("sekret-token"), "{body}");
        assert!(
            state.acp_supervisor.is_running(&id).await,
            "refused before the old worker was stopped"
        );
    }
}
