//! REST write side of structured view sessions; the structured view WebSocket
//! carries the read side.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::acp::acp_client::AcpError;
use crate::acp::supervisor::{SpawnRequest, SupervisorError};
use crate::server::AppState;

use super::cityhall_block;
use super::read_only_block;

mod attachments;
mod config;
mod history;
mod install;
mod pane;
mod prompt;
mod prune;
mod quickstart;
mod view;
mod worker;

pub(crate) use attachments::{
    sniff_image_mime, validate_attachments, MAX_ATTACHMENTS, MAX_TOTAL_ATTACHMENT_BYTES,
};
pub use config::{acp_set_config_option, acp_set_mode};
pub use history::{
    acp_context_primer, acp_files, acp_replay, acp_task_output, acp_worker_log,
    list_importable_sessions,
};
pub(crate) use history::{importable_sessions, list_error_response, read_log_tail};
pub use install::{agent_install_info, install_agent};
pub(crate) use pane::{
    published as pane_published_approval, resolve as pane_answer, PaneAnswer, PaneApprovals,
};
pub use prompt::{
    acp_attachment, acp_cancel, acp_cancel_subagent, acp_cancel_turn, acp_force_end_turn,
    acp_prompt, acp_prompt_diff_comments, resolve_approval, resolve_elicitation,
};
pub(crate) use prompt::{submit_prompt, PromptSubmission, PromptSubmitError, PromptSubmitted};
pub use prune::{apply_acp_prune, plan_acp_prune};
pub use quickstart::apply_quickstart;
pub use view::{acp_disable, acp_enable, acp_terminal_check};
pub(crate) use view::{
    admit_startup_error, publish_startup_error_if_current,
    publish_startup_error_with_cause_if_current, recover_pending_terminal_handoffs,
    HandoffRecovery,
};
pub(crate) use worker::restart_session_recovery;
pub use worker::{
    get_option_catalog, list_acp_agents, list_acp_launches, restart_acp, shutdown_acp, spawn_acp,
    stop_acp_worker, switch_acp_agent, switch_acp_provider,
};
pub(in crate::server::api) use worker::{
    rate_limit_resume_probe, restart_busy_response, restart_purge_conflict,
    restart_supervisor_error_response,
};

/// Startup-error banner text for a failed detached structured-view spawn.
/// `CapacityFull` is surfaced verbatim so the UI shows the capacity banner.
pub(crate) fn structured_spawn_error_message(err: &SupervisorError, agent: &str) -> String {
    match err {
        SupervisorError::CapacityFull { .. } => err.to_string(),
        _ => format!("Failed to start structured view agent {agent:?}: {err}"),
    }
}

/// Optional JSON body of a turn-conditioned cancel or stop: act only if the
/// turn that began at `if_turn_seq` is still the live one.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnCondition {
    pub if_turn_seq: Option<u64>,
}

/// 409 for a conditional cancel or stop whose turn is no longer the live one.
/// `turn_seq` and `highest_seq` let the client see what it missed.
pub(crate) async fn stale_target_response(state: &AppState, id: &str) -> Response {
    let Ok(fold) = state.session_service.fold_control_state(id).await else {
        return prompt::control_state_unavailable();
    };
    (
        StatusCode::CONFLICT,
        crate::daemon::ApiErrorCode::StaleTarget.header(),
        Json(serde_json::json!({
            "error": crate::daemon::ApiErrorCode::StaleTarget.as_str(),
            "turn_seq": fold.turn_seq,
            "highest_seq": fold.last_seq,
            "message": "That turn is no longer running; nothing was changed",
        })),
    )
        .into_response()
}

/// The live turn that began at `seq`, or the stale-target 409.
pub(crate) async fn resolve_turn(
    state: &AppState,
    id: &str,
    seq: u64,
) -> Result<crate::acp::state::TurnIdentity, Response> {
    let fold = state
        .session_service
        .fold_control_state(id)
        .await
        .map_err(|_| prompt::control_state_unavailable())?;
    match (fold.turn_seq, fold.turn_identity) {
        (Some(live), Some(identity)) if live == seq => Ok(identity),
        _ => Err(stale_target_response(state, id).await),
    }
}

/// Resolve `if_turn_seq` and claim that turn for a stop. No condition always
/// passes. A turn already claimed by an earlier cancel or stop still passes:
/// that claimant acts on the same turn, and this stop ends it either way.
/// The guard releases the claim if the stop fails; call `keep` once it lands.
pub(crate) async fn claim_turn_for_stop(
    state: &AppState,
    id: &str,
    if_turn_seq: Option<u64>,
) -> Result<crate::acp::acp_client::StopClaim, Response> {
    use crate::acp::acp_client::{CancelClaim, StopClaim};
    let Some(seq) = if_turn_seq else {
        return Ok(StopClaim::default());
    };
    let identity = resolve_turn(state, id, seq).await?;
    match state.acp_supervisor.claim_stop(id, identity).await {
        (CancelClaim::Proceed | CancelClaim::InProgress, guard) => Ok(guard),
        (CancelClaim::Stale, _) => Err(stale_target_response(state, id).await),
    }
}

fn session_not_found() -> Response {
    (StatusCode::NOT_FOUND, "session not found").into_response()
}

/// 503 for a worker that did not come up or was lost. The dashboard matches the body,
/// which must start with `worker_not_ready`; native clients read the header.
fn worker_not_ready_response(body: impl Into<String>) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        crate::daemon::ApiErrorCode::WorkerNotReady.header(),
        body.into(),
    )
        .into_response()
}

fn connection_unavailable_response(
    unavailability: crate::acp::state::AcpConnectionUnavailability,
    message: &str,
) -> Response {
    let code = crate::daemon::ApiErrorCode::AcpConnectionUnavailable;
    (
        code.status(),
        code.header(),
        Json(serde_json::json!({
            "error": code.as_str(),
            "message": message,
            "disposition": "unavailable",
            "unavailability": unavailability,
        })),
    )
        .into_response()
}

fn spawn_cancelled_response(context: &str, error: &dyn std::fmt::Display) -> Response {
    let code = crate::daemon::ApiErrorCode::SpawnCancelled;
    (
        code.status(),
        code.header(),
        format!("spawn_cancelled: {context}: {error}"),
    )
        .into_response()
}

/// Keep the diagnostic prefixes for older Clients. New Clients use the status and code.
pub(super) fn supervisor_error_response(context: &str, err: &SupervisorError) -> Response {
    if matches!(
        err,
        SupervisorError::ControlStateUnavailable
            | SupervisorError::RegistryBusy
            | SupervisorError::Acp(
                AcpError::RegistryBusy
                    | AcpError::AttachInterrupted
                    | AcpError::AttachTimedOut
                    | AcpError::ConnectionUnavailable(_)
                    | AcpError::RetainedRuntimeUnavailable(_)
            )
    ) {
        tracing::debug!(context, error = ?err, "agent control unavailable");
    }
    let (status, body) = match err {
        SupervisorError::UnknownSession(_) => (
            StatusCode::NOT_FOUND,
            "session has no running structured view".to_string(),
        ),
        SupervisorError::UnknownAgent(name) => (
            StatusCode::BAD_REQUEST,
            format!("unknown structured view agent: {name}"),
        ),
        SupervisorError::AgentRetired(name) => (
            StatusCode::BAD_REQUEST,
            format!("the bundled agent {name:?} was retired; pick another agent for this session"),
        ),
        // 403: the agent exists but the operator's policy refuses it.
        SupervisorError::AgentNotAllowed(_) => (StatusCode::FORBIDDEN, err.to_string()),
        SupervisorError::AlreadyRunning(_) => (
            StatusCode::CONFLICT,
            "structured view worker already running for session".to_string(),
        ),
        SupervisorError::RestartInProgress(_) => {
            let code = crate::daemon::ApiErrorCode::RestartInProgress;
            return (
                code.status(),
                code.header(),
                format!("restart_in_progress: {err}"),
            )
                .into_response();
        }
        SupervisorError::StopSuperseded(_) => {
            return (
                StatusCode::CONFLICT,
                crate::daemon::ApiErrorCode::ResumeFailed.header(),
                err.to_string(),
            )
                .into_response();
        }
        SupervisorError::Superseded(_) => (StatusCode::CONFLICT, err.to_string()),
        SupervisorError::Establishment(_) | SupervisorError::Acp(AcpError::Establishment(_)) => {
            (StatusCode::CONFLICT, err.to_string())
        }
        SupervisorError::ControlStateUnavailable => return prompt::control_state_unavailable(),
        SupervisorError::Acp(AcpError::AttachInterrupted | AcpError::AttachTimedOut) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "We could not reconnect to the agent. Try again in a moment.".to_string(),
        ),
        SupervisorError::Acp(AcpError::RetainedRuntimeUnavailable(refusal)) => {
            return connection_unavailable_response(refusal.observation(), &refusal.to_string());
        }
        SupervisorError::CapacityFull { .. }
        | SupervisorError::TeardownPending(_)
        | SupervisorError::PurgeInProgress(_)
        | SupervisorError::EventStoreUnavailable(_)
        | SupervisorError::NativeStoreUnavailable
        | SupervisorError::NativeStoreUnavailableAfterHandshake
        | SupervisorError::StartupReportLockUnavailable(_)
        | SupervisorError::RegistryBusy
        | SupervisorError::Acp(AcpError::RegistryBusy) => {
            (StatusCode::SERVICE_UNAVAILABLE, err.to_string())
        }
        // The worker is mid-restart (e.g. a force stop); the client re-queues.
        SupervisorError::Acp(AcpError::AgentExited | AcpError::NotRunning) => {
            return worker_not_ready_response(format!("worker_not_ready: {context}: {err}"));
        }
        SupervisorError::Acp(AcpError::ConnectionUnavailable(unavailability)) => {
            return connection_unavailable_response(
                *unavailability,
                "The connection to the agent is unavailable. Try again when the agent is ready.",
            );
        }
        SupervisorError::Acp(AcpError::RateLimited(_)) => (
            StatusCode::TOO_MANY_REQUESTS,
            format!("rate_limited: {context}: {err}"),
        ),
        // A stop superseded the spawn.
        SupervisorError::SpawnCancelled(_) => return spawn_cancelled_response(context, err),
        SupervisorError::Blocked(blocked) => {
            return crate::server::api::start_blocked_response(*blocked);
        }
        SupervisorError::SandboxRequired(required) => {
            return crate::server::api::sandbox_required_response(required)
        }
        SupervisorError::SessionGone(_) => return session_not_found(),
        SupervisorError::Acp(_) | SupervisorError::InvalidAgentCommand(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{context}: {err}"),
        ),
    };
    (status, body).into_response()
}

/// Whether a launch error is a failed storage write rather than one of the
/// typed refusals `launch_error_response` maps.
fn is_store_write_failure(error: &anyhow::Error) -> bool {
    !(error.is::<crate::session::StartBlocked>()
        || error.is::<crate::session::config::SandboxRequired>()
        || error.is::<crate::session::SessionGone>()
        || error.is::<crate::session::LifecycleReservationError>()
        || error.is::<crate::session::NativeStoreUnavailable>())
}

/// Retire only the dispatched worker when persisting its accepted change fails.
async fn persist_failure_response(
    state: &Arc<AppState>,
    id: &str,
    expected: &crate::acp::runner_lifecycle::Lease,
    what: &str,
    err: &anyhow::Error,
) -> Response {
    tracing::error!(
        target: "http.api.acp",
        session = %id,
        "failed to persist {what}: {err:#}"
    );
    let shutdown_ok = if let Some(target) = state.acp_supervisor.capture_owned_retirement(expected)
    {
        crate::server::acp_events::retire_native_worker(
            state,
            id,
            target,
            std::time::Duration::from_secs(5),
        )
        .await
        .is_ok()
    } else {
        false
    };
    let worker_state = state.acp_supervisor.worker_state(id).await;
    let stopped = shutdown_ok && worker_state == crate::daemon::AcpWorkerState::Absent;
    // Requeue reevaluates canonical admission without acknowledging retirement.
    if matches!(
        worker_state,
        crate::daemon::AcpWorkerState::Absent
            | crate::daemon::AcpWorkerState::Resuming
            | crate::daemon::AcpWorkerState::Stopping
    ) {
        state.acp_supervisor.request_respawn(id);
    }
    let outcome = if stopped {
        "the worker was stopped and the stored value is unchanged; retry"
    } else {
        "the worker may still be running the unsaved change"
    };
    super::api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persist_failed",
        format!("failed to save the {what} ({err:#}); {outcome}"),
    )
}

/// A spawn request carrying the instance's persisted worker settings.
pub(crate) fn spawn_request_for(
    instance: &crate::session::Instance,
    agent: String,
    sandbox_info: Option<crate::session::SandboxInfo>,
) -> SpawnRequest {
    SpawnRequest {
        launch_admission: None,
        expected_lifecycle_generation: instance.lifecycle_generation,
        session_id: instance.id.clone(),
        agent,
        tool: instance.tool.clone(),
        cwd: PathBuf::from(&instance.project_path),
        config_path: instance.repo_config_path().to_path_buf(),
        additional_dirs: vec![],
        provider_env: vec![],
        provider: instance.agent_provider.clone(),
        model: instance.agent_model.clone(),
        effort: instance.acp_effort.clone(),
        effort_explicit: instance.acp_effort.is_some(),
        model_config: instance.acp_model_config.clone(),
        stored_acp_session_id: instance.acp_session_id.clone(),
        fork_from: instance.fork_pending.clone(),
        sandbox_continuation: crate::acp::supervisor::SandboxContinuation::Persisted,
        sandbox_info,
        workspace_info: instance.workspace_info.clone(),
        // Passed even without sandboxing so agent_acp_cmd and worker env
        // resolve from the session's profile.
        source_profile: Some(instance.source_profile.clone()),
        yolo_mode: instance.yolo_mode,
        acp_mode_id: instance.acp_mode_id.clone(),
        agent_command_override: crate::acp::supervisor::command_override_for_spawn(
            &instance.tool,
            &instance.command,
        ),
        seed_history_replay: instance.import_pending == Some(true),
        prior_conversation: false,
        claude_store_pin: instance.selected_claude_store_pin(),
        proxy: None,
        account: crate::server::acp_reconciler::launch_account(instance),
        minted_host_env: None,
    }
}

async fn launch_store_for(
    state: &Arc<AppState>,
    instance: &crate::session::Instance,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
) -> Result<
    (
        Arc<crate::server::session_store::NativeSessionStore>,
        crate::server::acp_sandbox::LaunchExclusion,
    ),
    Response,
