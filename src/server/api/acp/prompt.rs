//! Turn submission, cancellation, and approval/elicitation answers.
//!
//! Every turn-starting handler claims the session's prompt submission guard
//! before its first side effect, so a concurrent `/acp/cancel` (which claims the
//! same guard) can never overtake the prompt it is meant to stop.

use crate::acp::acp_client::CancelOutcome;
use crate::acp::approvals::Nonce;
use crate::acp::dispatch::{PromptDispatch, QueueReason};
use crate::acp::elicitations::ElicitationResolution;
use crate::acp::protocol::{
    ApprovalDecisionWire, DiffCommentsPromptRequest, PromptRequest, ResolveApprovalRequest,
};
use crate::server::session_service::{
    PromptAdmission, PromptTouch, QueueAdmission, QueueSender, SendTurnError, SendTurnRequest,
    SessionCaller, SubmissionHold,
};

use super::*;
use crate::server::api::queue::validate_new_prompt_id;
use crate::server::api::sessions::cityhall_block_non_structured;

/// A cancel that waited this long on the submission guard is logged.
const CANCEL_SUBMISSION_WAIT_WARN: std::time::Duration = std::time::Duration::from_millis(500);

/// Bound on the connection loop's reply to a cancel.
const CANCEL_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `POST /api/sessions/{id}/acp/prompt` success body, e.g.
/// `{"disposition":"queued","reason":"cancelling","queued_id":"..."}`.
#[derive(Debug, serde::Serialize)]
pub struct PromptDispatchResponse {
    #[serde(flatten)]
    pub dispatch: PromptDispatch,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_id: Option<String>,
    /// The prompt's event seq, when it was sent and recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

fn prompt_connection_unavailable(
    unavailability: crate::acp::state::AcpConnectionUnavailability,
    from_queue: bool,
) -> Response {
    let message = if from_queue {
        "The connection to the agent is unavailable. Your message is still queued."
    } else {
        "The connection to the agent is unavailable. Your message was not sent. Send it again when the agent is ready."
    };
    connection_unavailable_response(unavailability, message)
}

/// Transient resume failures are 503; typed admission refusals are not queue permission.
fn resume_failed_response(err: &SupervisorError, from_queue: bool) -> Response {
    match err {
        SupervisorError::Acp(AcpError::ConnectionUnavailable(unavailability)) => {
            prompt_connection_unavailable(*unavailability, from_queue)
        }
        SupervisorError::ControlStateUnavailable
        | SupervisorError::Acp(AcpError::Establishment(_))
        | SupervisorError::Establishment(_)
        | SupervisorError::SandboxRequired(_) => {
            supervisor_error_response("worker unavailable", err)
        }
        SupervisorError::CapacityFull { current, limit } => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("worker_capacity_full ({current}/{limit})"),
        )
            .into_response(),
        e => worker_not_ready_response(format!("worker_not_ready: {e}")),
    }
}

/// A newer stop refused the start this prompt asked for. Unlike `worker_not_ready` it is
/// not retryable: queueing the prompt would deliver it after a later start.
fn stop_fenced_refused() -> Response {
    (
        StatusCode::CONFLICT,
        crate::daemon::ApiErrorCode::ResumeFailed.header(),
        "stop_fenced: the session was stopped again; start it to send this message",
    )
        .into_response()
}

fn worker_not_ready() -> Response {
    worker_not_ready_response(
        "worker_not_ready: The agent is not ready yet. Try again in a moment.",
    )
}

pub(super) fn control_state_unavailable() -> Response {
    crate::server::api::api_error_with_code_header(
        crate::daemon::ApiErrorCode::AcpControlStateUnavailable,
        "The session's current state could not be checked. Try again in a moment.",
    )
}

/// `no_revive` refused: reviving (snoozed/idle-dormant wake, or a
/// stopped worker) was required to accept this prompt and the caller asked
/// not to. Distinct from `worker_not_ready`, which is transient and worth
/// retrying; this is a standing precondition until something else revives
/// the session.
fn no_revive_refused() -> Response {
    (
        StatusCode::CONFLICT,
        crate::daemon::ApiErrorCode::NoRevive.header(),
        "no_revive: reviving the session is required to accept this prompt",
    )
        .into_response()
}

/// The admission's `host_hooks.before_start` hook failed: the prompt is kept in the queue
/// (the pending initial turn stays too) and the hook's own error is the message.
fn before_start_hook_failed_queued(message: &str, queued_id: &str) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": "before_start_hook_failed",
            "message": message,
            "queued_id": queued_id,
        })),
    )
        .into_response()
}

/// 409 for an MCP send that found the row ignored under the instance lock. A
/// person's send clears Ignore instead.
fn ignored_refused() -> Response {
    (
        StatusCode::CONFLICT,
        "ignored: a person must reclaim ownership or unignore the session",
    )
        .into_response()
}

/// 409 for a prompt kept in the queue until the sandbox login exists.
fn sandbox_login_required_queued(
    blocked: &crate::session::SandboxLoginRequired,
    queued_id: &str,
) -> Response {
    let mut body = crate::server::api::sandbox_login_required_body(blocked);
    body["queued_id"] = serde_json::Value::String(queued_id.to_string());
    (StatusCode::CONFLICT, Json(body)).into_response()
}

/// The queue row a "Send now" named is gone: the drain or another tab already delivered it.
fn queued_prompt_gone() -> Response {
    (StatusCode::CONFLICT, "queued_prompt_gone").into_response()
}

/// A queued row is sent as stored: other text would be accepted for, or credited to, a row
/// that holds something else.
fn queued_prompt_changed() -> Response {
    (
        StatusCode::CONFLICT,
        "queued_prompt_changed: the queued row differs from the request",
    )
        .into_response()
}

/// The row's attachment bytes expired; sending it now would drop them.
fn queued_attachments_missing() -> Response {
    (
        StatusCode::CONFLICT,
        "queued_attachments_missing: the row's attachment bytes are no longer stored",
    )
        .into_response()
}