> {
    crate::server::session_store::NativeSessionStore::open_for_launch(
        state.clone(),
        instance,
        exclusion,
    )
    .await
    .map_err(|error| launch_error_response("session launch preflight", &error))
}

fn launch_error_response(context: &str, error: &anyhow::Error) -> Response {
    if let Some(blocked) = error.downcast_ref::<crate::session::StartBlocked>() {
        return crate::server::api::start_blocked_response(*blocked);
    }
    if let Some(required) = error.downcast_ref::<crate::session::config::SandboxRequired>() {
        return crate::server::api::sandbox_required_response(required);
    }
    if let Some(login) = error.downcast_ref::<crate::session::SandboxLoginRequired>() {
        return crate::server::api::sandbox_login_required_response(login);
    }
    if let Some(unsupported) = error.downcast_ref::<crate::session::SandboxLoginUnsupported>() {
        return crate::server::api::sandbox_login_unsupported_response(unsupported);
    }
    if let Some(hook) = error.downcast_ref::<crate::session::BeforeStartHookError>() {
        // The hook's own failure, in fixed words; a switch queues nothing.
        return crate::server::api::before_start_hook_failed_response(hook);
    }
    if error.is::<crate::session::SessionGone>() {
        return session_not_found();
    }
    if let Some(reservation) = error.downcast_ref::<crate::session::LifecycleReservationError>() {
        if matches!(
            reservation,
            crate::session::LifecycleReservationError::Superseded
        ) {
            return spawn_cancelled_response(context, error);
        }
        // Preserve the legacy body without labelling contention or overflow as cancellation.
        return (
            StatusCode::CONFLICT,
            format!("spawn_cancelled: {context}: {error}"),
        )
            .into_response();
    }
    if error.is::<crate::session::NativeStoreUnavailable>() {
        return (StatusCode::SERVICE_UNAVAILABLE, "native_store_unavailable").into_response();
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{context}: {error}"),
    )
        .into_response()
}