pub async fn acp_prompt(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    req: Result<Json<PromptRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let Some(guard) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return session_not_found();
    };
    let from_queue = req.queued_prompt_id.is_some();
    // The router's mutation scope owns the handoff through disconnect and shutdown.
    let submission = PromptSubmission {
        text: &req.text,
        uploads: &req.attachments,
        prompt_id: req.prompt_id.clone(),
        queued_prompt_id: req.queued_prompt_id.clone(),
        no_revive: req.no_revive || req.recovery_expected.is_some(),
        refuse_if_ignored: false,
        origin: super::super::prompt_origin(&headers),
    };
    match submit_prompt_locked(
        &state,
        &SessionCaller::User,
        &id,
        submission,
        Arc::new(guard),
        req.recovery_expected.as_deref(),
    )
    .await
    {
        Ok(PromptSubmitted::Accepted {
            dispatch,
            queued_id,
            seq,
        }) => (
            StatusCode::ACCEPTED,
            Json(PromptDispatchResponse {
                dispatch,
                queued_id,
                seq,
            }),
        )
            .into_response(),
        Ok(PromptSubmitted::Replayed(admission)) => {
            let body = match admission {
                PromptAdmission::Queued(row) => serde_json::json!({
                    "disposition": "replayed", "outcome": "queued", "queued_id": row.id,
                }),
                PromptAdmission::Recorded(receipt) => serde_json::json!({
                    "disposition": "replayed", "outcome": receipt,
                }),
            };
            (StatusCode::ACCEPTED, Json(body)).into_response()
        }
        Err(PromptSubmitError::SessionNotFound) => session_not_found(),
        Err(PromptSubmitError::RevivalRefused) => no_revive_refused(),
        Err(PromptSubmitError::WorkerNotReady) => worker_not_ready(),
        Err(PromptSubmitError::AdmissionRefused(response)) => response,
        Err(PromptSubmitError::Blocked(blocked)) => {
            crate::server::api::start_blocked_response(blocked)
        }
        Err(PromptSubmitError::Ignored) => ignored_refused(),
        Err(PromptSubmitError::Sandbox(refused)) => refused.response(),
        Err(PromptSubmitError::InvalidPromptId(message)) => {
            (StatusCode::BAD_REQUEST, message).into_response()
        }
        Err(PromptSubmitError::Attachments(code, msg))
        | Err(PromptSubmitError::Enqueue(code, msg)) => (code, msg).into_response(),
        Err(PromptSubmitError::StopFenced) => stop_fenced_refused(),
        Err(PromptSubmitError::QueuedPromptGone) => queued_prompt_gone(),
        Err(PromptSubmitError::QueuedPromptChanged) => queued_prompt_changed(),
        Err(PromptSubmitError::QueueDeliveryUnknown) => (
            StatusCode::CONFLICT,
            "Delivery of a queued prompt is unconfirmed. Remove that row to resume the queue.",
        )
            .into_response(),
        Err(PromptSubmitError::QueuedAttachmentsMissing) => queued_attachments_missing(),
        Err(PromptSubmitError::LoginRequired { blocked, queued_id }) => {
            sandbox_login_required_queued(&blocked, &queued_id)
        }
        Err(PromptSubmitError::HookFailed { message, queued_id }) => {
            before_start_hook_failed_queued(&message, &queued_id)
        }
        Err(PromptSubmitError::Turn(e)) if req.recovery_expected.is_some() && e.published() => {
            crate::server::api::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "prompt_delivery_unconfirmed",
                "Inspect the current conversation before sending more input",
            )
        }
        Err(PromptSubmitError::Turn(e)) => match e {
            SendTurnError::LoginRequired(_) | SendTurnError::HookFailed(_) => {
                unreachable!("submit_prompt keeps these prompts queued")
            }
            SendTurnError::SessionNotFound => session_not_found(),
            SendTurnError::ResumeFailed(e) => resume_failed_response(&e, from_queue),
            SendTurnError::Sandbox(refused) => refused.response(),
            SendTurnError::WorkerNotReady
            | SendTurnError::AgentChanged
            | SendTurnError::ContainerMissing
            | SendTurnError::WorkerLostAfterPublish => worker_not_ready(),
            SendTurnError::ControlStateUnavailable => control_state_unavailable(),
            SendTurnError::RecoveryRetryRefused => recovery_retry_refused(),
            SendTurnError::RevivalRefused => no_revive_refused(),
            SendTurnError::Unavailable(unavailability)
            | SendTurnError::UnavailableAfterPublish(unavailability) => {
                prompt_connection_unavailable(unavailability, from_queue)
            }
            // Unreachable for a User caller.
            SendTurnError::NotOwner => {
                (StatusCode::FORBIDDEN, "session not owned by caller").into_response()
            }
            SendTurnError::ModeApplication(e) => {
                supervisor_error_response("mode application failed", &e)
            }
            SendTurnError::PromptReceipt { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
            }
            SendTurnError::Send(SupervisorError::Acp(AcpError::ConnectionUnavailable(
                unavailability,
            ))) => prompt_connection_unavailable(unavailability, from_queue),
            SendTurnError::Send(e) => supervisor_error_response("prompt failed", &e),
        },
    }
}

/// A prompt for a structured session, from any surface that submits on the user's
/// behalf.
pub(crate) struct PromptSubmission<'a> {
    pub text: &'a str,
    pub uploads: &'a [crate::acp::protocol::PromptAttachmentUpload],
    pub prompt_id: Option<String>,
    /// "Send now" for a row already in the session's queue.
    pub queued_prompt_id: Option<String>,
    pub no_revive: bool,
    /// Refuse an ignored row under the instance lock instead of clearing the
    /// marker. MCP sends set this; a person's send clears Ignore.
    pub refuse_if_ignored: bool,
    pub origin: crate::daemon::PromptOrigin,
}

/// What [`submit_prompt`] did with a prompt.
pub(crate) enum PromptSubmitted {
    Accepted {
        dispatch: PromptDispatch,
        queued_id: Option<String>,
        seq: Option<u64>,
    },
    Replayed(PromptAdmission),
}

/// Why [`submit_prompt`] did not deliver a prompt.
///
/// Every `Turn` error for which [`SendTurnError::published`] holds comes after the pending
/// initial turn was cleared, and the transcript may show a prompt the agent never received.
/// The other variants leave the transcript and the pending initial turn as they were, and
/// the queue too, except that `LoginRequired` and `HookFailed` keep the prompt in it for the
/// delivery after the login. The session may already have been woken.
pub(crate) enum PromptSubmitError {
    SessionNotFound,
    RevivalRefused,
    WorkerNotReady,
    AdmissionRefused(Response),
    Blocked(crate::session::StartBlocked),
    Ignored,
    Sandbox(crate::server::session_service::SandboxRefusal),
    Attachments(StatusCode, String),
    InvalidPromptId(String),
    QueuedPromptGone,
    QueuedPromptChanged,
    QueueDeliveryUnknown,
    QueuedAttachmentsMissing,
    /// A foreground prompt's start was refused, or its launch cancelled after admission,
    /// because a newer stop won (409); the prompt was neither sent nor queued.
    StopFenced,
    /// The dispatch chose the queue, or the prompt was held for the login or a failed hook,
    /// and the enqueue was refused, e.g. a full queue (429).
    Enqueue(StatusCode, String),
    /// The send needs the sandbox login; the prompt is kept in the queue under `queued_id`
    /// (409).
    LoginRequired {
        blocked: crate::session::SandboxLoginRequired,
        queued_id: String,
    },
    /// The admission's `host_hooks.before_start` hook failed; the prompt is kept in the
    /// queue under `queued_id` (502).
    HookFailed {
        message: String,
        queued_id: String,
    },
    /// Never `LoginRequired` or `HookFailed`: those are `Self::LoginRequired` and
    /// `Self::HookFailed` with their queued copy.
    Turn(SendTurnError),
}

/// Submit a prompt to a structured session: wake it, decide whether the prompt is
/// sent, steered into the running turn or queued, then queue or send it.
pub(crate) async fn submit_prompt(
    state: &Arc<AppState>,
    caller: &SessionCaller,
    id: &str,
    req: PromptSubmission<'_>,
) -> Result<PromptSubmitted, PromptSubmitError> {
    let Some(submission) = state
        .session_service
        .prompt_submission_for_session(id)
        .await
    else {
        return Err(PromptSubmitError::SessionNotFound);
    };
    submit_prompt_locked(state, caller, id, req, Arc::new(submission), None).await
}

fn recovery_retry_refused() -> Response {
    crate::server::api::api_error_with_code_header(
        crate::daemon::ApiErrorCode::RecoveryRetryRefused,
        "The current recovery no longer allows Retry; no input sent",
    )
}

async fn submit_prompt_locked(
    state: &Arc<AppState>,
    caller: &SessionCaller,
    id: &str,
    req: PromptSubmission<'_>,
    submission: SubmissionHold,
    recovery_expected: Option<&str>,
) -> Result<PromptSubmitted, PromptSubmitError> {
    if recovery_expected.is_some() && req.queued_prompt_id.is_some() {
        return Err(PromptSubmitError::AdmissionRefused(recovery_retry_refused()));
    }
    if let Some(admission) = state
        .session_service
        .check_prompt_retry(id, req.prompt_id.as_deref())
        .await
        .map_err(|_| PromptSubmitError::Turn(SendTurnError::PromptReceipt { published: false }))?
    {
        let promoting = req.queued_prompt_id == req.prompt_id
            && matches!(admission, PromptAdmission::Queued(_));
        if !promoting {
            return Ok(PromptSubmitted::Replayed(admission));
        }
    }
    let queued_row = match &req.queued_prompt_id {
        Some(queued_id) => match state.session_service.prompt_admission(id, queued_id).await {
            Some(PromptAdmission::Queued(row)) => Some(row),
            Some(recorded) if req.prompt_id.is_some() => {
                return Ok(PromptSubmitted::Replayed(recorded));
            }
            _ => return Err(PromptSubmitError::QueuedPromptGone),
        },
        None => None,
    };
    if queued_row.is_some() && state.session_service.queue_has_unconfirmed_prompt(id).await {
        return Err(PromptSubmitError::QueueDeliveryUnknown);
    }
    if let Some(prompt_id) = &req.prompt_id {
        if !queued_row.as_ref().is_some_and(|row| &row.id == prompt_id) {
            validate_new_prompt_id(prompt_id).map_err(PromptSubmitError::InvalidPromptId)?;
        }
    }
    // Validated before the wake, so a rejected prompt leaves no trace in the transcript,
    // spawns no worker and moves no account.
    // A named queue row is delivered with its stored bytes, so request uploads are not read.
    let uploads: &[_] = if req.queued_prompt_id.is_some() {
        &[]
    } else {
        req.uploads
    };
    let attachments = validate_attachments(state, id, uploads)
        .map_err(|(code, msg)| PromptSubmitError::Attachments(code, msg))?;
    if let Some(row) = &queued_row {
        if row.text != req.text {
            return Err(PromptSubmitError::QueuedPromptChanged);
        }
    }
    let origin_plugin = queued_row.as_ref().and_then(|r| r.origin_plugin.clone());
    let origin_session = match &queued_row {
        Some(row) => row.origin_session.clone(),
        None => caller.origin_session().map(str::to_string),
    };
    let origin = queued_row.as_ref().map_or(req.origin, |r| r.origin);
    let allow_explicit_stop = recovery_expected.is_none()
        && matches!(caller, SessionCaller::User)
        && queued_row.is_none()
        && matches!(
            req.origin,
            crate::daemon::PromptOrigin::Dashboard
                | crate::daemon::PromptOrigin::Tui
                | crate::daemon::PromptOrigin::Cli
        );
    let touch = if recovery_expected.is_some() {
        // Recovery uses the existing receiver only. No wake, attach or queue.
        PromptTouch::Touched {
            idle_dormant: false,
            resume_reservation: None,
        }
    } else {
        state
            .session_service
            .touch_and_wake_on_prompt_with(
                id,
                req.no_revive,
                req.refuse_if_ignored,
                allow_explicit_stop,
            )
            .await
    };
    let (woke_idle_dormant, resume_reservation) = match touch {
        PromptTouch::Touched {
            idle_dormant,
            resume_reservation,
        } => (idle_dormant, resume_reservation),
        PromptTouch::AdmissionRefused(response) => {
            return Err(PromptSubmitError::AdmissionRefused(response))
        }
        PromptTouch::Unavailable(unavailability) => {
            return Err(PromptSubmitError::Turn(SendTurnError::Unavailable(
                unavailability,
            )));
        }
        PromptTouch::Establishment(refusal) => {
            return Err(PromptSubmitError::Turn(SendTurnError::ResumeFailed(
                refusal.into(),
            )));
        }
        PromptTouch::ControlStateUnavailable => {
            return Err(PromptSubmitError::Turn(
                SendTurnError::ControlStateUnavailable,
            ));
        }
        PromptTouch::RevivalRefused => return Err(PromptSubmitError::RevivalRefused),
        PromptTouch::WorkerNotReady => return Err(PromptSubmitError::WorkerNotReady),
        PromptTouch::Blocked(blocked) => return Err(PromptSubmitError::Blocked(blocked)),
        PromptTouch::Ignored => return Err(PromptSubmitError::Ignored),
        PromptTouch::Sandbox(refused) => return Err(PromptSubmitError::Sandbox(refused)),
    };
    // Decided under the guard so the decision and its dispatch are atomic
    // (#3621). The wake already cleared the dormant marker, hence the flag.
    let dispatch = state
        .session_service
        .prompt_dispatch_under_submission(id, req.text, woke_idle_dormant, req.no_revive)
        .await
        .map_err(|_| PromptSubmitError::Turn(SendTurnError::ControlStateUnavailable))?;
    if recovery_expected.is_some() && !matches!(dispatch, PromptDispatch::Sent) {
        return Err(PromptSubmitError::AdmissionRefused(recovery_retry_refused()));
    }
    if let PromptDispatch::Unavailable { unavailability } = dispatch {
        return Err(PromptSubmitError::Turn(SendTurnError::Unavailable(
            unavailability,
        )));
    }
    // A prompt typed on a foreground surface to a stop-fenced session starts it like an
    // idle wake. The resume admits against this observed intent, so a newer stop wins and
    // refuses the prompt. MCP, plugin and automated prompts keep waiting behind the fence.
    let foreground_start = !req.no_revive && allow_explicit_stop;
    // A foreground decision that did not observe a stop cannot clear a later one.
    let mut observed_stop = allow_explicit_stop.then_some(None);
    let dispatch = if foreground_start
        && matches!(
            dispatch,
            PromptDispatch::Queued {
                reason: QueueReason::WorkerDown
            }
        ) {
        match crate::process::worker_registry::stop_intent(id) {
            Ok(Some(intent)) => {
                observed_stop = Some(Some(intent));
                PromptDispatch::Sent
            }
            Ok(None) => dispatch,
            // Keep the observed absence so an unreadable fence still refuses admission.
            Err(_) => PromptDispatch::Sent,
        }
    } else {
        dispatch
    };
    // Sending would start a worker, and with it a new container the user has not accepted.
    let missing_container = !state.acp_supervisor.is_running(id).await
        && (resume_reservation.is_some() || matches!(dispatch, PromptDispatch::Sent))
        && state.session_service.waits_on_missing_container(id).await != Some(false);
    if missing_container && recovery_expected.is_some() {
        return Err(PromptSubmitError::AdmissionRefused(recovery_retry_refused()));
    }
    let dispatch = if missing_container {
        PromptDispatch::Queued {
            reason: QueueReason::WorkerDown,
        }
    } else {
        dispatch
    };
    // Refused before touching the pending-turn/queue state below, so a
    // rejected prompt leaves both untouched (#4081 review).
    if req.no_revive
        && matches!(
            dispatch,
            PromptDispatch::Queued {
                reason: QueueReason::WorkerDown
            }
        )
    {
        return Err(PromptSubmitError::RevivalRefused);
    }
    if let PromptDispatch::Queued { reason } = dispatch {
        if let Some(refused) = state.session_service.undeliverable_message(id).await {
            return Err(PromptSubmitError::Sandbox(refused));
        }
        // A fresh request supersedes pending intent only after queue admission.
        // The named row is already the parked copy; queueing again would duplicate it.
        let queued_id = if let Some(row) = &queued_row {
            state
                .session_service
                .clear_pending_turn_for_queued_dispatch(id)
                .await;
            row.id.clone()
        } else {
            let prompt_id = req
                .prompt_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            match super::super::queue::buffer_and_enqueue(
                state,
                id,
                super::super::queue::QueuedPrompt {
                    prompt_id: &prompt_id,
                    text: req.text.to_string(),
                    blobs: &attachments,
                    origin_device: None,
                    origin_plugin: origin_plugin.clone(),
                    origin_session: origin_session.clone(),
                    origin,
                    admission: QueueAdmission::Dispatch,
                },
            )
            .await
            {
                Ok(entry) => {
                    tracing::debug!(
                        target: "acp.queue",
                        session = %id,
                        ?reason,
                        queued_id = %entry.id,
                        "prompt queued"
                    );
                    entry.id
                }
                Err((status, msg)) => {
                    tracing::warn!(target: "http.api.acp", session = %id, ?reason,
                        "prompt dispatch chose the queue but enqueue failed: {msg}");
                    return Err(PromptSubmitError::Enqueue(status, msg));
                }
            }
        };
        if let Some(reservation) = resume_reservation.filter(|_| !missing_container) {
            if let Err(error) = crate::server::acp_reconciler::trigger_resume_background(
                &state.session_service,
                id,
                crate::process::worker_registry::ResumeAuthority::Explicit,
                crate::server::sandbox_login::LaunchOrigin::Interactive,
                Some(reservation),
            )
            .await
            {
                // Queue acceptance already committed; retain its receipt and intent.
                tracing::warn!(target: "http.api.acp", session = %id, %error,
                    "queued intent retained; prepared wake was refused");
            }
        }
        return Ok(PromptSubmitted::Accepted {
            dispatch,
            queued_id: Some(queued_id),
            seq: None,
        });
    }
    // A named row is delivered with the bytes the daemon stored for it, never the request's.
    let attachments = match &queued_row {
        Some(row) => {
            let store = Arc::clone(&state.acp_event_store);
            let (session_id, row_id, refs) =
                (id.to_string(), row.id.clone(), row.attachments.clone());
            match tokio::task::spawn_blocking(move || {
                store.load_pending_attachments_for_refs(&session_id, &row_id, &refs)
            })
            .await
            {
                Ok(Ok(stored)) => stored,
                Ok(Err(rusqlite::Error::QueryReturnedNoRows)) => {
                    return Err(PromptSubmitError::QueuedAttachmentsMissing);
                }
                Ok(Err(_)) | Err(_) => {
                    return Err(PromptSubmitError::Attachments(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Could not read the queued attachments. Retry the prompt.".into(),
                    ));
                }
            }
        }
        None => attachments,
    };
    let row_caller;
    let caller = match &origin_plugin {
        Some(plugin_id) => {
            row_caller = SessionCaller::PluginMessage {
                plugin_id: plugin_id.clone(),
            };
            &row_caller
        }
        None => caller,
    };
    // A foreground start also treats a stop landing after admission as newer than the
    // stop it saw, even when none was in force at the send.
    let stop_baseline = if foreground_start {
        observed_stop.clone()
    } else {
        None
    };
    let stops_before = state.acp_supervisor.launch_cancelling_stops(id);
    let outcome = state
        .session_service
        .send_turn_observing(
            caller,
            id,
            SendTurnRequest {
                resume_reservation,
                resume_authority: if allow_explicit_stop {
                    crate::process::worker_registry::ResumeAuthority::Explicit
                } else {
                    crate::process::worker_registry::ResumeAuthority::Automatic
                },
                text: req.text,
                attachments: &attachments,
                woke_idle_dormant,
                prompt_ids: {
                    let mut ids: Vec<String> = req.prompt_id.clone().into_iter().collect();
                    if let Some(row) = &queued_row {
                        if !ids.contains(&row.id) {
                            ids.push(row.id.clone());
                        }
                    }
                    ids
                },
                synthesized: false,
                origin,
                no_revive: req.no_revive,
                origin_session: origin_session.clone(),
            },
            observed_stop.clone(),
            Some(Arc::clone(&submission)),
            recovery_expected,
        )
        .await;
    // A fresh prompt supersedes a queued rate-limit continuation (#3028),
    // but only once it is published: a prompt refused before that, including one held for
    // the sandbox login, must leave the pending turn in place (#4081 review, #5253). After
    // the login both the pending turn and the kept prompt are delivered.
    if recovery_expected.is_none() && outcome.as_ref().err().is_none_or(SendTurnError::published) {
        state.session_service.clear_pending_initial_turn(id).await;
    }
    let seq = match outcome {
        Ok(seq) => seq,
        Err(error) if recovery_expected.is_some() => {
            return Err(PromptSubmitError::Turn(error));
        }
        // Kept in the queue instead of refused: the sandbox login or the hook is the
        // only thing missing, and the prompt is delivered once it is there.
        Err(SendTurnError::LoginRequired(blocked)) => {
            let queued_id = keep_held_prompt(
                state,
                id,
                &req,
                queued_row,
                &attachments,
                QueueSender {
                    plugin: origin_plugin,
                    session: origin_session,
                    origin,
                },
                false,
            )
            .await?;
            return Err(PromptSubmitError::LoginRequired { blocked, queued_id });
        }
        Err(SendTurnError::HookFailed(message)) => {
            // The hook failure returns before admission: apply its newer-stop rule here.
            if stop_moved_past(id, observed_stop.as_ref()) {
                return Err(PromptSubmitError::StopFenced);
            }
            let queued_id = keep_held_prompt(
                state,
                id,
                &req,
                queued_row,
                &attachments,
                QueueSender {
                    plugin: origin_plugin,
                    session: origin_session,
                    origin,
                },
                false,
            )
            .await?;
            return Err(PromptSubmitError::HookFailed { message, queued_id });
        }
        // The container went missing after the dispatch was chosen.
        Err(SendTurnError::ContainerMissing) => {
            let queued_id = keep_held_prompt(
                state,
                id,
                &req,
                queued_row,
                &attachments,
                QueueSender {
                    plugin: origin_plugin,
                    session: origin_session,
                    origin,
                },
                true,
            )
            .await?;
            return Ok(PromptSubmitted::Accepted {
                dispatch: PromptDispatch::Queued {
                    reason: QueueReason::WorkerDown,
                },
                queued_id: Some(queued_id),
                seq: None,
            });
        }
        // Admission refused the start because a newer stop won the race.
        Err(SendTurnError::ResumeFailed(SupervisorError::StopSuperseded(_))) => {
            return Err(PromptSubmitError::StopFenced);
        }
        // A stop landing after admission cancelled the launch; it is not a transient failure.
        Err(
            SendTurnError::WorkerNotReady
            | SendTurnError::ResumeFailed(SupervisorError::SpawnCancelled(_)),
        ) if stop_baseline.is_some()
            && (state.acp_supervisor.launch_cancelling_stops(id) != stops_before
                || state.acp_supervisor.stop_in_flight(id)
                || stop_moved_past(id, stop_baseline.as_ref())) =>
        {
            return Err(PromptSubmitError::StopFenced);
        }
        Err(e) => return Err(PromptSubmitError::Turn(e)),
    };
    tracing::info!(
        target: "acp.queue",
        session = %id,
        ?dispatch,
        text_len = req.text.len(),
        attachments = attachments.len(),
        send_now = queued_row.is_some(),
        ?origin_plugin,
        ?origin_session,
        ?origin,
        "prompt sent"
    );
    Ok(PromptSubmitted::Accepted {
        dispatch,
        queued_id: None,
        seq,
    })
}