async fn pick_agent(
    state: &AppState,
    instance: &crate::session::Instance,
    explicit: Option<&str>,
) -> String {
    state
        .acp_supervisor
        .pick_agent_for_tool(
            &instance.tool,
            explicit,
            &instance.source_profile,
            instance.repo_config_path(),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_spawns_and_duplicate_restarts_have_distinct_codes() {
        let cancelled =
            supervisor_error_response("launch", &SupervisorError::SpawnCancelled("s".into()));
        let duplicate =
            supervisor_error_response("launch", &SupervisorError::RestartInProgress("s".into()));
        let superseded = launch_error_response(
            "preflight",
            &crate::session::LifecycleReservationError::Superseded.into(),
        );
        for (response, code) in [
            (cancelled, "spawn_cancelled"),
            (superseded, "spawn_cancelled"),
            (duplicate, "restart_in_progress"),
        ] {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response
                    .headers()
                    .get("AoE-Error-Code")
                    .and_then(|v| v.to_str().ok()),
                Some(code)
            );
        }
        for refusal in [
            crate::session::LifecycleReservationError::Busy(
                aoe_daemon_client::LifecycleOperation::Launch,
            ),
            crate::session::LifecycleReservationError::GenerationOverflow,
        ] {
            let other = launch_error_response("preflight", &refusal.into());
            assert_eq!(other.status(), StatusCode::CONFLICT);
            assert!(!other.headers().contains_key("AoE-Error-Code"));
        }
    }

    fn terminal_handoff_test_state(
        prior: Vec<crate::session::Instance>,
        app_dir: &std::path::Path,
    ) -> Arc<AppState> {
        let db_path = app_dir.join(format!("acp-events-{}.db", prior[0].id));
        let event_store = Arc::new(
            crate::acp::event_store::EventStore::open(&db_path, 100, Default::default())
                .expect("event store"),
        );
        crate::server::test_support::build_test_app_state_impl_with_event_store(
            prior,
            Vec::new(),
            Vec::new(),
            None,
            Some(event_store),
            |_| {},
            |supervisor| supervisor,
        )
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn persist_failure_never_retires_a_replacement_worker() {
        use crate::acp::runner_lifecycle::ProcessControl as _;
        use crate::acp::state::Event;
        use crate::server::api::find_instance;
        use crate::server::managed::with_managed;
        use crate::server::test_support as support;

        with_managed(|scope| {
            Box::pin(async move {
                let mut session = support::managed_control_session(
                    scope,
                    "late-selector-failure",
                    "claude",
                    None,
                )
                .await;
                let id = session.id().to_owned();
                let state = session.state.clone();
                let (_, original_lease) = state
                    .acp_supervisor
                    .set_config_option(&id, "model", "new-model", false, None)
                    .await
                    .unwrap();
                let delayed_cleanup =
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        loop {
                            let event = session
                                .client
                                .next_event()
                                .await
                                .expect("original selector response");
                            if matches!(event, Event::ConfigOptionsUpdated { options }
                            if options.iter().any(|option|
                                option.id == "model" && option.current_value == "new-model"))
                            {
                                break;
                            }
                        }
                        // Selector publication can reach the observer before releasing registry custody.
                        loop {
                            match state.acp_supervisor.capture_retirement(&id) {
                                Ok(target) => break target,
                                Err(SupervisorError::RegistryBusy) => {
                                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                                }
                                Err(error) => panic!("capturing original retirement: {error}"),
                            }
                        }
                    })
                    .await
                    .expect(
                        "the original Native confirms the selector and releases registry custody",
                    );
                assert_eq!(delayed_cleanup.lease.as_ref(), Some(&original_lease));
                let sid = session.sid.clone();
                let expected_sid = sid.clone();
                let row = find_instance(&state, &id).await.unwrap();
                let (config, native) = scope.native_peer(
                    std::path::PathBuf::from(&row.project_path),
                    "claude",
                    &row.tool,
                    move |request| {
                        let result = match request["method"].as_str().unwrap() {
                            "initialize" => serde_json::json!({
                                "protocolVersion": 1, "agentCapabilities": {"loadSession": true}
                            }),
                            "session/load" => {
                                assert_eq!(request["params"]["sessionId"], expected_sid);
                                serde_json::json!({})
                            }
                            "session/prompt" => {
                                assert_eq!(request["params"]["sessionId"], expected_sid);
                                serde_json::json!({"stopReason": "end_turn"})
                            }
                            other => panic!("replacement cannot start a new conversation: {other}"),
                        };
                        Some(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"], "result": result
                        }))
                    },
                );
                let stopped = crate::server::api::sessions::stop_session(
                    State(state.clone()),
                    Path(id.clone()),
                    axum::body::Bytes::new(),
                )
                .await
                .into_response();
                assert_eq!(stopped.status(), StatusCode::OK);
                session.client.shutdown().await.unwrap();
                let mut replacement = scope.resume_stopped(&id, config).await;
                replacement.ready().await;
                assert_ne!(replacement.lease, original_lease);
                let owner = replacement.lease.spawned_runner().unwrap();

                let response = persist_failure_response(
                    &state,
                    &id,
                    &original_lease,
                    "old config-option pick",
                    &anyhow::anyhow!("old selector persistence failed"),
                )
                .await;
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert!(
                    crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(owner),
                    "the old selector's persistence failure must not retire its replacement"
                );
                let pending = state.acp_supervisor.begin_spawn_request(&id).unwrap();
                let restart = state
                    .acp_supervisor
                    .try_begin_restart_with_reason(&id)
                    .await
                    .unwrap();
                let stale_cleanup = crate::server::acp_events::retire_native_worker(
                    &state,
                    &id,
                    delayed_cleanup,
                    std::time::Duration::from_secs(5),
                )
                .await;
                assert!(stale_cleanup.is_err());
                assert!(
                    !pending.cancellation().is_cancelled() && !restart.is_cancelled(),
                    "a stale captured cleanup must preserve newer pending and restart requests"
                );
                drop(restart);
                drop(pending);
                replacement
                    .send_prompt("one explicit input on the untouched replacement", &[])
                    .await
                    .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        if matches!(
                            replacement
                                .next_event()
                                .await
                                .expect("actual replacement outcome"),
                            Event::Stopped { .. }
                        ) {
                            break;
                        }
                    }
                })
                .await
                .unwrap();
                let requests = native.requests();
                for method in ["initialize", "session/load", "session/prompt"] {
                    assert_eq!(
                        requests
                            .iter()
                            .filter(|seen| seen.as_str() == method)
                            .count(),
                        1
                    );
                }
                assert!(!requests.iter().any(|method| method == "session/new"));
                assert_eq!(
                    find_instance(&state, &id)
                        .await
                        .unwrap()
                        .acp_session_id
                        .as_deref(),
                    Some(sid.as_str())
                );
            })
        })
        .await;
    }

    #[tokio::test]
    async fn agent_exited_maps_to_the_retryable_status_not_a_fault() {
        let cases = [
            (
                SupervisorError::Acp(AcpError::AgentExited),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                SupervisorError::Acp(AcpError::NotRunning),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                SupervisorError::Acp(AcpError::Protocol("bad frame".into())),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                SupervisorError::Acp(AcpError::ConnectionUnavailable(
                    crate::acp::state::AcpConnectionUnavailability {
                        source: crate::acp::state::AcpConnectionSource::Native,
                        cause: crate::acp::state::AcpConnectionCause::StdoutEof,
                        phase: crate::acp::state::AcpConnectionPhase::Established,
                    },
                )),
                StatusCode::CONFLICT,
            ),
            (
                SupervisorError::UnknownSession("s-1".into()),
                StatusCode::NOT_FOUND,
            ),
        ];
        for (err, expected) in cases {
            assert_eq!(
                supervisor_error_response("prompt failed", &err).status(),
                expected,
                "{err}"
            );
        }

        // The composer re-queues on a 503 body starting with this prefix.
        let body = supervisor_error_response(
            "prompt failed",
            &SupervisorError::Acp(AcpError::AgentExited),
        )
        .into_body();
        let bytes = axum::body::to_bytes(body, 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).starts_with("worker_not_ready"));
    }

    #[tokio::test]
    async fn retained_attachment_distinguishes_transient_failure_from_unconfirmed_ownership() {
        for transient in [AcpError::AttachInterrupted, AcpError::AttachTimedOut] {
            let response =
                supervisor_error_response("retained attachment failed", &transient.into());
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert!(std::str::from_utf8(&body)
                .unwrap()
                .starts_with("We could not reconnect"));
        }

        let refusal = crate::process::worker_registry::ControlAdmissionRefusal::unconfirmed(None);
        let response = supervisor_error_response(
            "retained attachment failed",
            &AcpError::RetainedRuntimeUnavailable(Box::new(refusal)).into(),
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "acp_connection_unavailable");
        assert_eq!(body["unavailability"]["cause"], "ownership_unconfirmed");
        assert!(body["message"].as_str().unwrap().contains("Restart"));
    }

    /// #4116: a peer can archive or purge the stored row after the handler's memory check; the
    /// spawn rechecks that row and refuses.
    #[tokio::test]
    #[serial_test::serial]
    async fn spawn_refuses_a_row_archived_or_purged_on_disk() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = crate::session::Instance::new("acp-4116", "/tmp/aoe-4116-acp");
        inst.source_profile = "default".into();
        inst.runtime = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.resume_intent = crate::session::ResumeIntent::Use("retained-launch-boundary".into());
        let id = inst.id.clone();
        for (stored_row, want_status, want_code) in [
            (true, StatusCode::CONFLICT, "session_archived"),
            (false, StatusCode::NOT_FOUND, ""),
        ] {
            let mut peer = inst.clone();
            peer.archive();
            crate::session::Storage::new_unwatched(&inst.source_profile)
                .unwrap()
                .update(|rows, _| {
                    *rows = if stored_row { vec![peer] } else { Vec::new() };
                    Ok(())
                })
                .unwrap();
            let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
            let response = spawn_acp(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(worker::SpawnAcpRequest {
                    recovery: None,
                    agent: None,
                    model: None,
                    additional_dirs: Vec::new(),
                    provider_env: Vec::new(),
                })),
            )
            .await
            .into_response();
            assert_eq!(response.status(), want_status, "stored_row={stored_row}");
            if stored_row {
                let body = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], want_code);
            }
            assert!(!state.acp_supervisor.is_running(&id).await);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn launch_admission_progresses_with_a_group_reader_and_queued_namespace_writer() {
        use crate::server::test_support as support;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut instance =
            crate::session::Instance::new("namespace-launch", project.path().to_str().unwrap());
        instance.source_profile = "default".into();
        instance.runtime = crate::session::View::Structured;
        instance.resume_intent =
            crate::session::ResumeIntent::Use("retained-namespace-launch".into());
        let id = instance.id.clone();
        support::seed_instances_on_disk_for_test("default", vec![instance.clone()]);
        let (launcher, launches) = support::counting_failing_launcher();
        let state = support::build_test_app_state_with_launcher(vec![instance], launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let held = state.instance_lock(&id).await.lock_owned().await;
        let mut launch = Box::pin(spawn_acp(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(worker::SpawnAcpRequest {
                recovery: None,
                agent: Some("codex".into()),
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
            })),
        ));
        assert!(futures_util::poll!(launch.as_mut()).is_pending());
        let mut group = Box::pin(crate::server::api::sessions::update_session_group(
            State(state.clone()),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            Ok(Json(crate::daemon::UpdateGroupBody::Assign {
                group: "moved".into(),
            })),
        ));
        assert!(futures_util::poll!(group.as_mut()).is_pending());
        let writer = async {
            drop(state.profile_namespace.write().await);
        };
        tokio::pin!(writer);
        assert!(futures_util::poll!(writer.as_mut()).is_pending());
        drop(held);
        let (launch, group, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(launch, group, writer)
        })
        .await
        .expect("launch must not reacquire namespace while retaining instance exclusion");
        assert_eq!(
            launch.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let group = group.into_response();
        let status = group.status();
        let body = axum::body::to_bytes(group.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(state.instances.read().await[0].group_path, "moved");
    }

    /// Whether `id`'s Retry owner is rolled back, `None` with no owner. A failed Retry keeps its
    /// rolled-back owner for the new worker's startup error.
    fn rolled_back(state: &AppState, id: &str) -> Option<bool> {
        state
            .retry_starting
            .lock()
            .unwrap()
            .get(id)
            .map(crate::server::acp_events::RetryAttempt::is_rolled_back)
    }

    fn retry_request(
    ) -> Result<Json<worker::SpawnAcpRequest>, axum::extract::rejection::JsonRejection> {
        Ok(Json(worker::SpawnAcpRequest {
            agent: Some("codex".into()),
            model: None,
            additional_dirs: Vec::new(),
            provider_env: Vec::new(),
            recovery: None,
        }))
    }

    async fn errored_retry_state_with(
        project: &std::path::Path,
        id: &str,
        launcher: crate::acp::supervisor::Launcher,
        acp_mode_id: Option<&str>,
    ) -> Arc<crate::server::state::AppState> {
        let mut inst = retry_instance(project, id, crate::session::Status::Error);
        inst.acp_mode_id = acp_mode_id.map(str::to_owned);
        stored_retry_state(inst, launcher).await
    }

    fn retry_instance(
        project: &std::path::Path,
        id: &str,
        status: crate::session::Status,
    ) -> crate::session::Instance {
        let mut inst = crate::session::Instance::new("acp-5671", project.to_str().unwrap());
        inst.id = id.into();
        inst.acp_session_id = Some("retained-conversation".into());
        inst.agent_session_id = inst.acp_session_id.clone();
        inst.source_profile = "default".into();
        inst.runtime = crate::session::View::Structured;
        inst.status = status;
        inst
    }

    async fn stored_retry_state(
        inst: crate::session::Instance,
        launcher: crate::acp::supervisor::Launcher,
    ) -> Arc<AppState> {
        use crate::server::test_support as support;
        support::seed_instances_on_disk_for_test(&inst.source_profile, vec![inst.clone()]);
        let state = support::build_test_app_state_with_launcher(vec![inst], launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        state
    }

    async fn next_change(
        changes: &mut tokio::sync::broadcast::Receiver<crate::server::push::StatusChange>,
    ) -> (crate::session::Status, crate::session::Status) {
        let change = tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
            .await
            .expect("a status change")
            .expect("status channel open");
        (change.old, change.new)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_retry_from_error_publishes_why_the_sandbox_config_is_unreadable() {
        use crate::acp::{state::StartupCause, Event};
        use crate::server::{acp_sandbox::test_support as docker, test_support as support};
        if nix::unistd::geteuid().is_root() {
            return;
        }

        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, _path) = docker::construction_runtime();
        let project = tempfile::tempdir().unwrap();
        for endpoint in ["spawn", "restart"] {
            let id = format!("unreadable-{endpoint}");
            let _hooks = docker::ConstructionHookCleanup(id.clone());
            let mut inst = retry_instance(project.path(), &id, crate::session::Status::Error);
            inst.agent_name = Some("claude".into());
            support::select_retained_for_test(&mut inst);
            let shared =
                crate::session::test_support::sandbox_needing_login(home.path(), &mut inst);
            crate::session::test_support::write_fake_shared_credential(&shared);
            let folder = format!(".claude/sandbox-v2/{id}/sessions");
            let blocked =
                crate::session::test_support::block_config_folder(home.path(), &inst, &folder);
            let (launcher, launches) = support::counting_failing_launcher();
            let state = stored_retry_state(inst, launcher).await;
            let request = Ok(Json(worker::SpawnAcpRequest {
                agent: Some("claude".into()),
                model: None,
                additional_dirs: Vec::new(),
                provider_env: Vec::new(),
                recovery: None,
            }));
            let response = if endpoint == "spawn" {
                spawn_acp(State(state.clone()), Path(id.clone()), request)
                    .await
                    .into_response()
            } else {
                restart_acp(State(state.clone()), Path(id.clone()), request)
                    .await
                    .into_response()
            };
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{endpoint}"
            );
            support::drain_runtime_work_for_test(&state).await;
            state.acp_supervisor.flush_events();

            let events = state.acp_event_store.replay_from(&id, 0).unwrap();
            let errors: Vec<_> = events
                .iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::AgentStartupError { message, cause, .. } => Some((message, cause)),
                    _ => None,
                })
                .collect();
            let expected = blocked.0.to_str().unwrap();
            assert!(
                matches!(
                    errors.as_slice(),
                    [(message, Some(StartupCause::SandboxConfigUnreadable { path, .. }))]
                        if path == expected && message.contains(expected)
                ),
                "{endpoint}: {errors:?}"
            );
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    fn failing_startup_launcher(
        agent: &'static str,
        typed: bool,
    ) -> (
        crate::acp::supervisor::Launcher,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        if !typed {
            return crate::server::test_support::counting_failing_launcher();
        }
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = launches.clone();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                Err(AcpError::AgentCliMissing {
                    agent: agent.into(),
                    message: "test launcher: agent CLI missing".into(),
                })
            })
        });
        (launcher, launches)
    }

    fn startup_failures(
        state: &AppState,
        id: &str,
    ) -> Vec<(String, Option<crate::acp::state::StartupCause>)> {
        state.acp_supervisor.flush_events();
        state
            .acp_event_store
            .replay_from(id, 0)
            .expect("read retained events")
            .iter()
            .filter_map(|stored| match stored.event.as_ref() {
                crate::acp::Event::AgentStartupError { message, cause, .. } => {
                    Some((message.clone(), cause.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retry_losing_native_store_after_handshake_persists_one_startup_error() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::supervisor::{test_support::Gate, Launcher};
        use crate::server::test_support as support;
        use crate::session::{Status, Storage};
        use std::time::Duration;

        let limit = Duration::from_secs(10);
        let project = tempfile::tempdir().unwrap();
        let diagnostic = "native session authority unavailable";
        for endpoint in ["spawn", "restart"] {
            let _app_dir = crate::session::test_support::isolate_app_dir();
            let id = format!("store-{endpoint}");
            let mut inst = retry_instance(project.path(), &id, Status::Stopped);
            inst.tool = "codex".into();
            inst.agent_name = Some("codex".into());
            support::select_retained_for_test(&mut inst);
            let gate = Gate::default();
            let entered = Arc::clone(&gate.entered);
            let open = Arc::clone(&gate.open);
            let launcher: Launcher = Arc::new(move |_, sid| {
                let entered = Arc::clone(&entered);
                let open = Arc::clone(&open);
                Box::pin(async move {
                    entered.notify_one();
                    open.notified().await;
                    let (client, producer) = AcpClient::fake_for_test(sid);
                    client.test_observe_native_ready();
                    Ok(client.with_test_owned_event_producer(producer))
                })
            });
            let state = stored_retry_state(inst, launcher).await;
            let storage = Storage::new_unwatched("default").unwrap();
            let mut launch = Box::pin(async {
                if endpoint == "spawn" {
                    spawn_acp(State(state.clone()), Path(id.clone()), retry_request())
                        .await
                        .into_response()
                } else {
                    restart_acp(State(state.clone()), Path(id.clone()), retry_request())
                        .await
                        .into_response()
                }
            });
            tokio::select! {
                response = &mut launch => panic!("{endpoint}: Retry ended before the launcher parked: {}", response.status()),
                entered = tokio::time::timeout(limit, gate.entered.notified()) => {
                    entered.expect("Retry reaches the launcher");
                }
            }
            assert_eq!(
                state.instances.read().await[0].status,
                Status::Starting,
                "{endpoint}"
            );

            // Keep the bound file and lifecycle lock intact so NativeSessionStore::load
            // reaches its strict read and wraps the parse error as NativeStoreUnavailable.
            std::fs::write(storage.sessions_path(), b"{").unwrap();
            gate.open.notify_one();

            let response = tokio::time::timeout(limit, launch)
                .await
                .expect("Retry finishes after the launcher returns");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{endpoint}: {body}"
            );
            assert_eq!(body, diagnostic, "{endpoint}");

            support::drain_runtime_work_for_test(&state).await;
            let failures = startup_failures(&state, &id);
            assert_eq!(failures.len(), 1, "{endpoint}: {failures:?}");
            assert!(
                failures[0].0.ends_with(diagnostic),
                "{endpoint}: {failures:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retry_losing_lifecycle_lock_preserves_launch_error_without_startup_event() {
        use crate::acp::supervisor::{test_support::Gate, Launcher};
        use crate::server::test_support as support;
        use crate::session::{Status, Storage};
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        let limit = Duration::from_secs(10);
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let id = "retry-lifecycle-lock-unavailable";
        let diagnostic = "test launcher: agent CLI missing";
        let mut inst = retry_instance(project.path(), id, Status::Stopped);
        inst.tool = "codex".into();
        inst.agent_name = Some("codex".into());
        support::select_retained_for_test(&mut inst);

        let gate = Gate::default();
        let entered = Arc::clone(&gate.entered);
        let open = Arc::clone(&gate.open);
        let launches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&launches);
        let launcher: Launcher = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            let entered = Arc::clone(&entered);
            let open = Arc::clone(&open);
            Box::pin(async move {
                entered.notify_one();
                open.notified().await;
                Err(AcpError::AgentCliMissing {
                    agent: "codex".into(),
                    message: diagnostic.into(),
                })
            })
        });
        let state = stored_retry_state(inst, launcher).await;
        let storage = Storage::new_unwatched("default").unwrap();
        let mut launch = Box::pin(spawn_acp(
            State(state.clone()),
            Path(id.into()),
            retry_request(),
        ));
        tokio::select! {
            response = &mut launch => panic!("Retry ended before the launcher parked: {}", response.into_response().status()),
            entered = tokio::time::timeout(limit, gate.entered.notified()) => {
                entered.expect("Retry reaches the launcher");
            }
        }
        assert_eq!(state.instances.read().await[0].status, Status::Starting);

        // Break the lock that Storage::acquire_instance_lifecycle_lock opens, not the
        // row read. Without that lock the failure report cannot establish ownership.
        let lock_path = storage
            .sessions_path()
            .with_file_name(format!(".instance-lifecycle-{id}.lock"));
        let saved_lock = lock_path.with_extension("bak");
        std::fs::rename(&lock_path, &saved_lock).unwrap();
        std::fs::create_dir(&lock_path).unwrap();
        let lock_unavailable = storage.try_acquire_instance_lifecycle_lock(id).is_err();
        gate.open.notify_one();

        let response = tokio::time::timeout(limit, launch).await;
        std::fs::remove_dir(&lock_path).unwrap();
        std::fs::rename(&saved_lock, &lock_path).unwrap();
        assert!(
            lock_unavailable,
            "the directory must prevent opening the lock"
        );
        let response = response
            .expect("Retry finishes after the launcher returns")
            .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            body,
            format!("spawn failed: acp client error: {diagnostic}")
        );

        support::drain_runtime_work_for_test(&state).await;
        let failures = startup_failures(&state, id);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_eq!(state.instances.read().await[0].status, Status::Error);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retry_retries_a_failed_startup_append_without_relaunching() {
        use crate::acp::{
            event_store::ControlKnowledge::Known, startup_claim::retry_test_gate::BlockingGate,
            state::StartupCause, Event,
        };
        use crate::server::{
            acp_events::RetryOrigin, peer::ConnectionPeer, test_support as support,
        };
        use crate::session::Status;
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use rusqlite::{Connection, Error, ErrorCode, OpenFlags, TransactionBehavior};
        use std::{sync::atomic::Ordering, time::Duration};
        use tokio::sync::broadcast::error::TryRecvError;
        use tower::ServiceExt;

        #[derive(Clone, Copy, Debug)]
        enum Fault {
            InsertOnce,
            InsertAbort,
            InsertRollback,
            GroupingUpdate,
            BeginBusy,
            BeginReadOnly,
            CommitError,
        }

        async fn assert_original_failure(response: Response, case: &str) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{case}: {body}");
            assert_eq!(
                body, "spawn failed: acp client error: test launcher: agent CLI missing",
                "{case}"
            );
        }

        let limit = Duration::from_secs(10);
        let project = tempfile::tempdir().unwrap();
        let origins = [
            (Status::Stopped, RetryOrigin::ResumedStop),
            (Status::Error, RetryOrigin::Error),
        ];
        let faults = [
            (Fault::InsertOnce, false),
            (Fault::InsertAbort, true),
            (Fault::InsertRollback, false),
            (Fault::InsertRollback, true),
            (Fault::GroupingUpdate, false),
            (Fault::GroupingUpdate, true),
            (Fault::BeginBusy, false),
            (Fault::BeginBusy, true),
            (Fault::BeginReadOnly, false),
            (Fault::BeginReadOnly, true),
            (Fault::CommitError, true),
        ];
        for ((status, origin), (fault, persistent)) in origins
            .into_iter()
            .flat_map(|origin| faults.into_iter().map(move |fault| (origin, fault)))
        {
            let case = format!("{origin:?}/{fault:?}/persistent={persistent}");
            let _app_dir = crate::session::test_support::isolate_app_dir();
            let id = "retry-append-failure";
            let mut inst = retry_instance(project.path(), id, status);
            inst.tool = "codex".into();
            inst.agent_name = Some("codex".into());
            support::select_retained_for_test(&mut inst);
            let (launcher, launches) = failing_startup_launcher("codex", true);
            let tests_grouping = matches!(fault, Fault::GroupingUpdate);
            let state = if tests_grouping {
                // The default capped test store skips transcript grouping on append.
                let store = crate::acp::event_store::EventStore::temporary_for_test(0).unwrap();
                support::seed_instances_on_disk_for_test(&inst.source_profile, vec![inst.clone()]);
                let state = support::build_test_app_state_impl_with_event_store(
                    vec![inst],
                    Vec::new(),
                    Vec::new(),
                    None,
                    Some(Arc::new(store)),
                    |_| {},
                    |supervisor| supervisor.with_launcher(launcher),
                );
                support::refresh_canonical_metadata_for_test(&state).await;
                state
            } else {
                stored_retry_state(inst, launcher).await
            };
            let store = &state.acp_event_store;
            let supervisor = &state.acp_supervisor;
            let app = support::build_router_for_test(state.clone());
            let send_retry = || {
                let mut request = Request::post(format!("/api/sessions/{id}/acp/spawn"))
                    .header("host", "127.0.0.1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"agent":"codex"}"#))
                    .unwrap();
                request
                    .extensions_mut()
                    .insert(ConnectInfo(ConnectionPeer::Tcp(
                        ([127, 0, 0, 1], 12345).into(),
                    )));
                app.clone().oneshot(request)
            };
            let assert_frontiers = |seq| {
                assert_eq!(supervisor.latest_seq(id), seq, "{case}: allocated frontier");
                assert_eq!(
                    store.highest_seq(id).unwrap(),
                    seq,
                    "{case}: durable frontier"
                );
            };
            let assert_clear_quota = || {
                assert!(
                    matches!(store.rate_limit_park(id).unwrap(), Known(None)),
                    "{case}: warm quota"
                );
                store.control_cache().invalidate_fold(id);
                assert!(
                    matches!(store.rate_limit_park(id).unwrap(), Known(None)),
                    "{case}: cold quota"
                );
            };
            let assert_settled = || async {
                assert_eq!(
                    state.instances.read().await[0].status,
                    Status::Error,
                    "{case}"
                );
                assert_eq!(rolled_back(&state, id), None, "{case}: Retry owner removed");
                assert!(supervisor.current_lease(id).is_none(), "{case}");
                assert!(!supervisor.has_unstopped_worker(id), "{case}");
            };

            let assert_grouping = |seq| {
                let grouped: bool = store
                    .hold_writer()
                    .query_row(
                        "SELECT transcript_grouping IS NOT NULL FROM acp_events
                         WHERE session_id = ?1 AND seq = ?2",
                        rusqlite::params![id, i64::try_from(seq).unwrap()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(grouped, "{case}: transcript grouping at seq {seq}");
            };
            // An empty journal can look known-clear even after a failed allocation.
            // Go through the real allocator to retain a nonempty prefix first.
            if tests_grouping {
                // A summary seeds grouping without marking the turn as having output;
                // the startup error changes that flag and writes a new grouping.
                assert!(supervisor.publish_if_seq(
                    id,
                    &Event::ConversationSummary {
                        text: "Retained history".into(),
                        summarized_until_seq: 0,
                    },
                    0,
                ));
            } else {
                assert!(supervisor.publish_notice(
                    &supervisor.notice_fence(id),
                    id,
                    "info",
                    "Retained history",
                    "A durable event before Retry",
                ));
            }
            let before = store.highest_seq(id).unwrap();
            assert!(before > 0);
            if tests_grouping {
                assert_grouping(before);
            }
            let assert_contiguous = |rows: &[crate::acp::event_store::StoredEvent], through| {
                assert!(
                    rows.iter().map(|row| row.seq).eq(1..=through),
                    "{case}: expected contiguous replay through {through}: {rows:?}"
                );
            };
            assert_contiguous(&store.replay_from(id, 0).unwrap(), before);
            assert_frontiers(before);
            assert_clear_quota();

            let mut events = state.acp_events_tx.subscribe();
            let mut contender = match fault {
                Fault::InsertOnce => {
                    store.test_fail_next_startup_append();
                    None
                }
                Fault::InsertAbort | Fault::InsertRollback => {
                    let action = if matches!(fault, Fault::InsertAbort) {
                        "ABORT"
                    } else {
                        "ROLLBACK"
                    };
                    store
                        .hold_writer()
                        .execute_batch(&format!(
                            "CREATE TEMP TRIGGER reject_startup BEFORE INSERT ON acp_events \
                             WHEN NEW.session_id = 'retry-append-failure' \
                                  AND NEW.discriminant = 'AgentStartupError' \
                             BEGIN SELECT RAISE({action}, 'injected'); END"
                        ))
                        .unwrap();
                    None
                }
                Fault::GroupingUpdate => {
                    // Reject both the normal grouping UPDATE and the fallback that
                    // would mark the already-inserted primary's grouping unknown.
                    store
                        .hold_writer()
                        .execute_batch(
                            "CREATE TEMP TRIGGER reject_startup_grouping
                             BEFORE UPDATE OF transcript_grouping ON acp_events
                             WHEN OLD.session_id = 'retry-append-failure'
                                  AND OLD.discriminant = 'AgentStartupError'
                             BEGIN SELECT RAISE(ABORT, 'injected grouping failure'); END;",
                        )
                        .unwrap();
                    None
                }
                Fault::CommitError => {
                    // The startup INSERT succeeds; only COMMIT detects the missing parent.
                    store
                        .hold_writer()
                        .execute_batch(
                            "PRAGMA foreign_keys = ON;
                             CREATE TEMP TABLE startup_parent(id INTEGER PRIMARY KEY);
                             CREATE TEMP TABLE startup_child(
                                 id INTEGER REFERENCES startup_parent(id) DEFERRABLE INITIALLY DEFERRED
                             );
                             CREATE TEMP TRIGGER fail_startup_commit AFTER INSERT ON acp_events
                             WHEN NEW.session_id = 'retry-append-failure'
                                  AND NEW.discriminant = 'AgentStartupError'
                             BEGIN INSERT INTO startup_child VALUES (1); END;",
                        )
                        .unwrap();
                    None
                }
                Fault::BeginReadOnly => None,
                Fault::BeginBusy => {
                    // The fixture's EventStore is already file-backed. Open the same
                    // database without CREATE so the contender cannot lock a new file.
                    let writer = store.hold_writer();
                    writer.busy_timeout(Duration::ZERO).unwrap();
                    let path = writer.path().expect("file-backed event store");
                    Some(
                        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                            .unwrap(),
                    )
                }
            };

            let clear_writer_fault = || match fault {
                Fault::InsertAbort | Fault::InsertRollback => store
                    .hold_writer()
                    .execute_batch("DROP TRIGGER reject_startup")
                    .unwrap(),
                Fault::GroupingUpdate => store
                    .hold_writer()
                    .execute_batch("DROP TRIGGER reject_startup_grouping")
                    .unwrap(),
                Fault::CommitError => store
                    .hold_writer()
                    .execute_batch("DROP TRIGGER fail_startup_commit")
                    .unwrap(),
                Fault::BeginReadOnly => store
                    .hold_writer()
                    .pragma_update(None, "query_only", false)
                    .unwrap(),
                Fault::BeginBusy | Fault::InsertOnce => {}
            };

            // Wait until Retry has claimed Starting and the startup primary is at
            // the writer before blocking BEGIN; do not obstruct Retry admission.
            let accepted_key = format!("{id}#accepted");
            let queue_key = format!("{id}#queue");
            let (accepted, first_write) = BlockingGate::arm(&accepted_key);
            let mut first_retry = tokio::spawn(send_retry());
            tokio::time::timeout(limit, first_write)
                .await
                .unwrap_or_else(|_| panic!("{case}: first primary reaches the writer"))
                .unwrap();
            assert_eq!(
                state.instances.read().await[0].status,
                Status::Starting,
                "{case}"
            );
            assert_eq!(
                state.retry_starting.lock().unwrap()[id].origin,
                origin,
                "{case}"
            );
            let mut lock = contender.as_mut().map(|conn| {
                let lock = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .unwrap();
                let begin = store.hold_writer().execute_batch("BEGIN IMMEDIATE");
                assert!(
                    matches!(&begin, Err(Error::SqliteFailure(error, _)) if error.code == ErrorCode::DatabaseBusy),
                    "{case}: writer's BEGIN IMMEDIATE must hit SQLITE_BUSY: {begin:?}"
                );
                lock
            });
            if matches!(fault, Fault::BeginReadOnly) {
                let writer = store.hold_writer();
                writer.pragma_update(None, "query_only", true).unwrap();
                let begin = writer.execute_batch("BEGIN IMMEDIATE");
                assert!(
                    matches!(&begin, Err(Error::SqliteFailure(error, _)) if error.code == ErrorCode::ReadOnly),
                    "{case}: writer's BEGIN IMMEDIATE must hit SQLITE_READONLY: {begin:?}"
                );
            }

            // The counter is inside the insert closure, not at transaction entry.
            let inserts = match fault {
                Fault::InsertOnce
                | Fault::InsertAbort
                | Fault::InsertRollback
                | Fault::GroupingUpdate => (1, 2),
                Fault::BeginBusy | Fault::BeginReadOnly => (0, usize::from(!persistent)),
                Fault::CommitError => (1, 1),
            };
            let response = {
                let (queued, next_write) = BlockingGate::arm(&queue_key);
                accepted.release();
                let (_no_more_writes, extra_queue) = if matches!(fault, Fault::CommitError) {
                    // A COMMIT error has no confirmed failure receipt. Catch even
                    // a second submission that would never reach the insert closure.
                    (queued, next_write)
                } else {
                    tokio::time::timeout(limit, next_write)
                        .await
                        .unwrap_or_else(|_| panic!("{case}: confirmed failure queues one retry"))
                        .unwrap();
                    assert_eq!(
                        store.test_claimed_startup_append_attempts(),
                        inserts.0,
                        "{case}"
                    );
                    assert_frontiers(before);
                    if !persistent {
                        if let Some(lock) = lock.take() {
                            lock.rollback().unwrap();
                        }
                        clear_writer_fault();
                    }
                    let (accepted, second_accepted) = BlockingGate::arm(&accepted_key);
                    queued.release();
                    tokio::time::timeout(limit, second_accepted)
                        .await
                        .unwrap_or_else(|_| panic!("{case}: second primary reaches the writer"))
                        .unwrap();

                    // Persistent BEGIN failures never enter the insert closure.
                    let no_more_writes = BlockingGate::arm(&queue_key);
                    accepted.release();
                    no_more_writes
                };
                tokio::select! {
                    result = tokio::time::timeout(limit, &mut first_retry) => result
                        .unwrap_or_else(|_| panic!("{case}: first HTTP Retry settles"))
                        .unwrap()
                        .unwrap(),
                    entered = extra_queue => panic!("{case}: unexpected additional submission: {entered:?}"),
                }
            };
            assert_original_failure(response, &case).await;
            support::drain_runtime_work_for_test(&state).await;
            supervisor.flush_events();
            assert_eq!(
                store.test_claimed_startup_append_attempts(),
                inserts.1,
                "{case}"
            );
            let through = before + u64::from(!persistent);
            assert_frontiers(through);
            let rows = store.replay_from(id, 0).unwrap();
            assert_contiguous(&rows, through);
            let primary = |event: &Event| matches!(event, Event::AgentStartupError { .. });
            assert_eq!(
                rows.iter()
                    .filter(|row| primary(row.event.as_ref()))
                    .count(),
                usize::from(!persistent),
                "{case}: durable startup diagnostics: {rows:?}"
            );
            let assert_primary = |event: &Event| {
                assert!(
                    matches!(
                        event,
                        Event::AgentStartupError {
                            message,
                            cause: Some(StartupCause::AgentCliMissing { agent }),
                            ..
                        } if agent == "codex" && message.ends_with("test launcher: agent CLI missing")
                    ),
                    "{case}: expected typed startup error: {event:?}"
                );
            };
            if !persistent {
                let row = rows.last().unwrap();
                assert_eq!(row.seq, before + 1, "{case}: durable primary sequence");
                assert_primary(row.event.as_ref());
                if tests_grouping {
                    assert_grouping(row.seq);
                }
            } else {
                assert!(
                    state.acp_control_cache.start_error(id).is_none(),
                    "{case}: unacknowledged startup error must not be cached"
                );
            }
            assert_clear_quota();

            let mut live_primaries = 0;
            loop {
                match events.try_recv() {
                    Ok(frame) if frame.session_id == id => match frame.event.as_ref() {
                        Event::SessionNotice { title, .. } if title == "Event storage failed" => {
                            panic!(
                                "{case}: failed primary broadcast a synthetic notice: {frame:?}"
                            );
                        }
                        event if primary(event) => {
                            assert_eq!(frame.seq, before + 1, "{case}: live primary sequence");
                            assert_primary(event);
                            live_primaries += 1;
                        }
                        _ => {}
                    },
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(error) => panic!("{case}: cannot inspect Retry broadcasts: {error}"),
                }
            }
            assert_eq!(live_primaries, usize::from(!persistent), "{case}");
            assert_eq!(launches.load(Ordering::SeqCst), 1, "{case}");
            assert_settled().await;

            // Only remove persistent faults after observing Error and the retired
            // owner, then prove a fresh HTTP Retry can reach its own launcher.
            if let Some(lock) = lock {
                lock.rollback().unwrap();
            }
            if persistent {
                clear_writer_fault();
            }
            let response = tokio::time::timeout(limit, send_retry())
                .await
                .unwrap_or_else(|_| panic!("{case}: second ordinary HTTP Retry settles"))
                .unwrap();
            assert_original_failure(response, &case).await;
            support::drain_runtime_work_for_test(&state).await;
            supervisor.flush_events();
            assert_eq!(launches.load(Ordering::SeqCst), 2, "{case}");
            assert_eq!(
                store.test_claimed_startup_append_attempts(),
                inserts.1 + 1,
                "{case}"
            );
            assert_frontiers(through + 1);
            let rows = store.replay_from(id, 0).unwrap();
            assert_contiguous(&rows, through + 1);
            assert_primary(rows.last().unwrap().event.as_ref());
            if tests_grouping && persistent {
                assert_grouping(through + 1);
            }
            assert_settled().await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retry_renamed_during_starting_persists_one_startup_error() {
        use crate::acp::state::StartupCause;
        use crate::acp::supervisor::{test_support::Gate, Launcher};
        use crate::daemon::RenameSessionBody;
        use crate::server::{api::sessions::rename_session, test_support as support};
        use crate::session::{Status, Storage};
        use std::time::Duration;

        let limit = Duration::from_secs(10);
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let id = "renamed-retry".to_owned();
        let title = "renamed during Retry";
        let diagnostic = "test launcher: agent CLI missing";
        let mut inst = retry_instance(project.path(), &id, Status::Stopped);
        inst.tool = "codex".into();
        inst.agent_name = Some("codex".into());
        support::select_retained_for_test(&mut inst);

        let gate = Gate::default();
        let entered = Arc::clone(&gate.entered);
        let open = Arc::clone(&gate.open);
        let launcher: Launcher = Arc::new(move |_, _| {
            let entered = Arc::clone(&entered);
            let open = Arc::clone(&open);
            Box::pin(async move {
                entered.notify_one();
                open.notified().await;
                Err(AcpError::AgentCliMissing {
                    agent: "codex".into(),
                    message: diagnostic.into(),
                })
            })
        });
        let state = stored_retry_state(inst, launcher).await;
        let storage = Storage::new_unwatched("default").unwrap();
        let mut launch = Box::pin(spawn_acp(
            State(state.clone()),
            Path(id.clone()),
            retry_request(),
        ));
        tokio::select! {
            response = &mut launch => panic!("Retry ended before the launcher parked: {}", response.into_response().status()),
            entered = tokio::time::timeout(limit, gate.entered.notified()) => {
                entered.expect("Retry reaches the launcher");
            }
        }
        assert_eq!(state.instances.read().await[0].status, Status::Starting);
        let before = storage.load_instances_complete().unwrap();
        assert!(before[0].lifecycle_reservation.is_none());
        let generation = before[0].lifecycle_generation;
        let lease = state
            .acp_supervisor
            .current_lease(&id)
            .expect("Starting lease");

        let rename = tokio::time::timeout(
            limit,
            rename_session(
                State(state.clone()),
                Path(id.clone()),
                Default::default(),
                Ok(Json(RenameSessionBody {
                    title: Some(title.into()),
                    group: None,
                    profile: None,
                    rename_branch: false,
                    cli: None,
                })),
            ),
        )
        .await
        .expect("title-only rename finishes while the launcher is parked")
        .into_response();
        assert_eq!(rename.status(), StatusCode::OK);
        let renamed = storage.load_instances_complete().unwrap();
        assert_eq!(renamed[0].title, title);
        assert_eq!(renamed[0].lifecycle_generation, generation);
        assert_eq!(
            state.acp_supervisor.current_lease(&id).as_ref(),
            Some(&lease)
        );
        assert!(!lease.cancellation().is_cancelled());
        gate.open.notify_one();

        let response = tokio::time::timeout(limit, launch)
            .await
            .expect("Retry finishes after the launcher returns")
            .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            body,
            format!("spawn failed: acp client error: {diagnostic}")
        );

        support::drain_runtime_work_for_test(&state).await;
        let failures = startup_failures(&state, &id);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].0.ends_with(diagnostic), "{failures:?}");
        assert_eq!(
            failures[0].1,
            Some(StartupCause::AgentCliMissing {
                agent: "codex".into(),
            })
        );
        assert_eq!(storage.load_instances_complete().unwrap()[0].title, title);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_deferred_enable_reports_one_startup_error_with_its_cause() {
        use crate::acp::state::StartupCause;
        use crate::server::test_support as support;
        use std::sync::atomic::Ordering;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        let project = tempfile::tempdir().unwrap();
        let project = project.path().canonicalize().unwrap();
        for typed in [false, true] {
            let mut row = crate::session::Instance::new("failed-enable", project.to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.agent_name = Some("claude".into());
            row.runtime = crate::session::View::Terminal;
            let id = row.id.clone();
            let (launcher, launches) = failing_startup_launcher("claude", typed);
            let state = support::build_test_app_state_with_launcher(vec![row], launcher);
            support::seed_native_rows_for_test(&state).await;

            let response = acp_enable(State(state.clone()), Path(id.clone()))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK, "typed={typed}");
            support::drain_runtime_work_for_test(&state).await;

            assert_eq!(launches.load(Ordering::SeqCst), 1, "typed={typed}");
            assert_eq!(
                state.instances.read().await[0].runtime,
                crate::session::View::Structured
            );
            let failures = startup_failures(&state, &id);
            assert_eq!(failures.len(), 1, "typed={typed}: {failures:?}");
            assert!(failures[0].0.contains("test launcher"), "{failures:?}");
            assert_eq!(
                failures[0].1,
                typed.then(|| StartupCause::AgentCliMissing {
                    agent: "claude".into()
                }),
                "typed={typed}",
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_unreadable_config_error_is_published_before_the_next_launch_starts() {
        use crate::acp::event_store::StoredEvent;
        use crate::acp::state::StartupCause;
        use crate::server::acp_events::retry_test_gate::{fail_next_preparation, RevertGate};
        use crate::server::{managed::with_managed, test_support as support};
        use crate::session::Status;

        fn unreadable(path: &str) -> anyhow::Error {
            crate::session::SandboxConfigUnreadable {
                path: path.into(),
                repair: None,
            }
            .into()
        }

        fn config_errors(events: &[StoredEvent]) -> Vec<(u64, &str)> {
            events
                .iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    crate::acp::Event::AgentStartupError {
                        cause: Some(StartupCause::SandboxConfigUnreadable { path, .. }),
                        ..
                    } => Some((stored.seq, path.as_str())),
                    _ => None,
                })
                .collect()
        }

        async fn response_body(response: Response) -> (StatusCode, axum::body::Bytes) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, body)
        }

        async fn assert_unreadable(response: Response, id: &str, path: &str) {
            let (status, body) = response_body(response).await;
            let body = String::from_utf8_lossy(&body);
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{id}: {body}");
            assert!(
                body.contains(&unreadable(path).to_string()),
                "{id}: expected unreadable config {path}: {body}"
            );
        }

        let limit = std::time::Duration::from_secs(10);
        for (id, status, gate_suffix, restart) in [
            ("retry-7952-e", Status::Error, "#unreadable", false),
            ("retry-7952-s", Status::Stopped, "", false),
            ("retry-7952-r", Status::Stopped, "", true),
        ] {
            with_managed(|scope| {
                Box::pin(async move {
                    let project = scope.tempdir();
                    let mut inst = retry_instance(project.path(), id, status);
                    inst.source_profile = "test".into();
                    inst.tool = "codex".into();
                    inst.agent_name = Some("codex".into());
                    support::select_retained_for_test(&mut inst);
                    let selected = inst.acp_session_id.clone().unwrap();
                    support::seed_instances_on_disk_for_test("test", vec![inst]);
                    let state = scope.state.clone();
                    support::accept_runtime_read_cache_for_test(&state).await;
                    let (config, native) = scope.native_peer(
                        project.path().into(),
                        "codex",
                        "codex",
                        move |request| {
                            let result = match request["method"].as_str().unwrap() {
                                "initialize" => serde_json::json!({
                                    "protocolVersion": 1, "agentCapabilities": {"loadSession": true}
                                }),
                                "session/load" => {
                                    assert_eq!(request["params"]["sessionId"], selected);
                                    serde_json::json!({})
                                }
                                other => panic!("{id}: unexpected Native request: {other}"),
                            };
                            Some(serde_json::json!({
                                "jsonrpc": "2.0", "id": request["id"], "result": result
                            }))
                        },
                    );
                    let worker_events = scope.bind_external_launch(id, config);
                    fail_next_preparation(id, || unreadable("/first"));
                    fail_next_preparation(id, || unreadable("/second"));
                    let launch = |restart: bool| {
                        let state = State(state.clone());
                        async move {
                            let id = Path(id.to_owned());
                            if restart {
                                restart_acp(state, id, retry_request())
                                    .await
                                    .into_response()
                            } else {
                                spawn_acp(state, id, retry_request()).await.into_response()
                            }
                        }
                    };
                    let (gate, parked) = RevertGate::arm(&format!("{id}{gate_suffix}"));
                    let first = tokio::spawn(launch(restart));
                    tokio::time::timeout(limit, parked)
                        .await
                        .expect("the first failure parks")
                        .unwrap();
                    assert!(
                        state.instance_lock(id).await.try_lock().is_err(),
                        "{id}: the failed launch holds the instance lock"
                    );
                    let first = if restart {
                        // Spawn refuses while Restart owns its request claim, even before the lock.
                        let response = tokio::time::timeout(limit, first).await.unwrap().unwrap();
                        assert_unreadable(response, id, "/first").await;
                        None
                    } else {
                        Some(first)
                    };

                    let (next_gate, next_parked) = RevertGate::arm(&format!("{id}#prepare"));
                    let second = launch(false);
                    tokio::pin!(second);
                    tokio::select! {
                        biased;
                        response = &mut second => {
                            let (status, body) = response_body(response).await;
                            panic!("{id}: spawn did not wait: {status}: {}", String::from_utf8_lossy(&body));
                        }
                        _ = std::future::ready(()) => {}
                    }
                    gate.release();
                    if let Some(first) = first {
                        let response = tokio::time::timeout(limit, first).await.unwrap().unwrap();
                        assert_unreadable(response, id, "/first").await;
                    }
                    tokio::select! {
                        response = &mut second => {
                            let (status, body) = response_body(response).await;
                            panic!("{id}: second spawn did not prepare: {status}: {}", String::from_utf8_lossy(&body));
                        }
                        parked = tokio::time::timeout(limit, next_parked) => {
                            parked.expect("the second spawn reaches preparation").unwrap();
                        }
                    }
                    state.acp_supervisor.flush_events();
                    let events = state.acp_event_store.replay_from(id, 0).unwrap();
                    let errors = config_errors(&events);
                    let [(first_seq, "/first")] = errors.as_slice() else {
                        panic!("{id}: first error must be durable before preparation: {errors:?}");
                    };
                    next_gate.release();
                    let response = tokio::time::timeout(limit, second).await.unwrap();
                    assert_unreadable(response, id, "/second").await;
                    assert!(native.requests().is_empty(), "{id}: both failures precede Native");

                    let response = tokio::time::timeout(limit, launch(false)).await.unwrap();
                    let (status, body) = response_body(response).await;
                    assert!(
                        status.is_success(),
                        "{id}: third launch: {status}: {}",
                        String::from_utf8_lossy(&body)
                    );
                    let worker = state
                        .acp_supervisor
                        .current_lease(id)
                        .expect("worker installed");
                    let client = scope.observe_external_resume(id.to_owned(), worker_events).await;
                    client.ready().await;
                    assert_eq!(client.lease, worker, "{id}");
                    assert_eq!(native.requests(), ["initialize", "session/load"], "{id}");

                    // A matching Spawn on the attested worker is a no-op, not another preparation.
                    let live = tokio::time::timeout(limit, launch(false)).await.unwrap();
                    let (status, body) = response_body(live).await;
                    assert_eq!(status, StatusCode::OK, "{id}: {}", String::from_utf8_lossy(&body));
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                        serde_json::json!({"session_id": id, "agent": "codex", "status": "running"})
                    );
                    assert_eq!(native.requests(), ["initialize", "session/load"], "{id}");
                    assert_eq!(
                        state.acp_supervisor.current_lease(id).as_ref(),
                        Some(&worker),
                        "{id}"
                    );
                    state.acp_supervisor.flush_events();
                    let events = state.acp_event_store.replay_from(id, 0).unwrap();
                    let errors = config_errors(&events);
                    assert!(
                        matches!(
                            errors.as_slice(),
                            [(seq, "/first"), (second_seq, "/second")] if seq == first_seq && second_seq > seq
                        ),
                        "{id}: {errors:?}"
                    );
                    client.shutdown().await.unwrap();
                })
            })
            .await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_disconnected_retry_settles_its_own_launch_failure() {
        use crate::server::acp_events::retry_test_gate::RevertGate;
        use crate::session::Status::{Error, Starting};
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let id = "retry-gone";
        let missing = project.path().join("missing");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = launches.clone();
        let launcher = Arc::new(move |mut config: crate::acp::acp_client::SpawnConfig, id| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            config.cwd.clone_from(&missing);
            crate::acp::acp_client::AcpClient::spawn(config, id)
        });
        let state = errored_retry_state_with(project.path(), id, launcher, None).await;
        let mut changes = state.status_tx.subscribe();
        let (gate, preparing) = RevertGate::arm(&format!("{id}#prepare"));
        let mut launch = Box::pin(spawn_acp(
            State(state.clone()),
            Path(id.into()),
            retry_request(),
        ));
        tokio::select! {
            response = &mut launch => panic!("launch ended before preparation: {}", response.into_response().status()),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), preparing) => {
                result.expect("launch reaches its preparation").expect("gate open");
            }
        }

        drop(launch);
        drop(gate);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.runtime.work.drain(),
        )
        .await
        .expect("disconnected launch finishes");
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(next_change(&mut changes).await, (Error, Starting));
        assert_eq!(next_change(&mut changes).await, (Starting, Error));
        assert_eq!(state.instances.read().await[0].status, Error);
        let stored = crate::server::test_support::load_instances_from_disk_for_test("default");
        let row = stored.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.acp_session_id.as_deref(), Some("retained-conversation"));
        assert!(row.require_resolved_acp_selection().is_ok());
    }

    /// #5921: a status read that scans while an install holds its provisional cutoff and applies
    /// after the final one is written leaves the Retry's Starting, and its owner, alone: the scan
    /// found no status evidence, which is not a seq newer than the cutoff.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_scan_inside_the_retire_fence_leaves_starting() {
        use crate::acp::Event;
        use crate::server::acp_events::retry_test_gate::RevertGate;
        use crate::session::Status::{Error, Starting};
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        // (case, the status read, whether the attempt is rolled back, the retired worker's last
        // event)
        for (case, seed, rolled, last) in [
            (
                "lag",
                false,
                false,
                Event::Stopped {
                    reason: "end_turn".into(),
                    initiator: None,
                },
            ),
            (
                "seed",
                true,
                false,
                Event::Stopped {
                    reason: "end_turn".into(),
                    initiator: None,
                },
            ),
            (
                "rolled-back",
                false,
                true,
                Event::startup_error("adapter exited"),
            ),
        ] {
            let id = format!("sess-5921-fence-{case}");
            let launcher = crate::server::test_support::succeeding_launcher();
            let state = errored_retry_state_with(project.path(), &id, launcher, None).await;
            state
                .acp_supervisor
                .publish_user_prompt(&id, "previous turn".into())
                .await;
            let seq = state.acp_supervisor.latest_seq(&id) + 1;
            state
                .acp_event_store
                .record(
                    &id,
                    seq,
                    &last,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            state.acp_supervisor.hydrate_seqs([(id.clone(), seq)]);
            let mut changes = state.status_tx.subscribe();
            let (install, installing) = RevertGate::arm(&format!("{id}#retire"));
            let mut launch = Box::pin(spawn_acp(
                State(state.clone()),
                Path(id.clone()),
                retry_request(),
            ));
            tokio::select! {
                response = &mut launch => panic!("{case}: launch ended before the gate: {}", response.into_response().status()),
                parked = tokio::time::timeout(std::time::Duration::from_secs(10), installing) => {
                    parked.expect("the install reaches the gate").expect("gate open");
                }
            }
            assert_eq!(next_change(&mut changes).await, (Error, Starting), "{case}");
            let (epoch, fence) = state.acp_supervisor.retired_through(&id).expect("a fence");
            assert_eq!(fence, u64::MAX, "{case}: the provisional cutoff");
            if rolled {
                crate::server::acp_events::RetryAttempt::mark_rolled_back_for_test(
                    &state.retry_starting,
                    &id,
                );
            }

            let (read, scanned) = RevertGate::arm(&format!("{id}#evidence"));
            let status_read = tokio::spawn({
                let state = state.clone();
                let id = id.clone();
                async move {
                    if seed {
                        crate::server::acp_reconciler::seed_in_flight_status(&state, &id).await;
                    } else {
                        crate::server::acp_events::recover_structured_unread_after_lag(
                            &state.instances,
                            &state.session_service,
                            &state.instance_locks,
                            crate::file_watch::FileWatchService::noop(),
                            &state.status_tx,
                            &state.retry_starting,
                            &state.boot_seeds,
                        )
                        .await;
                    }
                }
            });
            tokio::time::timeout(std::time::Duration::from_secs(10), scanned)
                .await
                .expect("the status read scans")
                .expect("gate open");
            install.release();
            let response = launch.await.into_response();
            assert!(
                response.status().is_success(),
                "{case}: {}",
                response.status()
            );
            let (now_epoch, cutoff) = state.acp_supervisor.retired_through(&id).expect("a cutoff");
            assert!(
                now_epoch == epoch && cutoff != u64::MAX,
                "{case}: the final cutoff is written: {cutoff}"
            );
            read.release();
            status_read.await.unwrap();

            // Every change the status read makes is sent before it returns.
            assert!(
                changes.try_recv().is_err(),
                "{case}: the status read moved the row"
            );
            assert_eq!(state.instances.read().await[0].status, Starting, "{case}");
            assert_eq!(
                rolled_back(&state, &id),
                Some(rolled),
                "{case}: the owner survives"
            );
        }
    }

    /// #4116: a peer archive committed while the `before_session` hook runs (after the handler's
    /// recheck) still refuses the launch, on both the spawn and the agent-switch endpoint.
    #[tokio::test]
    #[serial_test::serial]
    async fn launch_refuses_a_row_archived_while_the_before_session_hook_runs() {
        use crate::server::test_support as support;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let barrier = tempfile::tempdir().unwrap();
        for endpoint in ["spawn", "switch"] {
            let hook = support::install_blocking_before_session_hook(barrier.path(), endpoint);
            let mut inst =
                crate::session::Instance::new("acp-4116-hook", barrier.path().to_str().unwrap());
            inst.id = format!("sess-4116-hook-{endpoint}");
            inst.source_profile = "default".into();
            inst.runtime = crate::session::View::Structured;
            inst.status = crate::session::Status::Idle;
            inst.resume_intent = crate::session::ResumeIntent::Use("retained-hook-boundary".into());
            let id = inst.id.clone();
            let profile = inst.source_profile.clone();
            support::seed_instances_on_disk_for_test(&profile, vec![inst.clone()]);
            let (launcher, launches) = support::counting_failing_launcher();
            let state = support::build_test_app_state_with_launcher(vec![inst], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;

            let handler = tokio::spawn({
                let state = Arc::clone(&state);
                let id = id.clone();
                async move {
                    if endpoint == "spawn" {
                        spawn_acp(
                            State(state),
                            Path(id),
                            Ok(Json(worker::SpawnAcpRequest {
                                recovery: None,
                                agent: None,
                                model: None,
                                additional_dirs: Vec::new(),
                                provider_env: Vec::new(),
                            })),
                        )
                        .await
                        .into_response()
                    } else {
                        switch_acp_agent(
                            State(state),
                            Path(id),
                            Ok(Json(crate::acp::protocol::SwitchAgentRequest {
                                target: "codex".to_string(),
                                model: None,
                                reason: None,
                            })),
                        )
                        .await
                        .into_response()
                    }
                }
            });
            let archived =
                support::archive_while_hook_waits(&hook, &profile, |row| row.id == id).await;
            let response = handler.await.unwrap();

            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(
                archived,
                "{endpoint}: before_session hook did not run: {status} {body}"
            );
            assert_eq!(status, StatusCode::CONFLICT, "{endpoint}: {body}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"], "session_archived", "{endpoint}");
            assert_eq!(
                launches.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{endpoint}: launched"
            );
            assert!(!state.acp_supervisor.is_running(&id).await, "{endpoint}");
        }
    }

    /// #3650: endpoints that tear the worker down wait for an in-flight
    /// submission, or `send_turn` would respawn the worker they stop.
    #[tokio::test]
    #[serial_test::serial]
    async fn worker_stopping_acp_endpoints_wait_for_an_in_flight_submission() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        let project = tempfile::tempdir().unwrap();
        use std::time::Duration;

        for which in ["shutdown", "switch", "disable"] {
            let mut inst =
                crate::session::Instance::new("acp-3650", project.path().to_str().unwrap());
            inst.id = format!("sess-3650-acp-{which}");
            inst.source_profile = "default".into();
            inst.runtime = crate::session::View::Structured;
            inst.status = crate::session::Status::Idle;
            inst.acp_load_session_capable = Some(true);
            inst.command = "sleep 60".into();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
                crate::tmux::Session::generate_name(&inst.id, &inst.title),
            );
            let id = inst.id.clone();
            if which == "disable" {
                crate::session::Storage::new_unwatched(&inst.source_profile)
                    .unwrap()
                    .update(|rows, _| {
                        rows.push(inst.clone());
                        Ok(())
                    })
                    .unwrap();
            } else {
                crate::server::test_support::seed_instances_on_disk_for_test(
                    &inst.source_profile,
                    vec![inst.clone()],
                );
            }
            // A real switch launch dials the host's `codex-acp`, if any, for up to 10s.
            let (launcher, _) = crate::server::test_support::counting_failing_launcher();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![inst],
                launcher,
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let delivering = state.session_service.prompt_submission(&id).await;
            let mut claims = state.session_service.watch_submission_claims();
            let handler = {
                let (state, id) = (State(Arc::clone(&state)), Path(id.clone()));
                async move {
                    match which {
                        "shutdown" => {
                            shutdown_acp(state, id, axum::extract::Query(Default::default()))
                                .await
                                .into_response()
                        }
                        "switch" => switch_acp_agent(
                            state,
                            id,
                            Ok(Json(crate::acp::protocol::SwitchAgentRequest {
                                target: "codex".to_string(),
                                model: None,
                                reason: None,
                            })),
                        )
                        .await
                        .into_response(),
                        _ => acp_disable(state, id, Default::default())
                            .await
                            .into_response(),
                    }
                }
            };
            tokio::pin!(handler);
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    claim = claims.recv() => {
                        assert_eq!(claim.expect("contender reached claim"), id, "{which}");
                    }
                    response = &mut handler => panic!(
                        "{which} answered before claiming submission exclusion: {}",
                        response.status(),
                    ),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{which} must reach the held submission claim"));
            assert!(futures_util::poll!(&mut handler).is_pending(), "{which}");

            drop(delivering);
            let response = tokio::time::timeout(Duration::from_secs(10), handler)
                .await
                .unwrap_or_else(|_| panic!("{which} must finish once the submission releases"));
            if which == "disable" {
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "disable: {}",
                    String::from_utf8_lossy(&body)
                );
                let instances = state.instances.read().await;
                let inst = instances.iter().find(|inst| inst.id == id).unwrap();
                assert_eq!(inst.acp_load_session_capable, None);
            }
        }
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_handoff_rejects_an_acp_identity_changed_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let _path = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let _home = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path().to_path_buf()),
            ("CLAUDE_CONFIG_DIR", temp.path().join(".claude")),
        ]);
        let profile = "handoff-cas";
        let sid = "11111111-1111-4111-8111-111111111111";
        let storage = crate::session::Storage::new_unwatched(profile).unwrap();
        for changed in [Some("22222222-2222-4222-8222-222222222222"), None] {
            let mut inst = crate::session::Instance::new("handoff", temp.path().to_str().unwrap());
            inst.source_profile = profile.into();
            inst.tool = "claude".into();
            inst.command = "claude".into();
            inst.agent_name = Some("claude-agent-acp".into());
            inst.resume_binding = Some(inst.asserted_resume_binding(sid, None).unwrap());
            inst.resume_intent = crate::session::ResumeIntent::Use(sid.into());
            inst.runtime = crate::session::View::Structured;
            inst.acp_session_id = Some(sid.into());
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
            inst.acp_session_id = changed.map(str::to_owned);
            storage
                .update(|rows, _| {
                    *rows = vec![inst.clone()];
                    Ok(())
                })
                .unwrap();

            let response = acp_disable(State(state.clone()), Path(id.clone()), Default::default())
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let rows = storage.load().unwrap();
            let row = rows.iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.runtime, crate::session::View::Structured);
            assert_eq!(row.acp_session_id.as_deref(), changed);
            assert_eq!(
                state.instances.read().await[0].runtime,
                crate::session::View::Structured
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn contended_handoff_keeps_the_old_identity_visible_until_commit() {
        use anyhow::Context as _;
        use futures_util::FutureExt as _;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "handoff-contention";
        let project = tempfile::tempdir().unwrap();
        let mut inst = crate::session::Instance::new("handoff", project.path().to_str().unwrap());
        inst.tool = "shell".into();
        inst.command = "sleep 60".into();
        inst.source_profile = profile.into();
        inst.runtime = crate::session::View::Structured;
        inst.acp_session_id = Some("original-acp".into());
        inst.agent_session_id = Some("native-preserved".into());
        let id = inst.id.clone();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&id, &inst.title),
        );
        let expected = inst.conversation_state();
        let mut other = crate::session::Instance::new("other", "/tmp/other");
        other.source_profile = profile.into();
        other.runtime = crate::session::View::Structured;
        let other_id = other.id.clone();
        let rows = vec![inst, other];
        let storage = crate::session::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|all, _| {
                *all = rows.clone();
                Ok(())
            })
            .unwrap();
        let state = terminal_handoff_test_state(rows, temp.path());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let (contended_tx, contended_rx) = tokio::sync::oneshot::channel();
        let _contention = storage.observe_shared_lock_contention_for_test(contended_tx);
        let listener = tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut holder = None;
        let mut handler = None;
        let probe = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.acp_events_tx.receiver_count() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .context("event listener subscribes")?;
            holder = Some(tokio::task::spawn_blocking(move || {
                storage.update(|_, _| {
                    _ = entered_tx.send(());
                    _ = release_rx.recv_timeout(Duration::from_secs(10));
                    Ok(())
                })
            }));
            entered_rx
                .await
                .context("profile holder enters its exclusive flock")?;
            handler = Some(tokio::spawn({
                let state = state.clone();
                let id = id.clone();
                async move {
                    acp_disable(State(state), Path(id), Default::default())
                        .await
                        .into_response()
                }
            }));
            tokio::time::timeout(Duration::from_secs(2), contended_rx)
                .await
                .context("handoff reaches the exact profile shared flock")?
                .context("shared-flock observer remains registered")?;
            for (seq, event) in [
                crate::acp::Event::AcpSessionAssigned {
                    acp_session_id: "late".into(),
                    connection_ready: false,
                    native_subject: None,
                },
                crate::acp::Event::SessionContextReset {
                    reason: "late".into(),
                },
                crate::acp::Event::SessionCleared,
            ]
            .into_iter()
            .enumerate()
            {
                state
                    .acp_events_tx
                    .send(crate::server::AcpBroadcastFrame::from_qualified(
                        id.clone(),
                        seq as u64 + 1,
                        Arc::new(event),
                        &crate::acp::event_sender::EventMetadata::history(),
                        None,
                        None,
                        None,
                    ))
                    .map_err(|_| anyhow::anyhow!("late-frame listener remains available"))?;
            }
            let accessible = tokio::time::timeout(Duration::from_secs(2), async {
                let rows = state.instances.read().await;
                let observed_sid = rows
                    .iter()
                    .find(|row| row.id == id)
                    .map(|row| row.acp_session_id.clone());
                drop(rows);
                let mut rows = state.instances.write().await;
                let edited = if let Some(other) = rows.iter_mut().find(|row| row.id == other_id) {
                    other.title = "edited during contention".into();
                    true
                } else {
                    false
                };
                (observed_sid, edited)
            })
            .await
            .context("storage contention leaves the global instance cache accessible")?;
            Ok::<_, anyhow::Error>((accessible, !handler.as_ref().unwrap().is_finished()))
        })
        .catch_unwind()
        .await;

        _ = release_tx.send(());
        let held = match holder {
            Some(holder) => Some(holder.await),
            None => None,
        };
        let (handled, handler_timed_out) = match handler {
            Some(mut handler) => {
                match tokio::time::timeout(Duration::from_secs(10), &mut handler).await {
                    Ok(result) => (Some(result), false),
                    Err(_) => (Some(handler.await), true),
                }
            }
            None => (None, false),
        };
        let drained = std::panic::AssertUnwindSafe(async {
            let gate = crate::server::acp_events::pause_assignment_listener_for_test(&other_id, 1);
            state
                .acp_events_tx
                .send(crate::server::AcpBroadcastFrame::from_qualified(
                    other_id.clone(),
                    1,
                    Arc::new(crate::acp::Event::AcpSessionAssigned {
                        acp_session_id: "drained".into(),
                        connection_ready: false,
                        native_subject: None,
                    }),
                    &crate::acp::event_sender::EventMetadata::history(),
                    None,
                    None,
                    None,
                ))
                .map_err(|_| anyhow::anyhow!("listener accepts the post-handoff drain fence"))?;
            tokio::time::timeout(Duration::from_secs(2), gate.arrived)
                .await
                .context("listener receives the post-handoff drain fence")??;
            gate.release
                .send(())
                .map_err(|_| anyhow::anyhow!("listener remains alive until fence release"))?;
            tokio::time::timeout(Duration::from_secs(2), gate.applied)
                .await
                .context("listener consumes the handoff's preceding late frames")??;
            Ok::<_, anyhow::Error>(())
        })
        .catch_unwind()
        .await;
        listener.abort();
        _ = listener.await;

        let response = match handled {
            Some(Ok(response)) => {
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                Some((status, body))
            }
            Some(Err(error)) => panic!("handoff handler failed after joined cleanup: {error}"),
            None => None,
        };
        let ((observed_sid, edited), still_waiting) = match probe {
            Ok(Ok(observation)) => observation,
            Ok(Err(error)) => {
                panic!("contention probe failed: {error:#}; response={response:?}; holder={held:?}")
            }
            Err(panic) => std::panic::resume_unwind(panic),
        };
        held.expect("profile holder started")
            .expect("profile holder joined")
            .expect("profile holder update completed");
        let (status, body) = response.expect("handoff handler started");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert!(
            !handler_timed_out,
            "handoff completes within its existing deadline"
        );
        assert_eq!(observed_sid, Some(Some("original-acp".into())));
        assert!(
            edited,
            "the other cached row remains editable during storage contention"
        );
        assert!(
            still_waiting,
            "handoff cannot finish while its profile flock is held"
        );
        match drained {
            Ok(result) => result.expect("listener drained before cleanup"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
        let assert_committed = |rows: &[crate::session::Instance]| {
            let row = rows.iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.runtime, crate::session::View::Terminal);
            assert_eq!(row.acp_session_id, None);
            assert!(expected.matches(row));
        };
        assert_committed(&state.instances.read().await);
        assert_committed(
            &crate::session::Storage::new_unwatched(profile)
                .unwrap()
                .load()
                .unwrap(),
        );
    }

    /// Shared by the agent switch and the selector picks: names the operation,
    /// stops the worker, and answers 500.
    #[tokio::test]
    #[serial_test::serial]
    async fn persist_failure_names_the_operation_and_stops_the_worker() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(vec![]);
        state.acp_supervisor.test_insert_worker("sess").await;
        let lease = state.acp_supervisor.current_lease("sess").unwrap();
        let cause = anyhow::anyhow!("disk full");
        let registry = crate::process::worker_registry::try_registry_lock("sess")
            .unwrap()
            .unwrap();
        let resp = persist_failure_response(&state, "sess", &lease, "agent switch", &cause);
        tokio::pin!(resp);
        assert!(futures_util::poll!(resp.as_mut()).is_pending());
        drop(registry);
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), resp)
            .await
            .expect("persistence failure retires the captured worker after registry contention");

        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("persist_failed") && body.contains("agent switch"));
        assert!(body.contains("disk full") && body.contains("worker was stopped"));
        assert_eq!(
            state.acp_supervisor.worker_state("sess").await,
            crate::daemon::AcpWorkerState::Absent
        );
    }

    /// A Retry from a Stopped row shows `Starting` through either handler, and its failed
    /// launch leaves a durable diagnostic, moves the row to `Error` and notifies once.
    /// It does not create Native boot evidence. A dormant Retry shows no `Starting`.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_retry_from_stopped_shows_starting_then_errors_through_the_handlers() {
        use crate::acp::state::StartupCause;
        use crate::server::test_support as support;
        use crate::session::Status::{Error, Idle, Starting, Stopped};
        use std::sync::atomic::Ordering;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();

        for (restart, dormant, typed) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
            (true, false, true),
        ] {
            let id = format!("sess-5977-{restart}-{dormant}-{typed}");
            let mut inst =
                retry_instance(project.path(), &id, if dormant { Idle } else { Stopped });
            inst.tool = "codex".into();
            inst.agent_name = Some("codex".into());
            support::select_retained_for_test(&mut inst);
            if dormant {
                inst.mark_idle_dormant();
            }
            let (launcher, launches) = failing_startup_launcher("codex", typed);
            let state = stored_retry_state(inst, launcher).await;
            let listener =
                tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while state.acp_events_tx.receiver_count() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("listener subscribes before the launch");
            let mut changes = state.status_tx.subscribe();
            let response = if restart {
                Box::pin(restart_acp(
                    State(state.clone()),
                    Path(id.clone()),
                    retry_request(),
                ))
                .await
                .into_response()
            } else {
                Box::pin(spawn_acp(
                    State(state.clone()),
                    Path(id.clone()),
                    retry_request(),
                ))
                .await
                .into_response()
            };
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{id}: {body:?}");
            assert!(
                String::from_utf8_lossy(&body).contains("test launcher"),
                "{id}: {body:?}"
            );

            let mut sent = Vec::new();
            loop {
                let change =
                    tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
                        .await
                        .expect("a status change")
                        .expect("status channel open");
                let error = change.new == Error;
                sent.push(change);
                if error {
                    break;
                }
            }
            support::drain_runtime_work_for_test(&state).await;
            while let Ok(change) = changes.try_recv() {
                sent.push(change);
            }
            listener.abort();
            assert!(listener.await.unwrap_err().is_cancelled());

            let failures = startup_failures(&state, &id);
            let cause = typed.then(|| StartupCause::AgentCliMissing {
                agent: "codex".into(),
            });
            assert_eq!(failures.len(), 1, "{id}: {failures:?}");
            assert!(
                failures[0].0.contains("test launcher"),
                "{id}: {failures:?}"
            );
            assert_eq!(failures[0].1, cause, "{id}");
            assert_eq!(launches.load(Ordering::SeqCst), 1, "{id}");
            let expected = if dormant {
                vec![(Idle, Error)]
            } else {
                vec![(Stopped, Idle), (Idle, Starting), (Starting, Error)]
            };
            assert_eq!(
                sent.iter().map(|c| (c.old, c.new)).collect::<Vec<_>>(),
                expected,
                "{id}",
            );
            assert_eq!(state.instances.read().await[0].status, Error, "{id}");
            assert_eq!(
                crate::server::acp_events::folded_sidebar_status(&state.session_service, &id).await,
                None,
                "{id}: a host startup error is not Native boot evidence",
            );
            assert_eq!(crate::server::push::pushes_for_test(sent), 1, "{id}");

            if typed && !restart {
                let response = Box::pin(spawn_acp(
                    State(state.clone()),
                    Path(id.clone()),
                    retry_request(),
                ))
                .await
                .into_response();
                assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "{id}");
                support::drain_runtime_work_for_test(&state).await;
                let failures = startup_failures(&state, &id);
                assert_eq!(launches.load(Ordering::SeqCst), 2, "{id}");
                assert_eq!(failures.len(), 2, "{id}: {failures:?}");
                assert!(
                    failures.iter().all(|(message, actual)| {
                        message.contains("test launcher") && actual == &cause
                    }),
                    "{id}: {failures:?}"
                );
            }
        }
    }

    /// #6640: the quiet rollback of a resumed Stop is not a new durable Stop. Both
    /// that rollback and a real dashboard Stop must allow the next Retry to own its
    /// preparation and report its own failure.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retry_after_a_refused_resumed_stop_still_shows_starting_and_errors() {
        use crate::acp::Event;
        use crate::server::acp_events::retry_test_gate::{fail_next_preparation, RevertGate};
        use crate::session::Status::{Error, Idle, Starting, Stopped};
        use std::time::Duration;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let deadline = Duration::from_secs(10);
        for (index, (dashboard_stop, endpoint)) in [
            (false, "spawn"),
            (false, "restart"),
            (true, "spawn"),
            (true, "restart"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("retry-6640-{index}");
            let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
            let state =
                stored_retry_state(retry_instance(project.path(), &id, Stopped), launcher).await;
            fail_next_preparation(&id, || {
                crate::session::SandboxLoginRequired {
                    tool: "claude".into(),
                    credential: "/tmp/aoe-6640-credential".into(),
                    profile: None,
                    command: None,
                }
                .into()
            });
            let (prepare, preparing) = RevertGate::arm(&format!("{id}#prepare"));
            let mut first = Box::pin(spawn_acp(
                State(state.clone()),
                Path(id.clone()),
                retry_request(),
            ));
            tokio::select! {
                response = &mut first => panic!("first Retry returned before preparation: {}", response.into_response().status()),
                parked = tokio::time::timeout(deadline, preparing) => {
                    parked.expect("first Retry reaches preparation").expect("gate open");
                }
            }
            assert_eq!(state.instances.read().await[0].status, Starting);
            let resumed_generation = state.instances.read().await[0].lifecycle_generation;

            let first_status = if dashboard_stop {
                // Both handlers take submission and instance exclusion. A real Stop
                // waits here; release preparation before waiting for its HTTP outcome.
                let (rollback, rolling_back) = RevertGate::arm(&id);
                let mut stop = Box::pin(crate::server::api::sessions::stop_session(
                    State(state.clone()),
                    Path(id.clone()),
                    axum::body::Bytes::new(),
                ));
                assert!(futures_util::poll!(stop.as_mut()).is_pending());
                prepare.release();
                let (response, stopped) =
                    tokio::time::timeout(deadline, async { tokio::join!(first, stop) })
                        .await
                        .expect("Retry and dashboard Stop must settle without deadlock");
                assert_eq!(stopped.into_response().status(), StatusCode::OK);
                tokio::time::timeout(deadline, rolling_back)
                    .await
                    .expect("the refused Retry reaches its rollback")
                    .expect("gate open");
                rollback.release();
                response.into_response().status()
            } else {
                prepare.release();
                tokio::time::timeout(deadline, first)
                    .await
                    .expect("the refused Retry finishes")
                    .into_response()
                    .status()
            };
            assert_eq!(first_status, StatusCode::CONFLICT);
            tokio::time::timeout(deadline, state.runtime.work.drain())
                .await
                .expect("the first Retry's rollback finishes");
            state.acp_supervisor.flush_events();
            let before = state.instances.read().await[0].clone();
            let stored = crate::server::test_support::load_instances_from_disk_for_test("default");
            let row = stored.iter().find(|row| row.id == id).unwrap();
            if dashboard_stop {
                assert_eq!(before.status, Stopped);
                assert_eq!(row.status, Stopped);
                assert!(row.lifecycle_generation > resumed_generation);
                assert_eq!(before.lifecycle_generation, row.lifecycle_generation);
                assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
            } else {
                assert_eq!(before.status, Idle);
                assert_eq!(row.status, Idle);
                assert_eq!(before.lifecycle_generation, resumed_generation);
                assert_eq!(rolled_back(&state, &id), Some(true));
                assert_eq!(
                    state.retry_starting.lock().unwrap()[&id].origin,
                    crate::server::acp_events::RetryOrigin::ResumedStop
                );
            }
            assert_eq!(
                state.acp_supervisor.worker_state(&id).await,
                crate::daemon::AcpWorkerState::Absent
            );
            assert!(!state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::AgentStartupError { .. })));

            fail_next_preparation(&id, || anyhow::anyhow!("second preparation failed"));
            let (prepare, preparing) = RevertGate::arm(&format!("{id}#prepare"));
            let (launch_state, launch_id) = (state.clone(), id.clone());
            let mut retry = Box::pin(async move {
                if endpoint == "spawn" {
                    spawn_acp(State(launch_state), Path(launch_id), retry_request())
                        .await
                        .into_response()
                } else {
                    restart_acp(State(launch_state), Path(launch_id), retry_request())
                        .await
                        .into_response()
                }
            });
            tokio::select! {
                response = &mut retry => panic!("second Retry returned before preparation: {}", response.status()),
                parked = tokio::time::timeout(deadline, preparing) => {
                    parked.expect("second Retry reaches preparation").expect("gate open");
                }
            }
            assert_eq!(
                state.instances.read().await[0].status,
                Starting,
                "dashboard_stop={dashboard_stop}, endpoint={endpoint}"
            );
            prepare.release();
            let response = tokio::time::timeout(deadline, retry)
                .await
                .expect("second Retry finishes");
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            tokio::time::timeout(deadline, state.runtime.work.drain())
                .await
                .expect("the second Retry's failure settles");
            state.acp_supervisor.flush_events();
            assert_eq!(state.instances.read().await[0].status, Error);
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
            let messages: Vec<_> = state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .into_iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::AgentStartupError { message, .. } => Some(message.clone()),
                    _ => None,
                })
                .collect();
            assert!(matches!(
                messages.as_slice(),
                [message] if message.contains("second preparation failed")
            ));
        }
    }

    /// A refusal before admission and one after it both leave a Retry able to
    /// take Starting and report a failure from the actual launcher, not preparation.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retry_after_a_refusal_reaches_its_own_launcher_failure() {
        use crate::acp::Event;
        use crate::server::acp_events::retry_test_gate::{fail_next_preparation, RevertGate};
        use crate::session::Status::{Error, Idle, Starting, Stopped};
        use std::{sync::atomic::Ordering, time::Duration};

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let deadline = Duration::from_secs(10);
        for (case, expected, admitted) in [
            ("login", StatusCode::CONFLICT, false),
            ("unknown-agent", StatusCode::BAD_REQUEST, true),
        ] {
            let id = format!("retry-6640-launch-{case}");
            let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
            let state =
                stored_retry_state(retry_instance(project.path(), &id, Stopped), launcher).await;
            let mut request = retry_request().unwrap();
            if admitted {
                request.0.agent = Some("unknown-6640-agent".into());
            } else {
                fail_next_preparation(&id, || {
                    crate::session::SandboxLoginRequired {
                        tool: "claude".into(),
                        credential: "/tmp/aoe-6640-credential".into(),
                        profile: None,
                        command: None,
                    }
                    .into()
                });
            }
            let first = tokio::time::timeout(
                deadline,
                spawn_acp(State(state.clone()), Path(id.clone()), Ok(request)),
            )
            .await
            .expect("first Retry returns its refusal")
            .into_response();
            assert_eq!(first.status(), expected, "{case}");
            tokio::time::timeout(deadline, state.runtime.work.drain())
                .await
                .expect("the refused Retry rolls back");
            assert_eq!(state.instances.read().await[0].status, Idle);
            assert_eq!(
                state.retry_starting.lock().unwrap()[&id].epoch.is_some(),
                admitted,
                "{case}"
            );
            assert_eq!(launches.load(Ordering::SeqCst), 0, "{case}");

            let (gate, parked) = RevertGate::arm(&format!("{id}#prepare"));
            let mut second = Box::pin(spawn_acp(
                State(state.clone()),
                Path(id.clone()),
                retry_request(),
            ));
            tokio::select! {
                response = &mut second => panic!("{case}: second Retry returned before preparation: {}", response.into_response().status()),
                preparing = tokio::time::timeout(deadline, parked) => {
                    preparing.expect("second Retry reaches preparation").expect("gate open");
                }
            }
            assert_eq!(state.instances.read().await[0].status, Starting, "{case}");
            gate.release();
            let response = tokio::time::timeout(deadline, second)
                .await
                .expect("second Retry finishes")
                .into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            tokio::time::timeout(deadline, state.runtime.work.drain())
                .await
                .expect("the second Retry's launch failure settles");
            state.acp_supervisor.flush_events();
            assert_eq!(state.instances.read().await[0].status, Error, "{case}");
            assert_eq!(launches.load(Ordering::SeqCst), 1, "{case}");
            let failures: Vec<_> = state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .into_iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::AgentStartupError { message, .. } => Some(message.clone()),
                    _ => None,
                })
                .collect();
            assert!(
                matches!(
                    failures.as_slice(),
                    [message] if message.starts_with("Failed to start structured view agent \"codex\"")
                        && message.contains("test launcher")
                ),
                "{case}: {failures:?}"
            );
        }
    }

    /// The next Retry may reserve the session before the previous quiet rollback
    /// runs. Its sandbox preparation must already own Starting, not wait for final
    /// launch admission while the earlier attempt can still restore Idle.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retry_takes_over_a_resumed_stop_before_the_earlier_rollback() {
        use crate::acp::Event;
        use crate::server::acp_events::retry_test_gate::{fail_next_preparation, RevertGate};
        use crate::session::Status::{Error, Starting, Stopped};
        use std::time::Duration;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let deadline = Duration::from_secs(10);
        for (index, endpoint) in ["spawn", "restart"].into_iter().enumerate() {
            let id = format!("retry-6640-r{index}");
            let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
            let state =
                stored_retry_state(retry_instance(project.path(), &id, Stopped), launcher).await;
            let (rollback, rolling_back) = RevertGate::arm(&id);
            let (completed, finishing) = RevertGate::arm(&format!("{id}#reverted"));
            fail_next_preparation(&id, || {
                crate::session::SandboxLoginRequired {
                    tool: "claude".into(),
                    credential: "/tmp/aoe-6640-credential".into(),
                    profile: None,
                    command: None,
                }
                .into()
            });
            let first = tokio::time::timeout(
                deadline,
                spawn_acp(State(state.clone()), Path(id.clone()), retry_request()),
            )
            .await
            .expect("first Retry returns its refusal")
            .into_response();
            assert_eq!(first.status(), StatusCode::CONFLICT);
            tokio::time::timeout(deadline, rolling_back)
                .await
                .expect("the refused Retry parks its rollback")
                .expect("gate open");
            assert_eq!(state.instances.read().await[0].status, Starting);
            let old_attempt = state.retry_starting.lock().unwrap()[&id].attempt;
            assert_eq!(rolled_back(&state, &id), Some(false));

            fail_next_preparation(&id, || anyhow::anyhow!("replacement preparation failed"));
            let (prepare, preparing) = RevertGate::arm(&format!("{id}#prepare"));
            let (launch_state, launch_id) = (state.clone(), id.clone());
            let mut retry = Box::pin(async move {
                if endpoint == "spawn" {
                    spawn_acp(State(launch_state), Path(launch_id), retry_request())
                        .await
                        .into_response()
                } else {
                    restart_acp(State(launch_state), Path(launch_id), retry_request())
                        .await
                        .into_response()
                }
            });
            tokio::select! {
                response = &mut retry => panic!("replacement Retry returned before preparation: {}", response.status()),
                parked = tokio::time::timeout(deadline, preparing) => {
                    parked.expect("replacement Retry reaches preparation").expect("gate open");
                }
            }
            let new_attempt = state
                .retry_starting
                .lock()
                .unwrap()
                .get(&id)
                .unwrap_or_else(|| panic!("{endpoint}: lost Retry before preparation"))
                .attempt;
            assert_ne!(
                old_attempt, new_attempt,
                "{endpoint}: preparation owns the Retry"
            );
            assert_eq!(state.instances.read().await[0].status, Starting);

            // The first task actually finishes its rollback while the second remains
            // parked, proving the old task cannot restore Idle on the newer attempt.
            let mut changes = state.status_tx.subscribe();
            rollback.release();
            tokio::time::timeout(deadline, finishing)
                .await
                .expect("old rollback has returned")
                .expect("completion gate open");
            assert_eq!(state.instances.read().await[0].status, Starting);
            assert_eq!(
                state.retry_starting.lock().unwrap()[&id].attempt,
                new_attempt
            );
            assert_eq!(rolled_back(&state, &id), Some(false));
            assert!(
                changes.try_recv().is_err(),
                "{endpoint}: old rollback changed the row"
            );
            completed.release();

            prepare.release();
            let response = tokio::time::timeout(deadline, retry)
                .await
                .expect("replacement Retry finishes");
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            tokio::time::timeout(deadline, state.runtime.work.drain())
                .await
                .expect("replacement failure settles");
            state.acp_supervisor.flush_events();
            assert_eq!(state.instances.read().await[0].status, Error);
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
            let messages: Vec<_> = state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .into_iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::AgentStartupError { message, .. } => Some(message.clone()),
                    _ => None,
                })
                .collect();
            assert!(matches!(
                messages.as_slice(),
                [message] if message.contains("replacement preparation failed")
            ));
        }
    }

    /// A same-id replacement can retain the transient Starting projection. The
    /// previous resumed Stop must neither settle it nor publish its diagnostic.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_resumed_retry_cannot_roll_back_a_replaced_starting_row() {
        use crate::acp::Event;
        use crate::server::acp_events::retry_test_gate::{fail_next_preparation, RevertGate};
        use crate::session::Status::{Starting, Stopped};
        use std::time::Duration;

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let deadline = Duration::from_secs(10);
        for (index, (canonical_reload, report)) in
            [(false, false), (false, true), (true, false), (true, true)]
                .into_iter()
                .enumerate()
        {
            let id = format!("retry-6640-x{index}");
            let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
            let state =
                stored_retry_state(retry_instance(project.path(), &id, Stopped), launcher).await;
            let (rollback, rolling_back) = RevertGate::arm(&id);
            if report {
                fail_next_preparation(&id, || anyhow::anyhow!("superseded preparation failed"));
            } else {
                fail_next_preparation(&id, || {
                    crate::session::SandboxLoginRequired {
                        tool: "claude".into(),
                        credential: "/tmp/aoe-6640-credential".into(),
                        profile: None,
                        command: None,
                    }
                    .into()
                });
            }
            let response = tokio::time::timeout(
                deadline,
                spawn_acp(State(state.clone()), Path(id.clone()), retry_request()),
            )
            .await
            .expect("first Retry returns")
            .into_response();
            assert_eq!(
                response.status(),
                if report {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::CONFLICT
                }
            );
            tokio::time::timeout(deadline, rolling_back)
                .await
                .expect("the old rollback parks")
                .expect("gate open");
            let before = state.instances.read().await[0].clone();
            assert_eq!(before.status, Starting);
            let expected = if canonical_reload {
                crate::session::Status::Idle
            } else {
                Starting
            };
            let mut changes = state.status_tx.subscribe();
            if canonical_reload {
                let storage = crate::session::Storage::open_reference("default").unwrap();
                storage
                    .update(|rows, _| {
                        rows.iter_mut()
                            .find(|row| row.id == id)
                            .unwrap()
                            .lifecycle_generation += 1;
                        Ok(())
                    })
                    .unwrap();
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                let change = changes.try_recv().expect("released inherited Starting");
                assert_eq!((change.old, change.new), (Starting, expected));
                assert!(change.restores_prior);
            } else {
                // Exercise the guard itself, independent of canonical invalidation.
                state.instances.write().await[0].lifecycle_generation += 1;
            }
            assert_eq!(state.instances.read().await[0].status, expected);
            assert!(
                state.instances.read().await[0].lifecycle_generation > before.lifecycle_generation
            );
            rollback.release();
            tokio::time::timeout(deadline, state.runtime.work.drain())
                .await
                .expect("superseded rollback finishes");
            state.acp_supervisor.flush_events();
            assert_eq!(state.instances.read().await[0].status, expected);
            assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
            assert!(changes.try_recv().is_err());
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(!state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::AgentStartupError { .. })));
        }
    }

    /// A Retry from a Stopped row shows `Starting` while its sandbox is prepared, not the
    /// resume's `Idle`. A failed preparation is the Agent's startup error; a cancelled one, a
    /// refusal the response answers, or a failure after a stop puts the `Idle` back as a
    /// rollback, which cues nothing.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retry_shows_starting_through_sandbox_preparation() {
        use crate::server::acp_events::retry_test_gate::{fail_next_preparation, RevertGate};
        use crate::server::push::StatusChange;
        use crate::session::Status::{Error, Idle, Starting, Stopped};
        async fn recv(
            changes: &mut tokio::sync::broadcast::Receiver<StatusChange>,
            case: &str,
        ) -> StatusChange {
            tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
                .await
                .unwrap_or_else(|_| panic!("{case}: a status change"))
                .expect("status channel open")
        }
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let started = vec![(Stopped, Idle), (Idle, Starting)];
        let failed = vec![(Stopped, Idle), (Idle, Starting), (Starting, Error)];
        let rolled_back = vec![(Stopped, Idle), (Idle, Starting), (Starting, Idle)];
        fn injected() -> anyhow::Error {
            anyhow::anyhow!("injected preparation failure")
        }
        fn superseded() -> anyhow::Error {
            crate::session::LifecycleReservationError::Superseded.into()
        }
        fn store_unavailable() -> anyhow::Error {
            crate::session::NativeStoreUnavailable.into()
        }
        fn pull_failed() -> anyhow::Error {
            anyhow::Error::from(crate::containers::error::DockerError::ImagePullFailed {
                runtime: "docker",
                image: "alpine:latest".into(),
                detail: "authentication required".into(),
                reason: crate::containers::image_pull::PullFailureReason::Auth,
            })
            .context("ensuring sandbox container")
        }
        fn login_required() -> anyhow::Error {
            crate::session::SandboxLoginRequired {
                tool: "claude".into(),
                credential: "/tmp/aoe-5977-credential".into(),
                profile: None,
                command: None,
            }
            .into()
        }
        // (case, endpoint, what the preparation does, the row's changes and status, at the gate
        // for a parked preparation and once settled otherwise, startup errors, pushes, the
        // response's status where it matters). A refusal the handler answers itself, or a stop
        // that won during preparation, rolls back quietly.
        for (
            index,
            (
                case,
                endpoint,
                prepare,
                want_changes,
                want_status,
                want_errors,
                want_pushes,
                want_code,
            ),
        ) in [
            (
                "prepare-delayed",
                "spawn",
                "park",
                &started,
                Starting,
                0,
                0,
                None,
            ),
            (
                "prepare-delayed-restart",
                "restart",
                "park",
                &started,
                Starting,
                0,
                0,
                None,
            ),
            (
                "prepare-failed",
                "spawn",
                "fail",
                &failed,
                Error,
                1,
                1,
                None,
            ),
            (
                "prepare-failed-restart",
                "restart",
                "fail",
                &failed,
                Error,
                1,
                1,
                None,
            ),
            (
                "prepare-pull-failed",
                "spawn",
                "pull",
                &failed,
                Error,
                1,
                1,
                Some(StatusCode::INTERNAL_SERVER_ERROR),
            ),
            (
                "prepare-superseded",
                "spawn",
                "superseded",
                &rolled_back,
                Idle,
                0,
                0,
                Some(StatusCode::CONFLICT),
            ),
            (
                "prepare-login-required-restart",
                "restart",
                "login",
                &rolled_back,
                Idle,
                0,
                0,
                Some(StatusCode::CONFLICT),
            ),
            (
                "prepare-store-unavailable",
                "spawn",
                "store",
                &rolled_back,
                Idle,
                0,
                0,
                Some(StatusCode::SERVICE_UNAVAILABLE),
            ),
            (
                "prepare-store-unavailable-restart",
                "restart",
                "store",
                &rolled_back,
                Idle,
                0,
                0,
                Some(StatusCode::SERVICE_UNAVAILABLE),
            ),
            (
                "prepare-failed-after-stop",
                "spawn",
                "stop-then-fail",
                &rolled_back,
                Idle,
                0,
                0,
                Some(StatusCode::CONFLICT),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            // Descriptive case names can overflow the retained Unix socket address.
            let id = format!("retry-5977-{index}");
            let inst = retry_instance(project.path(), &id, Stopped);
            let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
            let state = stored_retry_state(inst, launcher).await;
            let listener =
                tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while state.acp_events_tx.receiver_count() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("listener subscribes");
            let mut changes = state.status_tx.subscribe();
            let gate = matches!(prepare, "park" | "stop-then-fail")
                .then(|| RevertGate::arm(&format!("{id}#prepare")));
            match prepare {
                "fail" | "stop-then-fail" => fail_next_preparation(&id, injected),
                "superseded" => fail_next_preparation(&id, superseded),
                "login" => fail_next_preparation(&id, login_required),
                "store" => fail_next_preparation(&id, store_unavailable),
                "pull" => fail_next_preparation(&id, pull_failed),
                _ => {}
            }
            let (launch_state, launch_id) = (state.clone(), id.clone());
            let mut launch = Box::pin(async move {
                if endpoint == "spawn" {
                    spawn_acp(State(launch_state), Path(launch_id), retry_request())
                        .await
                        .into_response()
                } else {
                    restart_acp(State(launch_state), Path(launch_id), retry_request())
                        .await
                        .into_response()
                }
            });
            let mut sent = Vec::new();
            let mut code = None;
            let status = match gate {
                Some((gate, parked)) => {
                    tokio::select! {
                        response = &mut launch => panic!("{case}: launch ended before its preparation: {}", response.status()),
                        parked = tokio::time::timeout(std::time::Duration::from_secs(10), parked) => {
                            parked.expect("the launch reaches its preparation").expect("gate open");
                        }
                    }
                    // The resume and the Retry's Starting are published before the gate.
                    while let Ok(change) = changes.try_recv() {
                        sent.push(change);
                    }
                    let at_gate = state.instances.read().await[0].status;
                    match prepare {
                        "stop-then-fail" => {
                            let stop = state
                                .acp_supervisor
                                .begin_stop_request(&id, "user_stopped", None, false)
                                .await;
                            drop(gate);
                            let response =
                                tokio::time::timeout(std::time::Duration::from_secs(10), launch)
                                    .await
                                    .expect("the launch finishes");
                            code = Some(response.status());
                            sent.push(recv(&mut changes, case).await);
                            drop(stop);
                            state.instances.read().await[0].status
                        }
                        _ => {
                            // What the launch does past its preparation is covered elsewhere.
                            drop(gate);
                            _ = tokio::time::timeout(std::time::Duration::from_secs(10), launch)
                                .await
                                .expect("the launch finishes");
                            at_gate
                        }
                    }
                }
                None => {
                    code = Some(launch.await.status());
                    tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        state.runtime.work.drain(),
                    )
                    .await
                    .expect("the rollback finishes");
                    while let Ok(change) = changes.try_recv() {
                        sent.push(change);
                    }
                    state.instances.read().await[0].status
                }
            };
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                state.runtime.work.drain(),
            )
            .await
            .expect("the rollback finishes");
            listener.abort();
            state.acp_supervisor.flush_events();
            if prepare == "stop-then-fail" {
                let stored =
                    crate::server::test_support::load_instances_from_disk_for_test("default");
                let row = stored.iter().find(|row| row.id == id).unwrap();
                assert!(row.require_resolved_acp_selection().is_ok(), "{case}");
            }
            let events = state.acp_event_store.replay_from(&id, 0).unwrap();
            let messages: Vec<_> = events
                .iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    crate::acp::Event::AgentStartupError { message, .. } => Some(message.as_str()),
                    _ => None,
                })
                .collect();
            let preparation = |m: &&str| m.starts_with("Failed to prepare the sandbox");
            if matches!(prepare, "fail" | "pull") {
                assert!(messages.iter().all(preparation), "{case}: {messages:?}");
            }
            assert!(
                !messages
                    .iter()
                    .any(|message| message.contains("authentication required")),
                "{case}: {messages:?}"
            );
            if prepare == "pull" {
                assert!(
                    matches!(messages.as_slice(), [message] if message.ends_with("couldn't pull image alpine:latest")),
                    "{case}: {messages:?}"
                );
            }
            // A parked launch goes on past its preparation, which other tests cover.
            let errors = messages
                .iter()
                .filter(|m| prepare != "park" || preparation(m))
                .count();
            assert_eq!(
                (
                    sent.iter().map(|c| (c.old, c.new)).collect::<Vec<_>>(),
                    status,
                    errors,
                    crate::server::push::pushes_for_test(sent),
                    code.filter(|_| want_code.is_some()),
                ),
                (
                    want_changes.clone(),
                    want_status,
                    want_errors,
                    want_pushes,
                    want_code
                ),
                "{case}"
            );
        }
    }
}