/// Whether a stop other than the one a promoted prompt observed is now in force, the
/// condition under which admission refuses its start. An unreadable intent counts.
fn stop_moved_past(
    id: &str,
    observed: Option<&Option<crate::process::worker_registry::StopIntent>>,
) -> bool {
    let Some(observed) = observed else {
        return false;
    };
    match crate::process::worker_registry::stop_intent(id) {
        Ok(current) => current.is_some() && &current != observed,
        Err(_) => true,
    }
}

/// Keep a prompt the send held back (login or container missing, hook failed) in the queue and return
/// the row's id. A named "Send now" row already is the queued copy. An enqueue the queue
/// refuses is the answer instead. A fresh superseding prompt and removal of the pending
/// continuation are committed together.
async fn keep_held_prompt(
    state: &Arc<AppState>,
    id: &str,
    req: &PromptSubmission<'_>,
    queued_row: Option<crate::daemon::QueuedPromptEntry>,
    attachments: &[crate::acp::event_store::AttachmentBlob],
    sender: QueueSender,
    supersede_pending_turn: bool,
) -> Result<String, PromptSubmitError> {
    if let Some(row) = queued_row {
        // This named row is already queued; there is no new enqueue to commit.
        if supersede_pending_turn {
            state.session_service.clear_pending_initial_turn(id).await;
        }
        return Ok(row.id);
    }
    let prompt_id = req
        .prompt_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    match super::super::queue::buffer_and_enqueue(
        state,
        id,
        super::super::queue::QueuedPrompt {
            prompt_id: &prompt_id,
            text: req.text.to_string(),
            blobs: attachments,
            origin_device: None,
            origin_plugin: sender.plugin,
            origin_session: sender.session,
            origin: sender.origin,
            admission: if supersede_pending_turn {
                QueueAdmission::Dispatch
            } else {
                QueueAdmission::Deferred
            },
        },
    )
    .await
    {
        Ok(entry) => Ok(entry.id),
        Err((status, msg)) => {
            tracing::warn!(
                target: "http.api.acp",
                session = %id,
                "prompt held back but enqueue failed: {msg}"
            );
            Err(PromptSubmitError::Enqueue(status, msg))
        }
    }
}

/// Why a diff-comments prompt cannot start a turn now; the dialog keeps the
/// comments so the user can retry.
fn diff_comments_not_now(reason: QueueReason) -> Response {
    let message = match reason {
        QueueReason::WorkerDown => return worker_not_ready(),
        QueueReason::TurnActive => {
            "the agent is mid-turn; wait for it to finish, then send the comments again"
        }
        QueueReason::Cancelling => {
            "the turn is still cancelling; send the comments again once it stops"
        }
        QueueReason::Compacting => {
            "the agent is compacting its context; send the comments again when it finishes"
        }
        QueueReason::IntegrationLost => {
            "the agent's integration was lost; restart the session, then send the comments again"
        }
    };
    (StatusCode::CONFLICT, message).into_response()
}

/// `POST /api/sessions/{id}/acp/prompt/diff-comments`: records a typed
/// `UserDiffCommentsPrompt` for the transcript and forwards only
/// `assembled_markdown` to the agent.
pub async fn acp_prompt_diff_comments(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<DiffCommentsPromptRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let Some(submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return session_not_found();
    };
    let submission = Arc::new(submission);
    let (woke_idle_dormant, resume_reservation) = match state
        .session_service
        .touch_and_wake_on_prompt(&id, false)
        .await
    {
        PromptTouch::Touched {
            idle_dormant,
            resume_reservation,
        } => (idle_dormant, resume_reservation),
        PromptTouch::Establishment(refusal) => {
            return supervisor_error_response("prompt refused", &refusal.into());
        }
        PromptTouch::AdmissionRefused(response) => return response,
        PromptTouch::Unavailable(unavailability) => {
            return prompt_connection_unavailable(unavailability, false);
        }
        PromptTouch::RevivalRefused => return no_revive_refused(),
        PromptTouch::WorkerNotReady => return worker_not_ready(),
        PromptTouch::ControlStateUnavailable => return control_state_unavailable(),
        PromptTouch::Blocked(blocked) => {
            return crate::server::api::start_blocked_response(blocked)
        }
        PromptTouch::Ignored => return ignored_refused(),
        PromptTouch::Sandbox(refused) => return refused.response(),
    };
    let dispatch = state
        .session_service
        .prompt_dispatch_under_submission(&id, "", woke_idle_dormant, false)
        .await;
    let dispatch = match dispatch {
        Ok(dispatch) => dispatch,
        Err(_) => return control_state_unavailable(),
    };
    if let PromptDispatch::Unavailable { unavailability } = dispatch {
        return prompt_connection_unavailable(unavailability, false);
    }
    // There is no queue row for a typed review, so refuse rather than publish
    // a card the agent would then reject as busy.
    if let PromptDispatch::Queued { reason } = dispatch {
        return diff_comments_not_now(reason);
    }
    // Idle-dormant sessions and rate-limit parks are sendable with no live worker.
    let needs_resume = resume_reservation.is_some()
        || woke_idle_dormant
        || !state.acp_supervisor.is_running(&id).await;
    if needs_resume && state.session_service.waits_on_missing_container(&id).await != Some(false) {
        return diff_comments_not_now(QueueReason::WorkerDown);
    }
    if needs_resume {
        use crate::server::acp_reconciler::ResumeTrigger;
        match crate::server::acp_reconciler::trigger_resume_background(
            &state.session_service,
            &id,
            crate::process::worker_registry::ResumeAuthority::Explicit,
            crate::server::sandbox_login::LaunchOrigin::Interactive,
            resume_reservation,
        )
        .await
        {
            Ok(ResumeTrigger::NotFound) => return session_not_found(),
            Ok(_) => {}
            Err(e) => {
                if !matches!(e, SupervisorError::StopSuperseded(_)) {
                    if let Some(refused) = state.session_service.undeliverable_message(&id).await {
                        return refused.response();
                    }
                }
                return resume_failed_response(&e, false);
            }
        }
    }
    // Publish only once a worker exists, or the card strands on "running" (#3172).
    if let Err(e) = state.acp_supervisor.wait_until_ready(&id).await {
        if let Some(refused) = state.session_service.undeliverable_message(&id).await {
            return refused.response();
        }
        return resume_failed_response(&e, false);
    }
    let journaled = state
        .acp_supervisor
        .publish_user_diff_comments_prompt(
            &id,
            req.intro,
            req.outro,
            req.is_multi_repo,
            req.comments,
            req.assembled_markdown.clone(),
        )
        .await;
    let text = if journaled {
        let eligible = crate::server::session_service::takes_default_instructions(
            &req.assembled_markdown,
            false,
            crate::daemon::PromptOrigin::Dashboard,
        );
        // Spawned before any await and holding the submission, so a dropped
        // request can neither skip the claim nor be overtaken by a later one.
        let claim = tokio::spawn({
            let service = Arc::clone(&state.session_service);
            let (id, markdown) = (id.clone(), req.assembled_markdown.clone());
            let submission = Arc::clone(&submission);
            async move {
                let _submission = submission;
                service
                    .with_default_instructions(&id, &markdown, eligible)
                    .await
            }
        });
        // Only a panic in the claim task fails the join; send the raw text.
        claim
            .await
            .unwrap_or_else(|_| req.assembled_markdown.clone())
    } else {
        req.assembled_markdown.clone()
    };
    match state
        .acp_supervisor
        .send_prompt(&id, &text, &req.assembled_markdown, &[])
        .await
    {
        Ok(()) => {
            if !journaled {
                state
                    .session_service
                    .consume_default_instructions_after_acceptance(&id, Some(submission))
                    .await;
            }
            StatusCode::ACCEPTED.into_response()
        }
        Err(SupervisorError::UnknownSession(_)) if needs_resume => worker_not_ready(),
        Err(SupervisorError::Acp(AcpError::ConnectionUnavailable(unavailability))) => {
            prompt_connection_unavailable(unavailability, false)
        }
        Err(e) => supervisor_error_response("prompt failed", &e),
    }
}

/// Serve a persisted prompt attachment, scoped by session id.
pub async fn acp_attachment(
    State(state): State<Arc<AppState>>,
    Path((id, attachment_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    use axum::http::header;
    match state.acp_event_store.load_attachment(&id, &attachment_id) {
        Some((mime, bytes)) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (
                    header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable".to_string(),
                ),
            ],
            bytes,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "attachment not found").into_response(),
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelPromptRequest {
    if_turn_seq: Option<u64>,
    #[serde(default)]
    host_prompt_intent: Option<uuid::Uuid>,
}

/// Cancel the in-flight turn, ordered behind any prompt submission in flight.
/// The guard can also be held by a queue drain or a rename, so a long wait is
/// logged: the UI shows no progress meanwhile.
///
/// An optional body `{"if_turn_seq": n}` cancels only the turn that began at
/// event `n`; any other turn gets a 409 `stale_target` and nothing is sent.
pub async fn acp_cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let request = if body.iter().all(u8::is_ascii_whitespace) {
        CancelPromptRequest::default()
    } else {
        match serde_json::from_slice::<CancelPromptRequest>(&body) {
            Ok(request) => request,
            Err(error) => {
                return crate::server::api::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_body",
                    error.to_string(),
                )
            }
        }
    };
    if request.if_turn_seq.is_some() && request.host_prompt_intent.is_some() {
        return crate::server::api::api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "Specify only one cancel target".to_owned(),
        );
    }
    cancel_turn(state, id, request.if_turn_seq, request.host_prompt_intent).await
}

/// `POST /acp/cancel/{if_turn_seq}`: the conditional cancel as its own route,
/// so a Daemon that predates it answers 404 instead of cancelling unconditionally.
pub async fn acp_cancel_turn(
    State(state): State<Arc<AppState>>,
    Path((id, if_turn_seq)): Path<(String, u64)>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    cancel_turn(state, id, Some(if_turn_seq), None).await
}

async fn cancel_turn(
    state: Arc<AppState>,
    id: String,
    if_turn_seq: Option<u64>,
    host_prompt_intent: Option<uuid::Uuid>,
) -> Response {
    let waited_from = std::time::Instant::now();
    let _submission = state
        .session_service
        .prompt_submission_for_session(&id)
        .await;
    let waited = waited_from.elapsed();
    if waited >= CANCEL_SUBMISSION_WAIT_WARN {
        tracing::warn!(
            target: "http.api.acp",
            session = %id,
            waited_ms = waited.as_millis(),
            "cancel waited on the session's prompt submission; the UI showed no \
             progress for that long"
        );
    }
    let expect = match if_turn_seq {
        Some(seq) => match resolve_turn(&state, &id, seq).await {
            Ok(identity) => Some(identity),
            Err(resp) => return resp,
        },
        None => None,
    };
    let cancel = async {
        if host_prompt_intent.is_some() {
            state
                .acp_supervisor
                .cancel_prompt_with_intent(&id, None, host_prompt_intent)
                .await
        } else {
            state.acp_supervisor.cancel_prompt(&id, expect).await
        }
    };
    // Only a named cancel waits for the connection's reply.
    let cancelled = if expect.is_some() {
        tokio::time::timeout(CANCEL_REPLY_TIMEOUT, cancel)
            .await
            .unwrap_or_else(|_| {
                Err(SupervisorError::Acp(AcpError::Transport(
                    "cancel reply timed out".into(),
                )))
            })
    } else {
        cancel.await
    };
    match cancelled {
        Ok(CancelOutcome::Stale) => stale_target_response(&state, &id).await,
        Ok(outcome) => {
            tracing::info!(
                target: "acp.supervisor",
                session = %id,
                waited_ms = waited.as_millis(),
                ?outcome,
                "turn cancelled"
            );
            let disposition = if outcome == CancelOutcome::Cancelling {
                "cancelling"
            } else {
                "requested"
            };
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "disposition": disposition })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::warn!(target: "acp.supervisor", session = %id, error = %e, "turn cancel failed");
            supervisor_error_response("cancel failed", &e)
        }
    }
}

/// Cancel one subagent without ending the turn. The child's own id must have
/// been announced with the `cancel` capability.
pub async fn acp_cancel_subagent(
    State(state): State<Arc<AppState>>,
    Path((id, child_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    match state.acp_supervisor.cancel_subagent(&id, &child_id).await {
        Ok(true) => StatusCode::ACCEPTED.into_response(),
        Ok(false) => (StatusCode::CONFLICT, "subagent cannot be cancelled").into_response(),
        Err(e) => {
            tracing::warn!(target: "acp.supervisor", session = %id, child = %child_id, error = %e, "subagent cancel failed");
            supervisor_error_response("subagent cancel failed", &e)
        }
    }
}

/// Escape hatch for a stuck spinner (#1100). Deliberately skips the submission
/// guard so it never queues.
pub async fn acp_force_end_turn(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    tracing::info!(target: "acp.supervisor", session = %id, "turn force-ended");
    state.acp_supervisor.force_end_turn(&id).await;
    StatusCode::ACCEPTED.into_response()
}

pub async fn resolve_approval(
    State(state): State<Arc<AppState>>,
    Path((id, nonce_str)): Path<(String, String)>,
    req: Result<Json<ResolveApprovalRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    // A pane runtime answers through its plugin transport, so the nonce's
    // prefix decides which broker owns the answer. Only the pane route needs
    // the Session's instance lock: it is held across the answer so a restart
    // cannot swap the launch mid-delivery. A worker approval must not wait
    // behind a same-Session adapter install, which holds that lock for up to
    // 180 s while the native request's deadline is 15 s.
    if nonce_str.starts_with(crate::plugin::agent_integration::PANE_NONCE_PREFIX) {
        let lock = state.instance_lock(&id).await;
        let instance_guard = lock.lock_owned().await;
        if let Some(instance) = crate::server::api::find_instance(&state, &id).await {
            if !instance.is_structured() {
                if let Err(blocked) = instance.ensure_startable() {
                    return crate::server::api::start_blocked_response(blocked);
                }
                let approvals = state.pane_approvals.clone();
                let nonce_for_pane = nonce_str.clone();
                let decision = req.decision;
                let option_id = req.option_id.clone();
                let answered = tokio::task::spawn_blocking(move || {
                    let _instance_guard = instance_guard;
                    super::pane_answer(&instance, &approvals, &nonce_for_pane, decision, option_id)
                })
                .await;
                match answered {
                    Ok(super::PaneAnswer::NotPane) => {}
                    Ok(super::PaneAnswer::Answered) => {
                        // The accepted choice stays published while the report still
                        // names the prompt, so refresh the row with its retry state.
                        state.runtime.bump_projection();
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    Ok(super::PaneAnswer::Gone(message)) => {
                        return (
                            StatusCode::NOT_FOUND,
                            crate::daemon::ApiErrorCode::PendingTargetGone.header(),
                            message.to_string(),
                        )
                            .into_response()
                    }
                    Ok(super::PaneAnswer::Unverifiable(message)) => {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            crate::daemon::ApiErrorCode::ApprovalUnverifiable.header(),
                            axum::Json(serde_json::json!({
                                "error": "approval_unverifiable",
                                "message": message,
                            })),
                        )
                            .into_response()
                    }
                    Ok(super::PaneAnswer::WakeFailed(message)) => {
                        // The decision is accepted but the pane still awaits its keys, so
                        // the row now carries the accepted choice and its retry state.
                        state.runtime.bump_projection();
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            crate::daemon::ApiErrorCode::ApprovalWakeFailed.header(),
                            axum::Json(serde_json::json!({
                                "error": "approval_wake_failed",
                                "message": format!(
                                    "the decision is recorded but the pane was not woken: {message}"
                                ),
                            })),
                        )
                            .into_response();
                    }
                    Ok(super::PaneAnswer::Refused(message)) => {
                        return (
                            StatusCode::CONFLICT,
                            crate::daemon::ApiErrorCode::ApprovalRefused.header(),
                            axum::Json(serde_json::json!({
                                "error": "approval_refused",
                                "message": message,
                            })),
                        )
                            .into_response()
                    }
                    Err(error) => {
                        tracing::error!(target: "http.api.acp", session = %id, %error,
                            "pane approval task failed");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "pane approval failed")
                            .into_response();
                    }
                }
            }
        }
    }
    let nonce = Nonce(nonce_str.clone());
    // A dismissal must not go through option matching, which would send the
    // first reject option as the user's answer (#3741).
    let outcome = if let Some(pending) = state
        .session_service
        .acp_control_cache
        .original_responders(&id)
    {
        use crate::acp::acp_client::pending::{self, ApprovalResolutionMessage};
        let message = match req.decision {
            ApprovalDecisionWire::Cancelled => ApprovalResolutionMessage::Cancelled,
            decision => ApprovalResolutionMessage::Decision {
                decision: decision.into(),
                option_id: req.option_id,
            },
        };
        pending::resolve_approval(&pending, &nonce, message)
            .await
            .map_err(SupervisorError::Acp)
    } else {
        match req.decision {
            ApprovalDecisionWire::Cancelled => {
                state.acp_supervisor.cancel_permission(&id, nonce).await
            }
            decision => {
                state
                    .acp_supervisor
                    .resolve_permission(&id, nonce, decision.into(), req.option_id)
                    .await
            }
        }
    };
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // The nonce echo lets clients match the 404 to the card (#1821).
        Err(SupervisorError::Acp(AcpError::UnknownNonce)) => (
            StatusCode::NOT_FOUND,
            crate::daemon::ApiErrorCode::PendingTargetGone.header(),
            format!("no pending approval with nonce {nonce_str}"),
        )
            .into_response(),
        Err(e) => supervisor_error_response("resolve failed", &e),
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResolveElicitationRequest {
    Accept {
        #[serde(default)]
        answers: std::collections::BTreeMap<String, crate::acp::elicitations::AnswerValue>,
    },
    Open {},
    OpenCallback {
        callback_url: String,
    },
    Decline {},
    Cancel {},
}

fn callback_error_response(error: crate::acp::acp_client::ElicitationCallbackError) -> Response {
    use crate::acp::acp_client::ElicitationCallbackError;
    use crate::daemon::ApiErrorCode;
    let code = match error {
        ElicitationCallbackError::Unsupported | ElicitationCallbackError::Invalid => {
            ApiErrorCode::ElicitationCallbackInvalid
        }
        ElicitationCallbackError::Sandbox | ElicitationCallbackError::DaemonPort => {
            ApiErrorCode::ElicitationCallbackRefused
        }
        ElicitationCallbackError::Failed => ApiErrorCode::ElicitationCallbackFailed,
        ElicitationCallbackError::Busy => ApiErrorCode::ElicitationCallbackBusy,
    };
    crate::server::api::api_error_with_code_header(code, error.to_string())
}

/// Resolve a pending form or URL elicitation.
pub async fn resolve_elicitation(
    State(state): State<Arc<AppState>>,
    Path((id, nonce_str)): Path<(String, String)>,
    session: Option<axum::Extension<crate::server::auth::AuthenticatedBrowserSession>>,
    principal: Option<axum::Extension<crate::server::principal::Principal>>,
    req: Result<Json<ResolveElicitationRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let nonce = Nonce(nonce_str.clone());
    let (resolution, callback_url) = match req {
        ResolveElicitationRequest::Accept { answers } => {
            (ElicitationResolution::Accept { answers }, None)
        }
        ResolveElicitationRequest::Open {} => (ElicitationResolution::Open, None),
        ResolveElicitationRequest::OpenCallback { callback_url } => {
            (ElicitationResolution::Open, Some(callback_url))
        }
        ResolveElicitationRequest::Decline {} => (ElicitationResolution::Decline, None),
        ResolveElicitationRequest::Cancel {} => (ElicitationResolution::Cancel, None),
    };
    let result = if let Some(callback_url) = callback_url {
        let local_owner = crate::server::principal::authorize(
            principal.as_deref(),
            crate::server::principal::Capability::SkipElevation,
        );
        if let Err(response) = crate::server::api::mutation_guard::mutation_gate(
            &state,
            session.as_deref(),
            local_owner,
        )
        .await
        {
            return response;
        }
        let callback_state = state.clone();
        state
            .runtime
            .work
            .run("elicitation_callback", async move {
                if let Some(pending) = callback_state
                    .session_service
                    .acp_control_cache
                    .original_responders(&id)
                {
                    crate::acp::acp_client::pending::forward_elicitation_callback(
                        &pending,
                        nonce,
                        &callback_url,
                        &callback_state.listening_ports,
                    )
                    .await
                    .map_err(SupervisorError::Acp)
                } else {
                    callback_state
                        .acp_supervisor
                        .forward_elicitation_callback(
                            &id,
                            nonce,
                            &callback_url,
                            &callback_state.listening_ports,
                        )
                        .await
                }
            })
            .await
            .unwrap_or_else(|_| {
                Err(AcpError::from(crate::acp::acp_client::ElicitationCallbackError::Failed).into())
            })
    } else if let Some(pending) = state
        .session_service
        .acp_control_cache
        .original_responders(&id)
    {
        crate::acp::acp_client::pending::resolve_elicitation(&pending, &nonce, resolution)
            .await
            .map_err(SupervisorError::Acp)
    } else {
        state
            .acp_supervisor
            .resolve_elicitation(&id, nonce, resolution)
            .await
    };
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(SupervisorError::Acp(AcpError::UnknownNonce)) => (
            StatusCode::NOT_FOUND,
            crate::daemon::ApiErrorCode::PendingTargetGone.header(),
            format!("no pending elicitation with nonce {nonce_str}"),
        )
            .into_response(),
        Err(SupervisorError::Acp(AcpError::ElicitationCallback(error))) => {
            callback_error_response(error)
        }
        // The elicitation stays pending, so the client can correct and resubmit.
        Err(SupervisorError::Acp(AcpError::InvalidAnswer(msg))) => {
            (StatusCode::UNPROCESSABLE_ENTITY, msg).into_response()
        }
        Err(e) => supervisor_error_response("resolve failed", &e),
    }
}

#[cfg(test)]
mod tests;
