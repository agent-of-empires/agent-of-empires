//! The ACP event listener: turning agent events into session status,
//! unread marks, and stored session ids.

use crate::acp::state::AcpSessionChange;
use crate::server::push::{publish_boot_seed, publish_status_change, StatusChange};
use crate::session::status_change::PublicationFence;
use crate::session::Instance;
use crate::session::Status;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, RwLock};

use super::state::{instance_lock_in, AppState};
#[cfg(test)]
pub(crate) use crate::acp::startup_claim::retry_test_gate;
use crate::acp::startup_claim::{
    neutral_after_retry_failure, RetryStartupPublication, RetryStartupReport, StartupErrorClaim,
};
pub(crate) use crate::acp::startup_claim::{RetryAttempt, RetryOrigin, RetryStarting};
use crate::acp::state::Event;
use crate::server::{acp_ws, api};

#[cfg(test)]
struct AssignmentPause {
    session_id: String,
    seq: Option<u64>,
    matches: fn(&Event) -> bool,
    arrived: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
    applied: tokio::sync::oneshot::Sender<()>,
}

#[cfg(test)]
static ASSIGNMENT_PAUSE: std::sync::Mutex<Option<AssignmentPause>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct AssignmentListenerGate {
    pub arrived: tokio::sync::oneshot::Receiver<()>,
    pub release: tokio::sync::oneshot::Sender<()>,
    pub applied: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
pub(crate) fn pause_assignment_listener_for_test(
    session_id: &str,
    seq: u64,
) -> AssignmentListenerGate {
    assignment_listener_gate_for_test(session_id, Some(seq))
}

#[cfg(test)]
fn assignment_listener_gate_for_test(session_id: &str, seq: Option<u64>) -> AssignmentListenerGate {
    listener_gate_for_test(session_id, seq, |event| {
        matches!(event, Event::AcpSessionAssigned { .. })
    })
}

#[cfg(test)]
fn listener_gate_for_test(
    session_id: &str,
    seq: Option<u64>,
    matches: fn(&Event) -> bool,
) -> AssignmentListenerGate {
    let (arrived, arrival) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (applied, application) = tokio::sync::oneshot::channel();
    let mut pending = ASSIGNMENT_PAUSE.lock().unwrap();
    assert!(pending.is_none(), "another assignment gate is installed");
    *pending = Some(AssignmentPause {
        session_id: session_id.to_owned(),
        seq,
        matches,
        arrived,
        release: released,
        applied,
    });
    AssignmentListenerGate {
        arrived: arrival,
        release,
        applied: application,
    }
}

#[cfg(test)]
struct AssignmentApplicationAck(Option<tokio::sync::oneshot::Sender<()>>);

#[cfg(test)]
impl Drop for AssignmentApplicationAck {
    fn drop(&mut self) {
        if let Some(applied) = self.0.take() {
            _ = applied.send(());
        }
    }
}

#[cfg(test)]
async fn pause_assignment_for_test(
    frame: &crate::acp::protocol::AcpBroadcastFrame,
) -> AssignmentApplicationAck {
    let pause = {
        let mut pending = ASSIGNMENT_PAUSE.lock().unwrap();
        if pending.as_ref().is_some_and(|pause| {
            pause.session_id == frame.session_id
                && pause.seq.is_none_or(|seq| seq == frame.seq)
                && (pause.matches)(&frame.event)
        }) {
            pending.take()
        } else {
            None
        }
    };
    let Some(pause) = pause else {
        return AssignmentApplicationAck(None);
    };
    let ack = AssignmentApplicationAck(Some(pause.applied));
    _ = pause.arrived.send(());
    _ = pause.release.await;
    ack
}

/// Applies live status, unread and session-id observations.
/// One line per lifecycle frame. Approval lines carry the call id, never the
/// title: for Bash-style tools the title is the full command.
/// `Failed` carries the one-shot's last output line, which the one-shot already logged at debug;
/// the warning names only the outcome so child text never reaches the default level.
fn log_smart_rename_outcome(
    session: &str,
    result: &Result<(), crate::server::smart_rename::SmartRenameError>,
) {
    use crate::server::smart_rename::SmartRenameError;
    match result {
        Ok(()) => {}
        Err(SmartRenameError::Skipped(reason)) => {
            tracing::debug!(target: "smart_rename", session = %session, reason = %reason, "smart rename skipped")
        }
        Err(SmartRenameError::TimedOut) => {
            tracing::warn!(target: "smart_rename", session = %session, "smart rename timed out")
        }
        Err(SmartRenameError::Failed(_)) => {
            tracing::warn!(target: "smart_rename", session = %session, "smart rename failed")
        }
    }
}

fn log_frame(frame: &crate::acp::protocol::AcpBroadcastFrame) {
    match frame.event.as_ref() {
        Event::ApprovalRequested { approval } => tracing::info!(
            target: "acp.event_listener",
            session = %frame.session_id,
            call = %approval.tool_call.id,
            kind = %approval.tool_call.kind,
            destructive = approval.destructive,
            nonce = %approval.nonce.0,
            "approval requested"
        ),
        Event::ApprovalResolved { nonce, decision } => tracing::info!(
            target: "acp.event_listener",
            session = %frame.session_id,
            nonce = %nonce.0,
            ?decision,
            "approval resolved"
        ),
        Event::ElicitationRequested { elicitation } => tracing::info!(
            target: "acp.event_listener",
            session = %frame.session_id,
            nonce = %elicitation.nonce.0,
            url_mode = matches!(elicitation.kind, crate::acp::elicitations::ElicitationKind::Url { .. }),
            "elicitation requested"
        ),
        Event::ElicitationResolved { nonce, outcome, .. } => tracing::info!(
            target: "acp.event_listener",
            session = %frame.session_id,
            nonce = %nonce.0,
            ?outcome,
            "question answered"
        ),
        Event::ConversationCompactionStarted => tracing::info!(
            target: "acp.event_listener",
            session = %frame.session_id,
            "compaction started"
        ),
        Event::ConversationCompacted => tracing::info!(
            target: "acp.event_listener",
            session = %frame.session_id,
            "compaction completed"
        ),
        Event::ConversationCompactionFailed => tracing::warn!(
            target: "acp.event_listener",
            session = %frame.session_id,
            "compaction failed"
        ),
        Event::ConversationCompactionSummary {
            compaction_id,
            text,
        } => tracing::debug!(
            target: "acp.event_listener",
            session = %frame.session_id,
            compaction_id,
            summary_len = text.len(),
            "compaction summary recorded"
        ),
        Event::PromptRejected { reason, .. } => tracing::warn!(
            target: "acp.event_listener",
            session = %frame.session_id,
            reason,
            "prompt rejected"
        ),
        Event::CancelRequested { escalates_at } => tracing::debug!(
            target: "acp.event_listener",
            session = %frame.session_id,
            escalates_at = %escalates_at,
            "turn cancel requested"
        ),
        Event::ModeSwitchFailed { mode_id, reason } => tracing::warn!(
            target: "acp.event_listener",
            session = %frame.session_id,
            mode_id,
            reason,
            "mode switch failed"
        ),
        Event::ConfigOptionSwitchFailed {
            config_id,
            value,
            reason,
        } => tracing::warn!(
            target: "acp.event_listener",
            session = %frame.session_id,
            config_id,
            value,
            reason,
            "config option switch failed"
        ),
        _ => {}
    }
}

/// One pending approval or question, by the nonce that identifies it.
#[derive(Clone, Copy)]
enum PendingRequest<'a> {
    Approval(&'a crate::acp::approvals::Nonce),
    Elicitation(&'a crate::acp::approvals::Nonce),
}

impl PendingRequest<'_> {
    fn is_pending(self, fold: &crate::acp::state::AcpState) -> bool {
        match self {
            Self::Approval(nonce) => fold.pending_approvals.iter().any(|a| a.nonce == *nonce),
            Self::Elicitation(nonce) => fold.pending_elicitations.iter().any(|e| e.nonce == *nonce),
        }
    }
}

/// Puts back the waiting a pending request holds, which a replayed `Running` may have replaced.
async fn reassert_held_waiting(state: &AppState) {
    let mut instances = state.instances.write().await;
    for inst in instances.iter_mut() {
        let held = state.access_requests.hold(&inst.id, inst.status);
        if held != inst.status {
            apply_status_intent(inst, StatusPolicy::Authoritative, held, &state.status_tx);
        }
    }
}

/// Attempts at reading the fold after the window, and the pause between them.
const PENDING_READ_ATTEMPTS: u32 = 3;
const PENDING_READ_RETRY: Duration = Duration::from_millis(100);

/// Whether a delayed approval or question push should still go out after the
/// configured response window: the request itself must still be pending, and
/// its session must still be answerable. Retention pins attention request and
/// resolve rows, so the post-wait fold reads the request's own pending state
/// even when the cache was cold. Stops waiting when the daemon starts shutting
/// down, so the drain is not held past its cleanup deadline.
async fn response_window_allows(
    state: &AppState,
    session_id: &str,
    wait: Duration,
    request: PendingRequest<'_>,
) -> bool {
    if wait.is_zero() {
        return true;
    }
    // Warm the live fold so the post-wait check reads memory. Correctness does
    // not depend on this: retention pins the request and resolve rows, so a cold
    // fold after the wait would still see the request. Raced against shutdown
    // because the read is a blocking scan this task would otherwise hold the
    // drain open for.
    tokio::select! {
        _ = state.session_service.fold_control_state(session_id) => {}
        _ = state.runtime.work.shutdown.cancelled() => return false,
    }
    if !response_window_elapses(state, wait).await {
        return false;
    }
    pending_after_wait(state, session_id, request).await
        && session_still_answerable(state, session_id).await
}

/// Sleeps out the window. `false` when shutdown ends it first, because
/// `RuntimeWork::drain` joins this task and must not wait on the window.
async fn response_window_elapses(state: &AppState, wait: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(wait) => true,
        _ = state.runtime.work.shutdown.cancelled() => false,
    }
}

/// The request's pending state once the window is over. A failed read folds an
/// empty state, which must not be mistaken for an answered request, so it is
/// retried and then treated as still pending.
async fn pending_after_wait(
    state: &AppState,
    session_id: &str,
    request: PendingRequest<'_>,
) -> bool {
    for attempt in 0..PENDING_READ_ATTEMPTS {
        let read = tokio::select! {
            read = state.session_service.fold_control_state(session_id) => read,
            _ = state.runtime.work.shutdown.cancelled() => return false,
        };
        if let Ok(fold) = read {
            return request.is_pending(&fold);
        }
        if attempt + 1 < PENDING_READ_ATTEMPTS {
            tokio::select! {
                _ = tokio::time::sleep(PENDING_READ_RETRY) => {}
                _ = state.runtime.work.shutdown.cancelled() => return false,
            }
        }
    }
    true
}

/// Whether the push still points at a request the user can answer. A stop leaves
/// the request in the durable log until the next attach sweeps it, and a delete
/// leaves the cached fold behind, so the pending check alone would push for a
/// request no device can settle.
async fn session_still_answerable(state: &AppState, session_id: &str) -> bool {
    let listed = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .find(|inst| inst.id == session_id)
            .is_some_and(|inst| !inst.is_trashed())
    };
    listed
        && state.acp_supervisor.worker_state(session_id).await
            == crate::daemon::AcpWorkerState::Running
}

/// Seed deferred sessions whose logs moved, then replay turn ends the dropped
/// frames carried.
async fn recover_after_lag(state: &Arc<AppState>, skipped: u64) {
    tracing::warn!(
        target: "acp.event_listener",
        skipped,
        "broadcast lagged; status and acp_session_id may briefly desync"
    );
    for id in deferred_sessions_past_boot(state).await {
        seed_boot_status(state, &id).await;
    }
    let recovered = recover_structured_unread_after_lag(
        &state.instances,
        &state.session_service,
        &state.instance_locks,
        state.file_watch.clone(),
        &state.status_tx,
        &state.retry_starting,
        &state.boot_seeds,
    )
    .await;
    let retry_ids: Vec<_> = state
        .retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for id in retry_ids {
        recover_missed_retry_assignment(state, &id).await;
    }
    reassert_held_waiting(state).await;
    if recovered > 0 {
        tracing::info!(
            target: "acp.event_listener",
            skipped,
            recovered,
            "replayed turn-end unread marks missed by the lagged frames"
        );
    }
}

/// Subscribes when called, not when first polled, so a caller can create it before whatever
/// publishes and spawn it later.
pub(super) fn acp_event_listener(
    state: Arc<AppState>,
) -> impl Future<Output = ()> + Send + 'static {
    let rx = state.acp_events_tx.subscribe();
    listen_to_acp_events(state, rx)
}

async fn listen_to_acp_events(
    state: Arc<AppState>,
    mut rx: tokio::sync::broadcast::Receiver<super::AcpBroadcastFrame>,
) {
    'frames: loop {
        let received = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => return,
            frame = rx.recv() => frame,
        };
        let frame = match received {
            Ok(f) => f,
            // Unread is edge-triggered; replay missed durable turn ends.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                recover_after_lag(&state, skipped).await;
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                tracing::debug!(
                    target: "acp.event_listener",
                    "broadcast channel closed; listener exiting"
                );
                return;
            }
        };
        log_frame(&frame);
        #[cfg(test)]
        let _assignment_applied = pause_assignment_for_test(&frame).await;
        let current = frame.scope != crate::acp::protocol::AcpEventScope::HistoryOnly;
        let original_terminal = frame
            .operation
            .is_some_and(|operation| operation.outcome.is_some())
            && matches!(
                frame.event.as_ref(),
                Event::Stopped { .. } | Event::PromptRuntimeError { .. }
            );
        // Resource custody has its own exact allocation identity. It may update
        // background status without promoting its historical scope to Current.
        let resource_effect = frame.resource_ref.is_some()
            && (frame.native_origin.is_some() || frame.host_action)
            && status_policy(frame.event.as_ref()) == Some(StatusPolicy::Background);
        let resolved_callback = matches!(
            frame.event.as_ref(),
            Event::ApprovalResolved { .. } | Event::ElicitationResolved { .. }
        );
        let original_request = if !current
            && matches!(
                frame.event.as_ref(),
                Event::ApprovalRequested { .. } | Event::ElicitationRequested { .. }
            ) {
            match state
                .session_service
                .acp_control_cache
                .is_live_original_request(&frame.session_id, frame.seq, &frame.event)
                .await
            {
                Ok(live) => live,
                Err(error) => {
                    tracing::warn!(target: "acp.event_listener", %error, "read Original attention request");
                    false
                }
            }
        } else {
            false
        };
        if frame
            .native_autonomous
            .as_ref()
            .is_some_and(|autonomous| autonomous.qualified)
        {
            let projected = match frame.sidebar_status {
                Some(projected) => Some(projected),
                None => {
                    state
                        .session_service
                        .sidebar_status_at(&frame.session_id, frame.seq)
                        .await
                }
            };
            if let Some(projected) = projected {
                persist_native_runtime_observation(
                    &state,
                    &frame,
                    None,
                    Some((StatusPolicy::Background, projected)),
                    None,
                )
                .await;
            }
            continue;
        }
        if !current
            && !frame.host_action
            && !original_terminal
            && !resolved_callback
            && !original_request
            && !resource_effect
        {
            continue;
        }

        // Detect wake-fire.
        if matches!(
            frame.event.as_ref(),
            crate::acp::state::Event::UserPromptSent { .. }
        ) {
            match state
                .acp_event_store
                .fired_wakeup_for_prompt(&frame.session_id, frame.seq)
            {
                Some((at, reason)) => {
                    let session_id = frame.session_id.clone();
                    let session_title = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|i| i.id == session_id)
                        .map(|i| i.title.clone())
                        .unwrap_or_default();
                    tracing::info!(
                        target: "acp.wakeup",
                        session = %session_id,
                        prompt_seq = frame.seq,
                        wake_at = %at,
                        reason = ?reason,
                        "wake-fire detected; dispatching push notification"
                    );
                    let state_for_push = state.clone();
                    state
                        .runtime
                        .work
                        .spawn("server.acp_event_effect", async move {
                            crate::server::push::fire_wake_fired_push(
                                state_for_push,
                                &session_id,
                                &session_title,
                                reason.as_deref(),
                            )
                            .await;
                        });
                }
                None => {
                    tracing::trace!(
                        target: "acp.wakeup",
                        session = %frame.session_id,
                        prompt_seq = frame.seq,
                        "UserPromptSent: no fired-wake match (regular follow-up)"
                    );
                }
            }
        }

        // Approval pushes bypass active-session suppression but wait out the configured
        // response window first, so answering from the TUI or dashboard sends nothing.
        if let crate::acp::state::Event::ApprovalRequested { approval } = frame.event.as_ref() {
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let approval = approval.clone();
            let nonce = approval.nonce.clone();
            let seq = frame.seq;
            let wait = Duration::from_secs(state.web_config.notify_wait_for_response_secs);
            state
                .runtime
                .work
                .spawn("server.acp_attention_push", async move {
                    let deliver = response_window_allows(
                        &state_for_push,
                        &session_id,
                        wait,
                        PendingRequest::Approval(&nonce),
                    )
                    .await;
                    if !deliver {
                        return;
                    }
                    acp_ws::trigger_approval_push(&state_for_push, &session_id, &approval, seq)
                        .await;
                });
        }

        // Retract resolved approvals.
        if let crate::acp::state::Event::ApprovalResolved { nonce, decision } = frame.event.as_ref()
        {
            record_approval_decision(&state, *decision);
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let nonce = nonce.0.clone();
            let seq = frame.seq;
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    acp_ws::trigger_approval_clear_push(&state_for_push, &session_id, &nonce, seq)
                        .await;
                });
        }

        // Questions use the same push policy as approvals, including the response window.
        if let crate::acp::state::Event::ElicitationRequested { elicitation } = frame.event.as_ref()
        {
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let elicitation = elicitation.clone();
            let nonce = elicitation.nonce.clone();
            let seq = frame.seq;
            let wait = Duration::from_secs(state.web_config.notify_wait_for_response_secs);
            state
                .runtime
                .work
                .spawn("server.acp_attention_push", async move {
                    let deliver = response_window_allows(
                        &state_for_push,
                        &session_id,
                        wait,
                        PendingRequest::Elicitation(&nonce),
                    )
                    .await;
                    if !deliver {
                        return;
                    }
                    acp_ws::trigger_question_push(&state_for_push, &session_id, &elicitation, seq)
                        .await;
                });
        }

        // Retract answered questions.
        if let crate::acp::state::Event::ElicitationResolved { nonce, .. } = frame.event.as_ref() {
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let nonce = nonce.0.clone();
            let seq = frame.seq;
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    acp_ws::trigger_question_clear_push(&state_for_push, &session_id, &nonce, seq)
                        .await;
                });
        }
        if !current && !frame.host_action && !original_terminal && !resource_effect {
            continue;
        }

        // Retain advertised options for settings without a live session.
        if let crate::acp::state::Event::ConfigOptionsUpdated { options } = frame.event.as_ref() {
            if !options.is_empty() {
                let agent = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|i| i.id == frame.session_id)
                    .map(|i| {
                        i.agent_name
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(i.tool.as_str())
                            .to_string()
                    });
                if let Some(agent) = agent {
                    let options = options.clone();
                    let now = crate::time::Timestamp::now().to_rfc3339();
                    let recorded = tokio::task::spawn_blocking(move || {
                        if let Err(e) = crate::acp::option_catalog::record(&agent, &options, now) {
                            tracing::warn!(
                                target: "acp.event_listener",
                                agent = %agent,
                                error = %e,
                                "failed to record acp option catalog"
                            );
                        }
                    })
                    .await;
                    if let Err(error) = recorded {
                        tracing::warn!(target: "acp.event_listener", %error, "option catalog task failed");
                    }
                }
            }
        }

        // Smart-rename defer.
        let should_rename = matches!(
            frame.event.as_ref(),
            crate::acp::state::Event::Stopped { .. }
        ) && {
            let attempted = state
                .smart_rename_attempted
                .lock()
                .expect("smart_rename_attempted poisoned");
            let inflight = state
                .smart_rename_inflight
                .lock()
                .expect("smart_rename_inflight poisoned");
            crate::server::smart_rename::should_trigger_smart_rename(
                frame.event.as_ref(),
                &frame.session_id,
                &attempted,
                &inflight,
            )
        };
        // `try_smart_rename` refuses these too, but only after the history read.
        let should_rename = should_rename
            && state
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == frame.session_id)
                .is_some_and(|i| {
                    i.is_structured()
                        && crate::session::civilizations::is_default_civ_name(&i.title)
                });
        if should_rename {
            if let Some((first_user_prompt, agent_prose)) =
                state.acp_event_store.first_turn_context(
                    &frame.session_id,
                    crate::session::smart_rename::FIRST_TURN_AGENT_BYTES,
                )
            {
                let state_for_rename = state.clone();
                let session_id = frame.session_id.clone();
                let context = crate::session::smart_rename::render_first_turn(
                    &first_user_prompt,
                    &agent_prose,
                );
                state
                    .runtime
                    .work
                    .spawn("server.acp_event_effect", async move {
                        let result = crate::server::smart_rename::try_smart_rename(
                            state_for_rename,
                            session_id.clone(),
                            crate::session::smart_rename::SmartRenameInput {
                                first_user_prompt,
                                context,
                            },
                            false,
                        )
                        .await;
                        log_smart_rename_outcome(&session_id, &result);
                    });
            } else {
                // The first prompt must be durable before its turn completes.
                tracing::debug!(
                    target: "smart_rename",
                    session = %frame.session_id,
                    "trigger fired but event store has no first-turn context; skipping"
                );
            }
        }

        // Conversation-summary defer.
        let should_summarize = matches!(
            frame.event.as_ref(),
            crate::acp::state::Event::Stopped { .. }
        ) && {
            let inflight = state
                .summary_inflight
                .lock()
                .expect("summary_inflight poisoned");
            crate::server::conversation_summary::should_trigger_summary(
                frame.event.as_ref(),
                &frame.session_id,
                &inflight,
            )
        };
        if should_summarize {
            let state_for_summary = state.clone();
            let session_id = frame.session_id.clone();
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    crate::server::conversation_summary::try_conversation_summary(
                        state_for_summary,
                        session_id,
                        crate::server::conversation_summary::SummaryTrigger::Auto,
                    )
                    .await;
                });
        }

        // The sink folds before broadcasting, so a frame published to a warm
        // cache carries its own status and no later reader depends on how far
        // the fold has run. A frame published cold (right after a restart with
        // a reattached worker) carries none and is rebuilt from the log.
        // Failed persistence is a history-only notice; qualified failed native
        // observations remain private in the cache's failure lane.
        let native_subject = frame
            .native_subject
            .or_else(|| frame.event.native_subject());
        // A daemon launch failure can be reported before a worker exists.
        // Its host marker authorizes the sidebar transition, not native control.
        let host_startup_error = frame.host_action
            && native_subject.is_none()
            && matches!(frame.event.as_ref(), Event::AgentStartupError { .. });
        let native_idle_origin = legacy_idle_status_origin(&frame);
        let status_policy = if native_idle_origin.is_some()
            && matches!(frame.event.as_ref(), Event::TurnStarted { .. })
        {
            Some(StatusPolicy::Authoritative)
        } else if current || original_terminal || resource_effect || host_startup_error {
            status_policy_for_subject(frame.event.as_ref(), native_subject)
        } else {
            None
        };
        // Check before a projection can wait for install. Native frames must requalify
        // against the control fold even when they carried a warm sidebar status.
        let status_policy = if status_policy.is_some()
            && (frame.sidebar_status.is_none() || native_subject.is_some())
        {
            let rows = state.instances.read().await;
            let retired = state.acp_supervisor.retired_through(&frame.session_id);
            status_policy.filter(|_| {
                !rows
                    .iter()
                    .find(|row| row.id == frame.session_id)
                    .is_some_and(|row| {
                        retired_before_retry(&state.retry_starting, row, frame.seq, retired)
                    })
            })
        } else {
            status_policy
        };
        let status_update = match (status_policy, frame.event.as_ref()) {
            (Some(policy), _) if native_subject.is_some() => {
                let Ok(mut fold) = state
                    .session_service
                    .fold_control_state(&frame.session_id)
                    .await
                else {
                    continue;
                };
                if fold.last_seq < frame.seq {
                    if let Err(error) =
                        fold.apply_scoped_event(frame.seq, &frame.event, &frame.view_metadata())
                    {
                        tracing::warn!(target: "acp.event_listener", session = %frame.session_id, %error, "control fold failed");
                        continue;
                    }
                }
                Some((policy, fold.sidebar_status()))
            }
            (Some(policy), crate::acp::state::Event::AgentStartupError { .. }) => {
                Some((policy, Status::Error))
            }
            (Some(policy), _) => match frame.sidebar_status {
                Some(projected) => Some((policy, projected)),
                None => state
                    .session_service
                    .sidebar_status_at(&frame.session_id, frame.seq)
                    .await
                    .map(|projected| (policy, projected)),
            },
            (None, _) => None,
        };
        if boot_seed_head(&state.boot_seeds, &frame.session_id).is_some_and(|head| frame.seq > head)
        {
            seed_boot_status(&state, &frame.session_id).await;
        }
        let change = current
            .then(|| derive_acp_session_change(frame.event.as_ref()))
            .flatten();
        let acp_change = match change {
            Some(change)
                if native_subject.is_some() || matches!(&change, AcpSessionChange::Assigned(_)) =>
            {
                persist_identity_observation(
                    &state,
                    &frame,
                    change,
                    status_update.map(|(_, status)| status),
                )
                .await;
                continue;
            }
            change => change,
        };
        let load_session_capability = match (frame.event.as_ref(), frame.worker_generation) {
            (
                crate::acp::state::Event::PromptCapabilities {
                    load_session: Some(capable),
                    ..
                },
                Some(generation),
            ) => Some((*capable, generation)),
            _ => None,
        };
        if status_update.is_none() && acp_change.is_none() && load_session_capability.is_none() {
            continue;
        }
        if native_subject.is_some()
            || native_idle_origin.is_some()
            || (resource_effect && frame.native_origin.is_some())
        {
            persist_native_runtime_observation(
                &state,
                &frame,
                native_subject,
                status_update,
                load_session_capability,
            )
            .await;
            continue;
        }
        // Identity and capability updates share lifecycle snapshot exclusion.
        let mutation_lock = if acp_change.is_some() || load_session_capability.is_some() {
            Some(state.instance_lock(&frame.session_id).await)
        } else {
            None
        };
        let mutation_guard = match &mutation_lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        // A stop holds this lock while it removes the worker, so a retired
        // worker's queued identity frame lands after the stop has committed.
        // Only its qualified retirement receipt can preserve an id for resume;
        // the queued frame must not wake the stopped row.
        let live_worker = match (frame.worker_generation, &acp_change) {
            (Some(generation), Some(_)) => state
                .acp_supervisor
                .current_lease(&frame.session_id)
                .is_some_and(|lease| lease.epoch() == generation),
            _ => true,
        };
        let mut metadata_changed = false;
        let (profile_to_save, unread_profile, idle_stamp, status_fence) = loop {
            let mut instances = state.instances.write().await;
            let Some(inst) = instances.iter_mut().find(|i| i.id == frame.session_id) else {
                continue 'frames;
            };
            if !inst.is_structured() {
                continue 'frames;
            }
            // Legacy unscoped capability observations still need the exact
            // current lease at mutation. Never await `workers` under `instances`,
            // or block on lifecycle while a native publisher owns its fence.
            if let Some((capable, generation)) = load_session_capability {
                match state.acp_supervisor.commit_native_observation(
                    &frame.session_id,
                    Some(generation),
                    || {
                        let changed = inst.acp_load_session_capable != Some(capable);
                        inst.acp_load_session_capable = Some(capable);
                        Ok(changed)
                    },
                ) {
                    Ok(changed) => metadata_changed |= changed,
                    Err(error) if error.is::<crate::acp::supervisor::NativeObservationBusy>() => {
                        drop(instances);
                        tokio::task::yield_now().await;
                        continue;
                    }
                    Err(_) => continue 'frames,
                }
            }

            let old_status = inst.status;
            let idle_before = inst.last_idle_at;
            let status_fence =
                status_update
                    .filter(|_| live_worker)
                    .and_then(|(policy, projected)| {
                        apply_retry_aware_status(&state, inst, frame.seq, policy, projected)
                    });
            let status_changed = old_status != inst.status;
            let unread_profile =
                should_mark_acp_unread(inst, old_status, crate::session::unread_enabled())
                    .then(|| inst.source_profile.clone());
            let profile_to_save = apply_acp_session_change(
                inst,
                &frame.session_id,
                acp_change.as_ref(),
                false,
                live_worker,
            );
            metadata_changed |= profile_to_save.is_some();
            let idle_stamp = inst
                .last_idle_at
                .filter(|_| inst.last_idle_at != idle_before)
                .map(|at| (at, inst.source_profile.clone()));
            let canonical_changed = metadata_changed || status_changed;
            if canonical_changed {
                state.note_row_mutation();
            }
            let status_fence =
                status_changed.then(|| status_fence.unwrap_or_else(PublicationFence::capture));
            break (profile_to_save, unread_profile, idle_stamp, status_fence);
        };
        // Turn-end helpers acquire the same per-session lock.
        if unread_profile.is_some() {
            drop(mutation_guard);
        }

        // The turn just finished, so the row takes the automatic unread mark.
        // This is the sole producer of it for a structured row. The tmux poll
        // loop has no authority over a paneless one, which is why #3162 stopped
        // it reporting phantom transitions for them and so left this gap; the
        // TUI's passive path is gated off them to keep the boolean single-writer.
        //
        // The write has to be durable. `reload_state_instances_from_disk` rebases
        // every row on the disk row on each 2s tick and `merge_runtime_fields`
        // does not carry `unread`, so an in-memory-only mark is gone within two
        // seconds. Memory is mirrored only after the write lands, the same
        // ordering `flush_passive_transition_writes` uses (#2755) and for the
        // same reason: a mark that exists only in daemon memory is served over
        // `/api/sessions`, mirrored into the TUI, and then silently dropped by
        // the next reload.
        //
        // Deliberately not folded into the `profile_to_save` save below:
        // `derive_acp_session_change` yields nothing for `Event::Stopped`, so an
        // identity change and a turn-end can never arrive on the same event and
        // there is no atomicity to win.
        //
        // `persist_and_mirror_unread` owns the lock and commit-check ordering;
        // see its docstring for why both are load-bearing.
        //
        // The idle stamp is durable so a daemon restart keeps the Last activity rank. It rides
        // the unread write when there is one; otherwise its own write runs off the listener,
        // safe in any order because it only moves forward. The reload overlay keeps the larger
        // in-memory value until it lands.
        let mut unread_persisted = false;
        if let Some(profile) = unread_profile {
            let lock = state.instance_lock(&frame.session_id).await;
            unread_persisted = persist_and_mirror_unread(
                &state.instances,
                &lock,
                state.file_watch.clone(),
                &frame.session_id,
                profile,
                idle_stamp.map(|(at, _)| at),
            )
            .await;
        } else if let Some((at, profile)) = idle_stamp {
            tokio::spawn(persist_last_idle_at(
                state.file_watch.clone(),
                frame.session_id.clone(),
                profile,
                at,
            ));
        }

        // Persist `acp_session_id` to disk if the field changed.
        // Sync FS (file copy + JSON write) goes through spawn_blocking
        // so the runtime stays responsive under large session lists.
        if let Some(profile) = profile_to_save {
            let session_id_for_log = frame.session_id.clone();
            let session_id_for_save = frame.session_id.clone();
            let profile_for_save = profile;
            let acp_change_for_save = acp_change;
            let file_watch = state.file_watch.clone();
            let save_result = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
                let storage = crate::session::Storage::new(&profile_for_save, file_watch)?;
                storage.update(|all, _groups| {
                    let found = all.iter().any(|i| i.id == session_id_for_save);
                    if let Some(inst) = all.iter_mut().find(|i| i.id == session_id_for_save) {
                        apply_acp_session_change(
                            inst,
                            &session_id_for_save,
                            acp_change_for_save.as_ref(),
                            false,
                            live_worker,
                        );
                    }
                    Ok(found)
                })
            })
            .await;
            match save_result {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(
                        target: "acp.event_listener",
                        session = %session_id_for_log,
                        "save after acp_session_id update: {e}"
                    );
                }
                Err(join_err) => {
                    tracing::warn!(
                        target: "acp.event_listener",
                        session = %session_id_for_log,
                        "spawn_blocking join error during acp_session_id save: {join_err}"
                    );
                }
            }
        }
        if metadata_changed || unread_persisted {
            state.runtime.request_publish();
        } else if let Some(fence) = status_fence {
            state.runtime.request_publish_after(fence);
        }
    }
}
pub(super) async fn recover_missed_retry_assignment(state: &Arc<AppState>, id: &str) {
    use crate::acp::state::Event;
    use std::sync::atomic::Ordering;

    let Some(lease) = state.acp_supervisor.running_lease(id) else {
        return;
    };
    let seq = lease.retirement().assigned_seq.load(Ordering::Acquire);
    let retired = state.acp_supervisor.retired_through(id);
    if !state
        .retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .is_some_and(|retry| {
            retry.epoch == Some(lease.epoch())
                && !retry.rolled_back
                && seq > retry.retired_through(retired)
        })
    {
        return;
    }

    // The sequence is captured under the lease fence; replay proves it actually reached disk.
    let store = state.acp_event_store.clone();
    let session_id = id.to_owned();
    let Ok(Some(stored)) = tokio::task::spawn_blocking(move || {
        store.replay_through(&session_id, seq - 1, seq).ok()?.pop()
    })
    .await
    else {
        return;
    };
    let Event::AcpSessionAssigned {
        connection_ready: true,
        native_subject: Some(subject),
        ..
    } = stored.event.as_ref()
    else {
        return;
    };
    if stored.metadata.scope != crate::acp::event_sender::EventScope::SessionCurrent
        || subject.kind != crate::acp::state::NativeSubjectEvent::ChannelReady
    {
        return;
    }
    let Ok(fold) = state.session_service.fold_control_state(id).await else {
        return;
    };
    if fold.last_seq < seq
        || fold.sidebar_observation_seq > seq
        || !fold.connection_ready
        || fold.connection_unavailable.is_some()
    {
        return;
    }
    let frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
        id.to_owned(),
        seq,
        stored.event,
        &stored.metadata,
        Some(lease.epoch()),
        None,
        Some(fold.sidebar_status()),
    );
    if let Some(change) = derive_acp_session_change(&frame.event) {
        persist_identity_observation(state, &frame, change, frame.sidebar_status).await;
    }
}

fn legacy_idle_status_origin(
    frame: &crate::acp::protocol::AcpBroadcastFrame,
) -> Option<crate::acp::state::NativeEventOrigin> {
    (frame.scope == crate::acp::protocol::AcpEventScope::SessionCurrent
        && frame.worker_generation.is_some()
        && frame.operation.is_none()
        && frame.prompt_observation
            == Some(crate::acp::protocol::AcpPromptObservation::NoWrittenPrompt)
        && match frame.event.as_ref() {
            Event::TurnStarted { .. } => true,
            Event::Stopped { reason, .. } => {
                matches!(reason.as_str(), "agent_idle" | "rate_limited")
            }
            _ => false,
        })
    .then_some(frame.native_origin)
    .flatten()
}

async fn persist_native_runtime_observation(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    subject: Option<crate::acp::state::NativeEventSubject>,
    status_update: Option<(StatusPolicy, Status)>,
    load_session_capability: Option<(bool, u64)>,
) {
    let _namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&frame.session_id).await;
    let _identity = lock.lock().await;
    let identity = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == frame.session_id && row.is_structured())
        .map(|row| {
            (
                row.source_profile.clone(),
                row.created_at,
                row.lifecycle_generation,
            )
        });
    let Some((profile, created_at, generation)) = identity else {
        return;
    };
    let owner = Arc::clone(state);
    let id = frame.session_id.clone();
    let epoch = frame.worker_generation;
    let historical_origin = (frame.scope == crate::acp::protocol::AcpEventScope::HistoryOnly
        && frame
            .operation
            .is_some_and(|operation| operation.outcome.is_some())
        && matches!(
            frame.event.as_ref(),
            Event::Stopped { .. } | Event::PromptRuntimeError { .. }
        ))
    .then_some(frame.native_origin)
    .flatten();
    let resource_origin = (frame.resource_ref.is_some()
        && status_policy(frame.event.as_ref()) == Some(StatusPolicy::Background))
    .then_some(frame.native_origin)
    .flatten();
    let autonomous = frame
        .native_autonomous
        .as_ref()
        .filter(|autonomous| autonomous.qualified);
    let autonomous_origin = autonomous.map(|autonomous| autonomous.identity.origin);
    let autonomous_root = autonomous.map(|autonomous| autonomous.identity.root_session_id.clone());
    let scoped_origin = resource_origin
        .or(autonomous_origin)
        .or_else(|| legacy_idle_status_origin(frame));
    let Some(context) = subject
        .map(|subject| subject.context)
        .or_else(|| scoped_origin.map(|origin| origin.context))
    else {
        return;
    };
    let denial = frame.availability_denial;
    let seq = frame.seq;
    let saved = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let storage = crate::session::Storage::open_reference(&profile)?;
        anyhow::ensure!(
            historical_origin.is_some()
                || crate::acp::state::NativeEventContext::capture_identity(
                    &id, created_at, generation, &storage,
                )? == context,
            crate::session::LifecycleReservationError::Superseded
        );
        let fence = crate::session::NativeInputFence::capture_route(
            storage.profile(),
            &id,
            created_at,
            generation,
            false,
            Some(storage.bound_profile_identity()?),
        )?;
        let applicable = |row: &Instance, resource_owner_guarded: bool| -> anyhow::Result<bool> {
            let identity_matches = match historical_origin {
                Some(origin) => origin.same_physical_row(row, &storage)?,
                None => crate::acp::state::NativeEventContext::capture(row, &storage)? == context,
            };
            let owner_matches = if scoped_origin.is_some() {
                resource_owner_guarded
            } else if let Some(subject) = subject {
                if denial {
                    subject.unavailability_still_applies(&id)
                } else if historical_origin.is_some() {
                    subject.owner_not_replaced(&id)
                } else {
                    subject.owner_is_current(&id)
                }
            } else {
                false
            };
            let attempt_matches = scoped_origin.is_none_or(|origin| {
                origin.context == context
                    && subject.is_none_or(|subject| origin.owner == subject.owner)
                    && autonomous_root
                        .as_ref()
                        .is_none_or(|root| row.acp_session_id.as_deref() == Some(root.0.as_ref()))
                    && row.acp_establishment
                        == Some(crate::acp::establishment::AcpEstablishment::Applied {
                            attempt_id: origin.attempt_id,
                        })
            });
            Ok(identity_matches && owner_matches && attempt_matches)
        };
        loop {
            let native_guard = if let Some(origin) = scoped_origin {
                fence.lock_observation_matching(|row| {
                    row.acp_establishment
                        == Some(crate::acp::establishment::AcpEstablishment::Applied {
                            attempt_id: origin.attempt_id,
                        })
                })?
            } else {
                fence.lock_observation()?
            };
            let resource_guard = if let Some(origin) = scoped_origin {
                let Some(registry) = crate::process::worker_registry::try_registry_lock(&id)?
                else {
                    drop(native_guard);
                    std::thread::yield_now();
                    continue;
                };
                let record = registry.record()?.ok_or(crate::session::SessionGone)?;
                let physical = origin
                    .owner
                    .filter(|physical| physical.birth_fingerprint.is_some())
                    .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                anyhow::ensure!(
                    registry.stop()?.is_none()
                        && physical.owns_record(&record)
                        && record.source_profile.as_deref() == Some(storage.profile())
                        && crate::process::process_birth_identity(physical.pid)?.is_some_and(
                            |birth| {
                                Some(crate::process::process_birth_fingerprint(&birth))
                                    == physical.birth_fingerprint
                            }
                        ),
                    crate::session::LifecycleReservationError::Superseded
                );
                Some(registry)
            } else {
                None
            };
            let publication = owner.publication.blocking_write();
            let mut rows = owner.instances.blocking_write();
            let applied = owner
                .acp_supervisor
                .commit_native_observation(&id, epoch, || {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == id)
                        .ok_or(crate::session::SessionGone)?;
                    anyhow::ensure!(
                        row.is_structured() && applicable(row, resource_guard.is_some())?,
                        crate::session::LifecycleReservationError::Superseded
                    );
                    let old = row.status;
                    let idle_before = row.last_idle_at;
                    let status_fence = status_update.and_then(|(policy, projected)| {
                        apply_retry_aware_status(&owner, row, seq, policy, projected)
                    });
                    let status_changed = row.status != old;
                    let mut metadata_changed = false;
                    if let Some((capable, issued)) = load_session_capability {
                        if epoch == Some(issued) && row.acp_load_session_capable != Some(capable) {
                            row.acp_load_session_capable = Some(capable);
                            metadata_changed = true;
                        }
                    }
                    if status_changed || metadata_changed {
                        owner.note_row_mutation();
                    }
                    Ok((
                        metadata_changed,
                        status_changed
                            .then(|| status_fence.unwrap_or_else(PublicationFence::capture)),
                        row.last_idle_at.filter(|_| row.last_idle_at != idle_before),
                        should_mark_acp_unread(row, old, crate::session::unread_enabled()),
                    ))
                });
            drop(rows);
            drop(publication);
            let (metadata_changed, status_fence, idle_stamp, unread) = match applied {
                Err(error) if error.is::<crate::acp::supervisor::NativeObservationBusy>() => {
                    drop(resource_guard);
                    drop(native_guard);
                    std::thread::yield_now();
                    continue;
                }
                result => result?,
            };
            if metadata_changed {
                owner.runtime.request_publish();
            } else if let Some(fence) = status_fence {
                owner.runtime.request_publish_after(fence);
            }
            if unread || idle_stamp.is_some() {
                storage.update(|rows, _| {
                    owner
                        .acp_supervisor
                        .commit_native_observation(&id, epoch, || {
                            let row = rows
                                .iter_mut()
                                .find(|row| row.id == id)
                                .ok_or(crate::session::SessionGone)?;
                            anyhow::ensure!(
                                applicable(row, resource_guard.is_some())?,
                                crate::session::LifecycleReservationError::Superseded
                            );
                            row.last_idle_at = row.last_idle_at.max(idle_stamp);
                            if unread {
                                row.mark_unread();
                            }
                            Ok(())
                        })
                })?;
                if !unread {
                    return Ok(());
                }
                let _publication = owner.publication.blocking_write();
                let mut rows = owner.instances.blocking_write();
                owner
                    .acp_supervisor
                    .commit_native_observation(&id, epoch, || {
                        if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                            anyhow::ensure!(
                                applicable(row, resource_guard.is_some())?,
                                crate::session::LifecycleReservationError::Superseded
                            );
                            row.mark_unread();
                        }
                        Ok(())
                    })?;
                owner.runtime.request_publish();
            }
            return Ok(());
        }
    })
    .await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.is::<crate::session::LifecycleReservationError>() => {}
        Ok(Err(error)) => tracing::warn!(target: "acp.event_listener",
            session = %frame.session_id, %error, "native observation was not applied"),
        Err(error) => tracing::warn!(target: "acp.event_listener",
            session = %frame.session_id, %error, "native observation task failed"),
    }
}

/// Native controllers own this checkpoint; the actor supplies only its SDK receipt.
pub(crate) struct BindingRetirement {
    pub target: crate::acp::supervisor::RetirementTarget,
    pub checkpoint: Option<crate::acp::supervisor::NativeBindingCheckpoint>,
    supervisor:
        std::sync::Weak<crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>>,
}

impl BindingRetirement {
    pub(crate) fn captured(
        state: &AppState,
        mut target: crate::acp::supervisor::RetirementTarget,
        checkpoint: Option<crate::acp::supervisor::NativeBindingCheckpoint>,
    ) -> Self {
        target.journalled |= target.lease.is_some();
        Self {
            target,
            checkpoint,
            supervisor: Arc::downgrade(&state.acp_supervisor),
        }
    }

    pub(crate) fn prepare(
        state: &AppState,
        row: &Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Self> {
        let target = state.acp_supervisor.capture_retirement(&row.id)?;
        Self::prepare_captured(state, target, row, storage)
    }

    pub(crate) fn prepare_captured(
        state: &AppState,
        target: crate::acp::supervisor::RetirementTarget,
        row: &Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Self> {
        let checkpoint = if let Some(saved) = target
            .lease
            .as_ref()
            .and_then(|lease| lease.retirement().binding_checkpoint())
        {
            (crate::acp::state::NativeEventContext::capture(row, storage)?
                == saved.destination.context
                && saved
                    .destination
                    .choice
                    .as_ref()
                    .is_some_and(|choice| choice.matches(row)))
            .then_some(saved)
        } else {
            target.prepare_binding_checkpoint(row, storage)?
        };
        Ok(Self::captured(state, target, checkpoint))
    }

    pub(crate) fn promote(
        &mut self,
        row: &Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<()> {
        if let Some(checkpoint) = &mut self.checkpoint {
            checkpoint.destination = checkpoint.destination.retarget(row, storage)?;
        }
        Ok(())
    }

    pub(crate) fn activate(&self) {
        if let Some(lease) = &self.target.lease {
            lease.retirement().delegate_binding_checkpoint(true);
        }
        if let Some(checkpoint) = &self.checkpoint {
            self.target.record_binding_checkpoint(checkpoint.clone());
        }
    }

    /// Physical/current-producer completion, not proof that every SDK result
    /// reached an installed worker's drain before its existing retirement abort.
    fn ensure_settled(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.target.lease.is_none()
                || self.supervisor.upgrade().is_some_and(|supervisor| {
                    supervisor.binding_producer_is_current(&self.target)
                }),
            crate::session::LifecycleReservationError::Superseded
        );
        Ok(())
    }

    fn has_captured_binding(&self) -> bool {
        self.target
            .lease
            .as_ref()
            .and_then(|lease| lease.retirement().establishment_projection())
            .is_some_and(|projection| {
                projection.retirement_checkpoint_pending() || projection.has_unsettled_completion()
            })
    }

    /// Caller holds native lifecycle exclusion after original retirement.
    /// Preserve captured receipts and the deferred original-receiver drain;
    /// lossless ingestion of installed SDK results is a separate requirement.
    pub(crate) fn commit_under_native_lock(
        &self,
        native: &dyn crate::session::SessionStore,
    ) -> anyhow::Result<()> {
        self.ensure_settled()?;
        if let Some(projection) = self
            .target
            .lease
            .as_ref()
            .and_then(|lease| lease.retirement().establishment_projection())
        {
            if !projection.retirement_checkpoint_pending() {
                return Ok(());
            }
            let checkpoint = self
                .checkpoint
                .as_ref()
                .ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?;
            let supervisor = self
                .supervisor
                .upgrade()
                .ok_or(crate::acp::establishment::EstablishmentRefusal::Superseded)?;
            if let Some(destination) =
                supervisor.checkpoint_retired_establishment(native, &self.target, checkpoint)?
            {
                let mut saved = checkpoint.clone();
                saved.destination = destination;
                self.target.record_binding_checkpoint(saved);
            }
            return Ok(());
        }
        Ok(())
    }
}

pub(crate) fn commit_retired_binding(
    native: &dyn crate::session::SessionStore,
    id: &str,
    retirement: &BindingRetirement,
) -> anyhow::Result<()> {
    let _lifecycle = native.storage().acquire_instance_lifecycle_lock(id)?;
    retirement.commit_under_native_lock(native)
}

/// Caller retains the captured target, namespace and operation exclusion, never a native flock.
pub(crate) async fn retire_native_worker(
    state: &Arc<AppState>,
    id: &str,
    target: crate::acp::supervisor::RetirementTarget,
    deadline: std::time::Duration,
) -> anyhow::Result<()> {
    use crate::session::SessionStore as _;
    let retirement = BindingRetirement::captured(state, target, None);
    retirement.activate();
    let captured = state.clone();
    let id_owned = id.to_owned();
    let target = retirement.target.clone();
    let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let profile = captured
            .instances
            .blocking_read()
            .iter()
            .find(|row| row.id == id_owned)
            .map(|row| row.source_profile.clone())
            .ok_or(crate::session::SessionGone)?;
        let native = crate::server::session_store::NativeSessionStore::open(
            captured.clone(),
            &profile,
            None,
        )?;
        let lifecycle = native
            .storage()
            .acquire_instance_lifecycle_lock(&id_owned)?;
        let row = native
            .load()?
            .into_iter()
            .find(|row| row.id == id_owned)
            .ok_or(crate::session::SessionGone)?;
        let binding =
            BindingRetirement::prepare_captured(&captured, target, &row, native.storage())?;
        binding.activate();
        drop(lifecycle);
        Ok((native, binding))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    // Failed checkpoints retain debt but cannot leave the captured actor running.
    state
        .acp_supervisor
        .retire_captured_and_wait(id, &retirement.target, deadline, false)
        .await?;
    retirement.ensure_settled()?;
    if !retirement.has_captured_binding() {
        // No captured binding obligation remains after owned retirement.
        // This does not establish lossless ingestion of installed SDK results.
        state
            .acp_supervisor
            .acknowledge_retirement(&retirement.target)?;
        return Ok(());
    }
    let (native, binding) = prepared?;
    let captured = state.clone();
    let id_owned = id.to_owned();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let _lifecycle = native
            .storage()
            .acquire_instance_lifecycle_lock(&id_owned)?;
        binding.commit_under_native_lock(&native)?;
        captured
            .acp_supervisor
            .acknowledge_retirement(&binding.target)?;
        Ok(())
    })
    .await?
}

pub(crate) async fn commit_background_bindings(state: &Arc<AppState>) {
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return;
    }
    for (id, captured) in state.acp_supervisor.retired_binding_targets() {
        // Leave the exact retirement target pending when another operation owns the row.
        let Ok(namespace) = state.profile_namespace.clone().try_read_owned() else {
            continue;
        };
        let Ok(instance) = state.instance_lock(&id).await.try_lock_owned() else {
            continue;
        };
        let owner = state.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use crate::session::SessionStore as _;
            let (_namespace, _instance) = (namespace, instance);
            let Some(row) = owner
                .instances
                .blocking_read()
                .iter()
                .find(|row| row.id == id)
                .cloned()
            else {
                // Only its explicit deletion journal may acknowledge an absent row.
                return Ok(());
            };
            if row.terminal_handoff.is_some() {
                return Ok(());
            }
            let native = crate::server::session_store::NativeSessionStore::open(
                owner.clone(),
                &row.source_profile,
                None,
            )?;
            let Some(_lifecycle) = native.storage().try_acquire_instance_lifecycle_lock(&id)?
            else {
                return Ok(());
            };
            // A live restart owns the checkpoint it prepared under this same lock.
            // Maintenance may recover the delegated debt once the restart exits.
            if owner.acp_supervisor.restart_in_progress(&id)
                || captured
                    .lease
                    .as_ref()
                    .is_none_or(|lease| !lease.retirement().binding_checkpoint_delegated())
            {
                return Ok(());
            }
            let Some(current) = native.load()?.into_iter().find(|row| row.id == id) else {
                return Ok(());
            };
            if current.terminal_handoff.is_some() {
                return Ok(());
            }
            let checkpoint = captured
                .lease
                .as_ref()
                .and_then(|lease| lease.retirement().binding_checkpoint());
            let retirement = if let Some(checkpoint) = checkpoint {
                BindingRetirement::captured(&owner, captured, Some(checkpoint))
            } else {
                BindingRetirement::prepare_captured(&owner, captured, &current, native.storage())?
            };
            let committed = retirement.commit_under_native_lock(&native);
            if let Err(error) = committed {
                if !matches!(
                    error.downcast_ref::<crate::session::LifecycleReservationError>(),
                    Some(crate::session::LifecycleReservationError::Superseded)
                ) {
                    return Err(error);
                }
            }
            // The native exclusion serializes this ACK with a journal's claim.
            if retirement
                .target
                .lease
                .as_ref()
                .is_some_and(|lease| lease.retirement().binding_checkpoint_delegated())
            {
                owner
                    .acp_supervisor
                    .acknowledge_retirement(&retirement.target)?;
            }
            Ok(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!(target: "acp.reconciler", ?result, "native binding checkpoint remains unconfirmed");
        }
    }
}

async fn persist_identity_observation(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    change: AcpSessionChange,
    projected_status: Option<Status>,
) {
    use crate::session::SessionStore;

    let _namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&frame.session_id).await;
    let _identity = lock.lock().await;
    let (profile, created_at, generation, conversation, previous_id, cached_status) = {
        let rows = state.instances.read().await;
        let Some(row) = rows
            .iter()
            .find(|row| row.id == frame.session_id && row.is_structured())
        else {
            return;
        };
        (
            row.source_profile.clone(),
            row.created_at,
            row.lifecycle_generation,
            row.conversation_state(),
            row.acp_session_id.clone(),
            row.status,
        )
    };
    // Capture before taking a native lock; producers acquire lifecycle first.
    let admission = state
        .acp_supervisor
        .current_lease(&frame.session_id)
        .filter(|lease| frame.worker_generation == Some(lease.epoch()))
        .and_then(|lease| lease.admission())
        .filter(|admission| {
            admission.generation == generation && admission.store.storage().profile() == profile
        });
    let owner = Arc::clone(state);
    let id = frame.session_id.clone();
    let epoch = frame.worker_generation;
    let seq = frame.seq;
    let subject = frame
        .native_subject
        .or_else(|| frame.event.native_subject());
    let ready_subject = subject
        .is_some_and(|subject| subject.kind == crate::acp::state::NativeSubjectEvent::ChannelReady);
    let current_ready = if ready_subject {
        state
            .acp_supervisor
            .current_native_availability(&id)
            .await
            .filter(|current| {
                Some(current.lease.epoch()) == epoch
                    && subject.is_some_and(|subject| {
                        current.scope.context == subject.context && current.owner == subject.owner
                    })
            })
    } else {
        None
    };
    let Some(postimage) = current_ready
        .as_ref()
        .and_then(|current| current.client.establishment_projection())
        .and_then(|projection| projection.applied())
    else {
        return;
    };
    if frame.native_origin.is_some_and(|origin| {
        origin.attempt_id != postimage.attempt_id
            || origin.context != postimage.context
            || subject.is_none_or(|subject| subject.owner != origin.owner)
    }) {
        return;
    }
    let saved = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let native = crate::server::session_store::NativeSessionStore::open(
            Arc::clone(&owner), &profile, None,
        )?;
        let context = crate::acp::state::NativeEventContext::capture_identity(
            &id, created_at, generation, native.storage(),
        )?;
        anyhow::ensure!(
            subject.is_none_or(|subject| subject.context == context),
            crate::session::LifecycleReservationError::Superseded
        );
        let admitted_scope = if let Some(admission) = admission {
            let admitted = admission.store.storage();
            admitted.verify_bound_profile()?;
            anyhow::ensure!(
                admitted.bound_profile_identity()? == native.storage().bound_profile_identity()?,
                crate::session::LifecycleReservationError::Superseded
            );
            true
        } else {
            false
        };
        let repair_status = loop {
            let guard = native.storage().acquire_instance_lifecycle_lock(&id)?;
            let mut repair_status = None;
            let result = native.commit(&mut |rows, _| {
                owner.acp_supervisor.commit_native_observation(&id, epoch, || {
                    let row = rows.iter_mut().find(|row| row.id == id)
                        .ok_or(crate::session::SessionGone)?;
                    anyhow::ensure!(
                        row.created_at == created_at
                            && row.lifecycle_generation == generation
                            && conversation.matches(row)
                            && postimage.matches(row, native.storage())?
                            && row.acp_session_id == previous_id
                            && row.is_structured()
                            && row.terminal_handoff.as_ref().is_none_or(|intent| {
                                intent.stage == crate::session::TerminalHandoffStage::RetirementPending
                            })
                            && crate::acp::state::NativeEventContext::capture(row, native.storage())?
                                == context
                            && subject.is_none_or(|subject| subject.owner_is_current(&id)),
                        crate::session::LifecycleReservationError::Superseded
                    );
                    let correlated = matches!(&change, AcpSessionChange::Assigned(_))
                        && admitted_scope && row.ensure_startable().is_ok()
                        && row.terminal_handoff.is_none() && row.launch_is_finalized();
                    if correlated && !row.is_idle_dormant() {
                        if ready_subject {
                            if matches!(
                                cached_status,
                                Status::Error | Status::Stopped | Status::Starting
                            )
                                && current_ready.as_ref().is_some_and(|current| {
                                    current.scope.choice.as_ref().is_some_and(|choice| choice.matches(row))
                                        && current.client.connection_ready()
                                        && current.client.connection_unavailable().is_none()
                                })
                            {
                                repair_status = projected_status;
                            }
                        } else if cached_status == Status::Stopped
                            && matches!(row.status,
                                Status::Starting | Status::Running | Status::Idle | Status::Waiting)
                        {
                            repair_status = Some(row.status);
                        }
                    }
                    Ok(())
                })
            });
            drop(guard);
            match result {
                Err(error) if error.is::<crate::acp::supervisor::NativeObservationBusy>() => {
                    std::thread::yield_now();
                }
                result => { result?; break repair_status; }
            }
        };
        if let Some(status) = repair_status {
            let fence = crate::session::NativeInputFence::capture_route(
                native.storage().profile(), &id, created_at, generation, false,
                Some(native.storage().bound_profile_identity()?),
            )?;
            loop {
                let guard = fence.lock_observation()?;
                let publication = owner.publication.blocking_write();
                let mut rows = owner.instances.blocking_write();
                let applied = owner.acp_supervisor.commit_native_observation(&id, epoch, || {
                    if let Some(row) = rows.iter_mut().find(|row| {
                        row.id == id && !row.is_idle_dormant()
                            && (row.status == Status::Stopped
                                || (ready_subject
                                    && matches!(row.status, Status::Error | Status::Starting)))
                    }) {
                        anyhow::ensure!(
                            crate::acp::state::NativeEventContext::capture(row, native.storage())?
                                == context
                                && subject.is_none_or(|subject| subject.owner_is_current(&id)),
                            crate::session::LifecycleReservationError::Superseded
                        );
                        if ready_subject && !current_ready.as_ref().is_some_and(|current| {
                            current.scope.choice.as_ref().is_some_and(|choice| choice.matches(row))
                                && current.client.connection_ready()
                                && current.client.connection_unavailable().is_none()
                        }) {
                            return Ok(());
                        }
                        let old = row.status;
                        let status_fence =
                            apply_retry_aware_status(&owner, row, seq, StatusPolicy::Heal, status);
                        if row.status != old {
                            owner.note_row_mutation();
                            owner.runtime.request_publish_after(
                                status_fence.unwrap_or_else(PublicationFence::capture),
                            );
                        }
                    }
                    Ok(())
                });
                drop(rows);
                drop(publication);
                drop(guard);
                match applied {
                    Err(error) if error.is::<crate::acp::supervisor::NativeObservationBusy>() =>
                        std::thread::yield_now(),
                    result => { result?; break; }
                }
            }
        }
        Ok(())
    }).await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.is::<crate::session::LifecycleReservationError>() => {}
        Ok(Err(error)) => tracing::warn!(target: "acp.event_listener",
            session = %frame.session_id, %error, "ACP identity observation was not applied"),
        Err(error) => tracing::warn!(target: "acp.event_listener",
            session = %frame.session_id, %error, "ACP identity observation task failed"),
    }
}

/// Tally a resolved approval for the opt-in telemetry snapshot.
///
/// Counted here rather than at the HTTP endpoint because only the
/// permission handler knows which option the user's answer resolved to:
/// an answered option list posts an allow-shaped decision whatever the
/// option means, and a stale option id cancels instead of resolving.
/// This event carries the decision that actually reached the agent.
///
/// `Cancelled` is not a user decision (the daemon-restart sweep and the
/// stale-option path both emit it), so it counts as nothing; it is
/// matched explicitly so a new variant is a compile error here.
fn record_approval_decision(state: &AppState, decision: crate::acp::approvals::ApprovalDecision) {
    use crate::acp::approvals::ApprovalDecision;
    let counter = match decision {
        ApprovalDecision::Allow => &state.telemetry_structured.approvals_allow,
        ApprovalDecision::AllowAlways => &state.telemetry_structured.approvals_allow_always,
        ApprovalDecision::Deny => &state.telemetry_structured.approvals_deny,
        ApprovalDecision::Cancelled => return,
    };
    crate::telemetry::consent::bump(counter);
}

/// Warm busy folds before reattachment. A checkpoint alone cannot establish
/// native ownership. Defer long replays and requalify before applying a seed.
pub(crate) async fn seed_acp_statuses(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    use crate::acp::control_cache::CHECKPOINT_INTERVAL;
    use crate::acp::state::FOLD_VERSION;
    let rows: Vec<(String, BootRow)> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|i| i.is_structured())
        .map(|i| (i.id.clone(), BootRow::of(i)))
        .collect();
    let store = Arc::clone(&state.acp_event_store);
    let heads = tokio::task::spawn_blocking(move || store.checkpoint_heads())
        .await
        .unwrap_or_default();
    let mut deferred = Vec::new();
    for (id, boot_row) in rows {
        let usable = heads
            .get(&id)
            .filter(|h| h.fold_version == FOLD_VERSION && h.last_seq <= h.head_seq);
        if !matches!(
            boot_row.status,
            Status::Running | Status::Waiting | Status::Error
        ) {
            match usable {
                Some(head) if head.last_seq == head.head_seq && head.sidebar_status.is_some() => {
                    if state.acp_supervisor.running_lease(&id).is_none() {
                        continue;
                    }
                }
                Some(head) if head.head_seq - head.last_seq <= CHECKPOINT_INTERVAL => {}
                _ => {
                    deferred.push((id, boot_row));
                    continue;
                }
            }
        }
        seed_owned_acp_status(&state, &id).await;
    }
    // No worker runs yet, so these heads are the logs this daemon did not see.
    let store = Arc::clone(&state.acp_event_store);
    let deferred = tokio::task::spawn_blocking(move || {
        deferred
            .into_iter()
            .filter_map(|(id, row)| {
                let head = store.highest_seq(&id).ok()?;
                Some((id, BootSeed::new(row, head)))
            })
            .filter(|(_, seed)| seed.head > 0)
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let ids = {
        let mut seeds = lock_boot_seeds(&state.boot_seeds);
        deferred
            .into_iter()
            .map(|(id, seed)| {
                state.acp_control_cache.mark(&id, seed.head);
                seeds.insert(id.clone(), seed);
                id
            })
            .collect()
    };
    crate::task_util::spawn_supervised(
        "acp.seed_statuses",
        crate::task_util::PanicPolicy::Log,
        seed_deferred_statuses(state, ids),
    )
}

/// Concurrent folds of sessions with no usable checkpoint.
const DEFERRED_SEED_WORKERS: usize = 3;

async fn seed_deferred_statuses(state: Arc<AppState>, ids: Vec<String>) {
    use futures_util::StreamExt;
    let sessions = ids.len();
    futures_util::stream::iter(ids)
        .for_each_concurrent(DEFERRED_SEED_WORKERS, |id| {
            let state = Arc::clone(&state);
            async move { seed_boot_status(&state, &id).await }
        })
        .await;
    tracing::debug!(target: "acp.control_fold", sessions, "boot seed finished");
}

/// The rows, locked once no boot seed of `profile` is pending, so its statuses are current.
pub(crate) async fn settled_instances<'a>(
    state: &'a Arc<AppState>,
    profile: &str,
) -> tokio::sync::RwLockReadGuard<'a, Vec<Instance>> {
    loop {
        let instances = state.instances.read().await;
        let ids: Vec<String> = {
            let seeds = lock_boot_seeds(&state.boot_seeds);
            instances
                .iter()
                .filter(|i| seeds.contains_key(&i.id) && i.effective_profile() == profile)
                .map(|i| i.id.clone())
                .collect()
        };
        if ids.is_empty() {
            return instances;
        }
        drop(instances);
        seed_deferred_statuses(Arc::clone(state), ids).await;
    }
}

/// A row as boot saw it. Every start, stop and handoff takes a new lifecycle
/// generation, so a row that went there and back no longer matches.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BootRow {
    status: Status,
    lifecycle_generation: u64,
}

impl BootRow {
    fn of(inst: &Instance) -> Self {
        Self {
            status: inst.status,
            lifecycle_generation: inst.lifecycle_generation,
        }
    }
}

/// A deferred boot seed: the row at boot and its log head then.
#[derive(Debug)]
pub(crate) struct BootSeed {
    row: BootRow,
    head: u64,
    settling: Arc<tokio::sync::Mutex<()>>,
}

impl BootSeed {
    fn new(row: BootRow, head: u64) -> Self {
        Self {
            row,
            head,
            settling: Arc::default(),
        }
    }
}

/// Deferred boot seeds by session id. Never held across an await. Order:
/// `instances`, then this map.
pub(crate) type BootSeeds = std::sync::Mutex<std::collections::HashMap<String, BootSeed>>;

fn lock_boot_seeds(
    seeds: &BootSeeds,
) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, BootSeed>> {
    seeds.lock().unwrap_or_else(|p| p.into_inner())
}

/// The log head at boot of a session whose boot seed is still pending.
fn boot_seed_head(seeds: &BootSeeds, id: &str) -> Option<u64> {
    lock_boot_seeds(seeds).get(id).map(|seed| seed.head)
}

/// Deferred sessions whose logs grew past their boot heads. Only these can have
/// had a frame dropped by a lag; the rest stay with the seed task.
async fn deferred_sessions_past_boot(state: &AppState) -> Vec<String> {
    let pending: Vec<(String, u64)> = lock_boot_seeds(&state.boot_seeds)
        .iter()
        .map(|(id, seed)| (id.clone(), seed.head))
        .collect();
    if pending.is_empty() {
        return Vec::new();
    }
    let store = Arc::clone(&state.acp_event_store);
    tokio::task::spawn_blocking(move || {
        pending
            .into_iter()
            .filter(|(id, head)| store.highest_seq(id).is_ok_and(|seq| seq > *head))
            .map(|(id, _)| id)
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Apply a deferred session's boot seed, once: the sidebar status as of its
/// boot head, as the boot seed would have written it.
///
/// The writers that apply a status from the log call this first, so a turn
/// end the listener applies later keeps its Running to Idle edge. A row that
/// moved since boot, or that a Retry owns, is left alone.
pub(crate) async fn seed_boot_status(state: &AppState, id: &str) {
    let Some(settling) = lock_boot_seeds(&state.boot_seeds)
        .get(id)
        .map(|seed| Arc::clone(&seed.settling))
    else {
        return;
    };
    // Readers can join the background seed. Only one should qualify ownership:
    // competing observations can otherwise make each other's try-locks fail.
    let _settling = settling.lock().await;
    let Some((boot_row, boot_head)) = lock_boot_seeds(&state.boot_seeds)
        .get(id)
        .filter(|seed| Arc::ptr_eq(&seed.settling, &settling))
        .map(|seed| (seed.row, seed.head))
    else {
        return;
    };
    let retrying = || {
        state
            .retry_starting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id)
    };
    // Skip the fold for a row that already moved; the check under the write
    // lock below decides.
    let moved = state
        .instances
        .read()
        .await
        .iter()
        .find(|i| i.id == id)
        .is_none_or(|i| BootRow::of(i) != boot_row)
        || retrying();
    let observation = if moved {
        None
    } else {
        boot_head_observation(state, id, boot_head).await
    };
    let publication_fence = {
        let _namespace = state.profile_namespace.read().await;
        // Orders the commit against every publish, so one projects it and drains its note.
        let _publication = state.publication.write().await;
        let mut instances = state.instances.write().await;
        {
            let mut seeds = lock_boot_seeds(&state.boot_seeds);
            if !seeds
                .get(id)
                .is_some_and(|seed| Arc::ptr_eq(&seed.settling, &settling))
            {
                return;
            }
            seeds.remove(id);
            state.acp_control_cache.unmark(id);
        }
        let Some(inst) = instances.iter_mut().find(|i| i.id == id) else {
            return;
        };
        let retrying = retrying();
        if BootRow::of(inst) != boot_row || retrying {
            tracing::debug!(
                target: "acp.control_fold",
                session = %id,
                boot = ?boot_row,
                now = ?BootRow::of(inst),
                retrying,
                "skipped a deferred status seed"
            );
            return;
        }
        let Some(mut observation) = observation else {
            return;
        };
        let Some((changed, broadcast)) = observation.try_apply(id, inst, |inst, _, captured| {
            let broadcast = commit_status_seed(inst, captured.status)
                .and_then(|prev| publish_boot_seed(&state.status_tx, inst, prev));
            Ok((inst.status != boot_row.status, broadcast))
        }) else {
            return;
        };
        if changed {
            state
                .runtime
                .note_boot_seed(id.to_owned(), boot_row.status, inst.status);
            state.note_row_mutation();
        }
        // A trashed row can move without a broadcast, and still needs its publication.
        changed.then(|| broadcast.unwrap_or_else(PublicationFence::capture))
    };
    if let Some(fence) = publication_fence {
        state.runtime.request_publish_after(fence);
    }
}

// A warm fold may already include a turn end. Recover its boot edge only
// if the same native attempt owned both observations.
async fn boot_head_observation(
    state: &AppState,
    id: &str,
    head: u64,
) -> Option<SidebarObservation> {
    let mut observation = folded_sidebar_observation(&state.session_service, id).await?;
    if observation.frontier < head {
        return None;
    }
    if observation.seq > head {
        let (origin, seq, status) = boot_head_evidence(state, id, head).await?;
        if observation.origin != origin {
            return None;
        }
        observation.status = status;
        observation.seq = seq;
    }
    Some(observation)
}

async fn boot_head_evidence(
    state: &AppState,
    id: &str,
    head: u64,
) -> Option<(crate::acp::state::NativeEventOrigin, u64, Status)> {
    if boot_seed_head(&state.boot_seeds, id) != Some(head) {
        return None;
    }
    let store = state.acp_event_store.clone();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut fold = crate::acp::state::AcpState::default();
        for stored in store.replay_through(&id, 0, head).ok()? {
            fold.apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                .ok()?;
        }
        if fold.last_seq != head || fold.sidebar_observation_seq == 0 {
            return None;
        }
        Some((
            fold.sidebar_observation_origin?,
            fold.sidebar_observation_seq,
            fold.sidebar_status(),
        ))
    })
    .await
    .ok()?
}

pub(crate) async fn seed_owned_acp_status(state: &AppState, id: &str) {
    let Some(mut observation) =
        recoverable_sidebar_observation(&state.session_service, id, &state.retry_starting).await
    else {
        return;
    };
    let _namespace = state.profile_namespace.read().await;
    let mut instances = state.instances.write().await;
    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
        observation.try_apply(id, inst, |inst, _, observation| {
            let old = inst.status;
            let status_fence =
                apply_retry_projection(state, inst, observation.seq, observation.status, |inst| {
                    apply_status_seed(inst, observation.status, &state.status_tx)
                });
            if old != inst.status {
                state.note_row_mutation();
                state
                    .runtime
                    .request_publish_after(status_fence.unwrap_or_else(PublicationFence::capture));
            }
            Ok(())
        });
    }
}

/// A semantic sidebar observation, never the default Idle of a history-only fold.
pub(crate) async fn folded_sidebar_status(
    service: &crate::server::session_service::SessionService,
    id: &str,
) -> Option<Status> {
    let mut observation = folded_sidebar_observation(service, id).await?;
    let namespace = Arc::clone(&observation.owner.profile_namespace);
    let _namespace = namespace.read().await;
    let mut rows = service.instances.write().await;
    let row = rows.iter_mut().find(|row| row.id == id)?;
    observation.try_apply(id, row, |_, _, observation| Ok(observation.status))
}

struct SidebarObservation {
    owner: Arc<AppState>,
    origin: crate::acp::state::NativeEventOrigin,
    current: crate::acp::state::CurrentNativeAvailability,
    postimage: Arc<crate::acp::establishment::EstablishmentPostimage>,
    frontier: u64,
    seq: u64,
    status: Status,
    ready: bool,
    unavailable: Option<crate::acp::state::AcpConnectionUnavailability>,
}

impl SidebarObservation {
    fn matches_row(
        &self,
        row: &Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<bool> {
        Ok(row.is_structured()
            && row.source_profile == storage.profile()
            && row.terminal_handoff.is_none()
            && self.origin.context == crate::acp::state::NativeEventContext::capture(row, storage)?
            && self.postimage.matches(row, storage)?
            && self
                .current
                .scope
                .choice
                .as_ref()
                .is_some_and(|choice| choice.matches(row)))
    }

    /// Every guard lives only inside this synchronous mutation. Contention is unknown.
    fn try_apply<T>(
        &mut self,
        id: &str,
        row: &mut Instance,
        apply: impl FnOnce(&mut Instance, &crate::session::Storage, &Self) -> anyhow::Result<T>,
    ) -> Option<T> {
        let fence = Arc::clone(&self.current.scope.fence);
        let (_, result) = fence
            .lock_observation_project(
                |disk, storage| {
                    if !self.matches_row(disk, storage)? || !self.matches_row(row, storage)? {
                        return Ok(None);
                    }
                    let Some(registry) = crate::process::worker_registry::try_registry_lock(id)?
                    else {
                        return Ok(None);
                    };
                    let Some(record) = registry.record()? else {
                        return Ok(None);
                    };
                    let Some(owner) = self
                        .origin
                        .owner
                        .filter(|owner| owner.birth_fingerprint.is_some())
                    else {
                        return Ok(None);
                    };
                    if registry.stop()?.is_some()
                        || !owner.owns_record(&record)
                        || record.source_profile.as_deref() != Some(storage.profile())
                        || !crate::process::process_birth_identity(owner.pid)?.is_some_and(
                            |birth| {
                                Some(crate::process::process_birth_fingerprint(&birth))
                                    == owner.birth_fingerprint
                            },
                        )
                    {
                        return Ok(None);
                    }
                    if !self.current.refresh(id, true).unwrap_or(false)
                        || self.current.ready != self.ready
                        || self.current.unavailable != self.unavailable
                    {
                        return Ok(None);
                    }
                    let Some(applied) =
                        self.owner
                            .acp_control_cache
                            .with_frontier(id, self.frontier, || {
                                self.owner.acp_supervisor.commit_native_observation(
                                    id,
                                    Some(self.current.lease.epoch()),
                                    || apply(row, storage, self),
                                )
                            })
                    else {
                        return Ok(None);
                    };
                    match applied {
                        Ok(value) => Ok(Some(value)),
                        Err(error)
                            if error.is::<crate::acp::supervisor::NativeObservationBusy>() =>
                        {
                            Ok(None)
                        }
                        Err(error) => Err(error),
                    }
                },
                true,
            )
            .ok()??;
        result
    }
}

async fn folded_sidebar_observation(
    service: &crate::server::session_service::SessionService,
    id: &str,
) -> Option<SidebarObservation> {
    let fold = service.fold_control_state(id).await.ok()?;
    if fold.sidebar_observation_seq == 0 {
        return None;
    }
    let origin = fold.sidebar_observation_origin?;
    let owner = service.native_state().ok()?;
    let current = service
        .acp_supervisor
        .current_native_availability(id)
        .await?;
    let postimage = current.client.establishment_projection()?.applied()?;
    if origin.context != current.scope.context
        || origin.owner != current.owner
        || origin.attempt_id != postimage.attempt_id
        || origin.context != postimage.context
    {
        return None;
    }
    Some(SidebarObservation {
        owner,
        origin,
        current,
        postimage,
        frontier: fold.last_seq,
        seq: fold.sidebar_observation_seq,
        status: fold.sidebar_status(),
        ready: fold.connection_ready,
        unavailable: fold.connection_unavailable,
    })
}

pub(crate) fn apply_status_seed(
    inst: &mut Instance,
    projected: Status,
    status_tx: &broadcast::Sender<StatusChange>,
) -> Option<PublicationFence> {
    commit_status_seed(inst, projected)
        .and_then(|prev| publish_status_change(status_tx, inst, prev))
}

/// [`apply_status_seed`] without the publish.
fn commit_status_seed(inst: &mut Instance, projected: Status) -> Option<Status> {
    if inst.status == Status::Stopped && matches!(projected, Status::Running | Status::Waiting) {
        inst.status = Status::Idle;
    }
    commit_status_intent(inst, StatusPolicy::Authoritative, projected)
}

/// Whether reaching `status` should release a plugin's `sessions.turn.send` pending mark:
/// either it is now genuinely counted (`Running`/`Waiting`/`Starting`/`Creating`), or it is a
/// terminal outcome for this revival attempt (`Error`/`Stopped`/`Deleting`). `Idle` and
/// `Unknown` are deliberately excluded: a `Stopped`/`Error` session's `HealError` heal passes
/// through `Idle` before `Running`, and treating that hop as settled would release the mark
/// before the session is actually counted.
fn revival_pending_clears_on(status: Status) -> bool {
    matches!(
        status,
        Status::Running
            | Status::Waiting
            | Status::Starting
            | Status::Creating
            | Status::Error
            | Status::Stopped
            | Status::Deleting
    )
}

static NEXT_RETRY_ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Whether a status projected at `seq` predates a Retry, so it is the retired worker's and must
/// not move the row: neither its `Starting` nor the status a rollback put back.
pub(crate) fn retired_before_retry(
    retry_starting: &RetryStarting,
    inst: &Instance,
    seq: u64,
    retired: Option<(u64, u64)>,
) -> bool {
    retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&inst.id)
        .is_some_and(|owner| seq <= owner.retired_through(retired))
}

/// Capture the cutoff before projecting: install can hold the worker lock while its retirement
/// fence is provisional. Neither that fence nor the newer fold frontier is status evidence.
async fn recoverable_sidebar_observation(
    service: &crate::server::session_service::SessionService,
    id: &str,
    retry_starting: &RetryStarting,
) -> Option<SidebarObservation> {
    let retired = service.acp_supervisor.retired_through(id);
    let cutoff = retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .map_or(0, |owner| owner.retired_through(retired));
    let evidence = if cutoff == u64::MAX {
        None
    } else {
        folded_sidebar_observation(service, id)
            .await
            .filter(|observation| observation.seq > cutoff)
    };
    #[cfg(test)]
    retry_test_gate::RevertGate::wait(&format!("{id}#evidence")).await;
    evidence
}

/// Canonical row replacement revokes either origin's active claim if its row
/// identity is gone. Callers hold the rows write lock. A rolled-back Error
/// only fences retired worker frames; a quiet ResumedStop rollback can also
/// carry its origin into another Retry, so it remains identity-bound.
pub(crate) fn prune_superseded_resumed_retries(retry_starting: &RetryStarting, rows: &[Instance]) {
    retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|id, owner| {
            (owner.rolled_back && owner.origin == RetryOrigin::Error)
                || rows.iter().find(|row| row.id == *id).is_some_and(|row| {
                    owner
                        .resumed_row
                        .as_ref()
                        .is_some_and(|identity| identity.matches(row))
                })
        });
}

/// Forget a Retry's attempt once its row has left `Starting`.
pub(crate) fn settle_retry_starting(
    retry_starting: &RetryStarting,
    inst: &Instance,
    old_status: Status,
) {
    if old_status == Status::Starting && inst.status != Status::Starting {
        retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&inst.id);
    }
}

/// Forgets a rolled-back Retry once its new worker reports a status past the watermark. True
/// when that report is an Error: the attempt's own failure, whichever failure frame comes first
/// (an incompatible agent publishes one before its startup error).
fn take_rolled_back_retry(
    retry_starting: &RetryStarting,
    id: &str,
    seq: u64,
    projected: Status,
    retired: Option<(u64, u64)>,
) -> bool {
    let mut owners = retry_starting.lock().unwrap_or_else(|e| e.into_inner());
    match owners.get(id) {
        Some(owner) if owner.rolled_back && seq > owner.retired_through(retired) => {
            owners.remove(id);
            projected == Status::Error
        }
        _ => false,
    }
}

/// A rolled-back Retry's new worker failed to start. Its rollback put the Error back first,
/// so the failure is new and re-arms push's error dwell.
fn report_failure_after_rollback(
    inst: &mut Instance,
    status_tx: &broadcast::Sender<StatusChange>,
) -> Option<PublicationFence> {
    tracing::info!(
        target: "acp.retry_starting",
        session = %inst.id,
        status = ?inst.status,
        "Retry's new worker failed to start after its rollback"
    );
    if inst.status == Status::Error {
        if !inst.is_trashed() {
            crate::server::push::publish_new_failure(status_tx, inst);
        }
        return None;
    }
    apply_status_intent(inst, StatusPolicy::Authoritative, Status::Error, status_tx)
}

/// Scoped callers have already checked the worker epoch and native subject.
fn apply_retry_aware_status(
    state: &AppState,
    inst: &mut Instance,
    seq: u64,
    policy: StatusPolicy,
    projected: Status,
) -> Option<PublicationFence> {
    apply_retry_projection(state, inst, seq, projected, |inst| {
        apply_status_intent(
            inst,
            policy,
            state.access_requests.hold(&inst.id, projected),
            &state.status_tx,
        )
    })
}

fn apply_retry_projection(
    state: &AppState,
    inst: &mut Instance,
    seq: u64,
    projected: Status,
    apply: impl FnOnce(&mut Instance) -> Option<PublicationFence>,
) -> Option<PublicationFence> {
    let old = inst.status;
    let retired = state.acp_supervisor.retired_through(&inst.id);
    if take_rolled_back_retry(&state.retry_starting, &inst.id, seq, projected, retired) {
        report_failure_after_rollback(inst, &state.status_tx)
    } else if !retired_before_retry(&state.retry_starting, inst, seq, retired) {
        let fence = apply(inst);
        settle_retry_starting(&state.retry_starting, inst, old);
        fence
    } else {
        None
    }
}

fn retry_policy(origin: RetryOrigin) -> StatusPolicy {
    match origin {
        RetryOrigin::Error => StatusPolicy::Launch,
        RetryOrigin::ResumedStop => StatusPolicy::ResumedLaunch,
    }
}

fn status_before_retry(origin: RetryOrigin) -> Status {
    match origin {
        RetryOrigin::Error => Status::Error,
        RetryOrigin::ResumedStop => Status::Idle,
    }
}

/// A Retry's `Starting`, held until the launch succeeds. Dropped armed (an error return, a
/// panic or a cancelled handler), it restores the prior status unless a newer frame moved the
/// row or a later attempt owns it. A resumed stop's launch failure is new instead: it is
/// published as the Agent's startup error.
pub(crate) struct RetryStartingGuard {
    state: Arc<AppState>,
    id: String,
    attempt: u64,
    epoch: Option<u64>,
    origin: RetryOrigin,
    failure: Option<RetryFailure>,
    launch_failure: Option<RetryStartupPublication>,
    window: Option<crate::acp::supervisor::RetryWindow>,
    armed: bool,
}

/// A resumed stop's launch failure, published as the Agent's startup error.
struct RetryFailure {
    message: String,
    cause: Option<crate::acp::state::StartupCause>,
    /// Held until the error is stored, so a newer launch's error comes after it.
    exclusion: Option<crate::server::acp_sandbox::LaunchExclusion>,
}

impl RetryStartingGuard {
    /// Moves a row at `origin`'s status to `Starting`, or takes over the `Starting` an earlier
    /// attempt left, keeping that attempt's origin; `None` otherwise. Callers hold the session's
    /// launch admission (a spawn reservation, or a restart claim with the old worker gone), which
    /// proves no earlier attempt is still launching, so taking over is safe even before that
    /// attempt's guard has dropped. `epoch` is that admission's launch epoch.
    pub(crate) async fn begin(
        state: &Arc<AppState>,
        id: &str,
        origin: RetryOrigin,
        epoch: u64,
    ) -> Option<Self> {
        Self::arm(state, id, origin, Some(epoch)).await
    }

    /// A resumed stop's `Starting`, armed before sandbox preparation. A previous Retry
    /// may still be rolling back, or may have quietly restored Idle. Recognize and take
    /// over that same resumed row atomically with the owner lock. Both callers hold the
    /// session's launch exclusion and a successful spawn reservation (so the earlier
    /// launch is no longer in flight); [`Self::admit`] records the new launch's epoch.
    /// Other origins still wait for [`Self::begin`].
    pub(crate) async fn prepare(
        state: &Arc<AppState>,
        id: &str,
        origin: RetryOrigin,
    ) -> Option<Self> {
        Self::arm(state, id, origin, None).await
    }

    async fn arm(
        state: &Arc<AppState>,
        id: &str,
        origin: RetryOrigin,
        epoch: Option<u64>,
    ) -> Option<Self> {
        let mut instances = state.instances.write().await;
        let inst = instances.iter_mut().find(|i| i.id == id)?;
        let attempt = NEXT_RETRY_ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut owners = state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A claimed startup commit advances its frontier under this owner lock.
        let watermark = state.acp_supervisor.latest_seq(id);
        let took_over = inst.status == Status::Starting;
        let origin = match (inst.status, owners.get(id)) {
            (Status::Starting, Some(earlier))
                if !earlier.rolled_back
                    && (earlier.matches_resumed_row(inst)
                        || (epoch.is_some() && earlier.origin == RetryOrigin::Error)) =>
            {
                earlier.origin
            }
            (Status::Starting, _) => return None,
            // An unprojected new frame also supersedes quiet rollback evidence.
            (Status::Idle, Some(earlier))
                if earlier.was_resumed_idle(inst) && watermark == earlier.watermark =>
            {
                RetryOrigin::ResumedStop
            }
            _ => origin,
        };
        if epoch.is_none() && origin != RetryOrigin::ResumedStop {
            return None;
        }
        if !took_over {
            let fence = apply_status_intent(
                inst,
                retry_policy(origin),
                Status::Starting,
                &state.status_tx,
            )?;
            state.note_row_mutation();
            state.runtime.request_publish_after(fence);
        }
        owners.insert(
            id.to_string(),
            RetryAttempt {
                attempt,
                watermark,
                epoch,
                origin,
                rolled_back: false,
                resumed_row: Some(crate::acp::startup_claim::RetryRowIdentity::of(inst)),
                restored_idle: false,
            },
        );
        tracing::debug!(
            target: "acp.retry_starting",
            session = %id,
            attempt,
            watermark,
            took_over,
            "Retry shows Starting"
        );
        Some(Self {
            state: state.clone(),
            id: id.to_string(),
            attempt,
            epoch,
            origin,
            failure: None,
            launch_failure: None,
            window: Some(state.acp_supervisor.begin_retry_window(id, attempt)),
            armed: true,
        })
    }

    /// Admitted with `epoch`: from here the attempt is a launch, as one [`Self::begin`] armed.
    /// The watermark moves up to now, so frames before the launch stay the retired worker's.
    pub(crate) async fn admit(&mut self, epoch: u64) {
        let _instances = self.state.instances.write().await;
        let mut owners = self
            .state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let watermark = self.state.acp_supervisor.latest_seq(&self.id);
        if let Some(owner) = owners
            .get_mut(&self.id)
            .filter(|owner| owner.attempt == self.attempt)
        {
            owner.epoch = Some(epoch);
            owner.watermark = owner.watermark.max(watermark);
        }
        drop(owners);
        self.epoch = Some(epoch);
    }

    /// The sandbox preparation failed with `error`: for a resumed stop, the Agent's startup error.
    /// Not a refusal the handler answers itself: a superseded or gone row, a blocked start, a
    /// required sandbox login, or an unavailable store, whose response already tells the waiting
    /// Client what to do.
    pub(crate) fn fail_preparation(
        mut self,
        agent: &str,
        error: &anyhow::Error,
        exclusion: Option<crate::server::acp_sandbox::LaunchExclusion>,
    ) {
        if error.is::<crate::session::LifecycleReservationError>()
            || error.is::<crate::session::SessionGone>()
            || error.is::<crate::session::StartBlocked>()
            || error.is::<crate::session::SandboxLoginRequired>()
            || error.is::<crate::session::NativeStoreUnavailable>()
        {
            return;
        }
        tracing::warn!(target: "acp.retry_starting", session = %self.id,
            "sandbox preparation failed: {error:#}");
        self.failure = Some(RetryFailure {
            message: format!(
                "Failed to prepare the sandbox for structured view agent {agent:?}: {}",
                crate::server::acp_sandbox::launch_error_text(error)
            ),
            cause: crate::acp::state::StartupCause::of_launch_error(error),
            exclusion,
        });
    }

    /// The supervisor owns admitted diagnostics. The guard only settles the row and cache.
    pub(crate) async fn launch(
        mut self,
        request: crate::acp::supervisor::SpawnRequest,
        reservation: crate::acp::supervisor::ResumeReservation,
    ) -> Result<(), crate::acp::supervisor::SupervisorError> {
        let mut report = RetryStartupReport::new(
            StartupErrorClaim {
                owners: Arc::clone(&self.state.retry_starting),
                id: self.id.clone(),
                attempt: self.attempt,
            },
            self.origin,
        );
        let result = self
            .state
            .acp_supervisor
            .spawn_inner_with_retry(request, reservation, &mut report)
            .await;
        if result.as_ref().is_err_and(|error| match self.origin {
            RetryOrigin::ResumedStop => error.is_final_resumed_retry_failure(),
            RetryOrigin::Error => error.is_final_startup_failure(),
        }) {
            self.launch_failure = Some(report.publication);
        }
        if result.is_ok() {
            self.disarm();
        }
        result
    }

    /// The launch succeeded: the new worker's own frames now move the row.
    pub(crate) fn disarm(mut self) {
        tracing::debug!(
            target: "acp.retry_starting",
            session = %self.id,
            attempt = self.attempt,
            "Retry launched; the new worker's frames move the row"
        );
        self.armed = false;
    }
}

impl Drop for RetryStartingGuard {
    fn drop(&mut self) {
        // Outside a runtime (Daemon shutdown) there is nothing to revert into; boot re-projects.
        if !self.armed || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let state = self.state.clone();
        let id = std::mem::take(&mut self.id);
        let (attempt, epoch) = (self.attempt, self.epoch);
        let origin = self.origin;
        let failure = self.failure.take();
        let launch_failure = self.launch_failure.take();
        let window = self.window.take();
        self.state
            .runtime
            .work
            .spawn("server.acp.retry_starting_revert", async move {
                revert_retry_starting(&state, &id, attempt, epoch, origin, failure, launch_failure)
                    .await;
                drop(window);
                #[cfg(test)]
                retry_test_gate::RevertGate::wait(&format!("{id}#reverted")).await;
            });
    }
}

fn retry_failure_tail_is_neutral(
    mut frontier: u64,
    latest: u64,
    events: Vec<crate::acp::event_store::StoredEvent>,
    failed_writes: Vec<u64>,
) -> bool {
    let mut failed = failed_writes.into_iter().peekable();
    for event in events {
        while let Some(seq) = failed.next_if(|seq| *seq < event.seq) {
            if frontier.checked_add(1) != Some(seq) {
                return false;
            }
            frontier = seq;
        }
        if failed.peek() == Some(&event.seq)
            || frontier.checked_add(1) != Some(event.seq)
            || !neutral_after_retry_failure(&event.event, &event.metadata)
        {
            return false;
        }
        frontier = event.seq;
    }
    for seq in failed {
        if frontier.checked_add(1) != Some(seq) {
            return false;
        }
        frontier = seq;
    }
    frontier == latest
}

async fn revert_retry_starting(
    state: &AppState,
    id: &str,
    attempt: u64,
    epoch: Option<u64>,
    origin: RetryOrigin,
    failure: Option<RetryFailure>,
    launch_failure: Option<RetryStartupPublication>,
) {
    #[cfg(test)]
    retry_test_gate::RevertGate::wait(id).await;
    // Installed, the launch succeeded even if its request dropped later: the worker's frames move
    // the row. Its handler awaited the launch inline, so no install can follow this check. An
    // attempt never admitted has no launch to install.
    if let Some(epoch) = epoch {
        if state
            .acp_supervisor
            .is_current_worker_generation(id, epoch)
            .await
        {
            return;
        }
    }
    let mut instances = state.instances.write().await;
    // Only preparation failures from Stopped need a caller-owned diagnostic.
    let failure = failure.filter(|_| origin == RetryOrigin::ResumedStop);
    {
        let mut owners = state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A newer frame settled the row, or a later attempt owns it now.
        let Some(owner) = owners
            .get_mut(id)
            .filter(|owner| owner.attempt == attempt && !owner.rolled_back)
        else {
            return;
        };
        // A replacement may retain the same id and Starting projection.
        if (origin == RetryOrigin::ResumedStop || launch_failure.is_some())
            && !instances
                .iter()
                .find(|row| row.id == id)
                .is_some_and(|row| owner.origin == origin && owner.matches_retry_row(row))
        {
            owners.remove(id);
            return;
        }
        owner.rolled_back = failure.is_none() && launch_failure.is_none();
    }
    if let Some(inst) = instances
        .iter_mut()
        .find(|i| i.id == id && i.status == Status::Starting)
    {
        let identity = (inst.created_at, inst.lifecycle_generation);
        let receipt = if let Some(RetryFailure {
            message,
            cause,
            exclusion: _exclusion,
        }) = failure
        {
            tracing::info!(
                target: "acp.retry_starting",
                session = %id,
                attempt,
                "Retry from a resumed stop failed; publishing its startup error"
            );
            drop(instances);
            let claim = StartupErrorClaim {
                owners: Arc::clone(&state.retry_starting),
                id: id.to_owned(),
                attempt,
            };
            let diagnostic = Event::AgentStartupError {
                message: message.clone(),
                cause: cause.clone(),
                scheduled_wake: false,
                native_subject: None,
            };
            match state
                .acp_supervisor
                .publish_startup_error_for(id, message, cause, claim)
            {
                Some((seq, true)) => (seq, None, Some(Box::new(diagnostic)), None),
                _ => return,
            }
        } else {
            match launch_failure {
                Some(RetryStartupPublication::Stored {
                    seq,
                    life,
                    event,
                    detail,
                }) => {
                    drop(instances);
                    (seq, Some(life), Some(event), detail)
                }
                Some(RetryStartupPublication::Unacknowledged { seq, life, detail }) => {
                    drop(instances);
                    (seq, Some(life), None, detail)
                }
                Some(RetryStartupPublication::Rejected) => return,
                Some(
                    RetryStartupPublication::NotReported | RetryStartupPublication::Unavailable,
                ) => {
                    if let Some(old) =
                        commit_status_intent(inst, StatusPolicy::Authoritative, Status::Error)
                    {
                        state
                            .retry_starting
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(id);
                        let fence = publish_status_change(&state.status_tx, inst, old)
                            .unwrap_or_else(PublicationFence::capture);
                        state.note_row_mutation();
                        drop(instances);
                        state.runtime.request_publish_after(fence);
                    }
                    return;
                }
                None => {
                    let restored = commit_status_intent(
                        inst,
                        StatusPolicy::Authoritative,
                        status_before_retry(origin),
                    );
                    let fence = restored.and_then(|prev| {
                        if origin == RetryOrigin::ResumedStop {
                            let mut owners = state
                                .retry_starting
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if let Some(owner) =
                                owners.get_mut(id).filter(|owner| owner.attempt == attempt)
                            {
                                owner.restored_idle = owner.matches_resumed_row(inst);
                            }
                        }
                        crate::server::push::publish_retry_rollback(&state.status_tx, inst, prev)
                    });
                    if fence.is_some() {
                        state.note_row_mutation();
                    }
                    drop(instances);
                    if let Some(fence) = fence {
                        state.runtime.request_publish_after(fence);
                    }
                    return;
                }
            }
        };
        let (seq, life, diagnostic, detail) = receipt;
        // The diagnostic is history. Every later position needs either a neutral
        // durable event or a confirmed failure to append a neutral notice.
        let mut frontier = seq;
        loop {
            let mut rows = state.instances.write().await;
            let Some(result) =
                state
                    .acp_supervisor
                    .with_sequence_lock_for_receipt(id, life, |latest| {
                        if latest != frontier {
                            return Err(latest);
                        }
                        let mut owners = state
                            .retry_starting
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let Some(owner) = owners
                            .get(id)
                            .filter(|owner| owner.attempt == attempt && !owner.rolled_back)
                        else {
                            return Ok(None);
                        };
                        let Some(row) = rows.iter_mut().find(|row| {
                            row.id == id
                                && row.status == Status::Starting
                                && row.created_at == identity.0
                                && row.lifecycle_generation == identity.1
                                && owner.origin == origin
                                && owner.matches_retry_row(row)
                        }) else {
                            return Ok(None);
                        };
                        let Some(old) =
                            commit_status_intent(row, StatusPolicy::Authoritative, Status::Error)
                        else {
                            return Ok(None);
                        };
                        owners.remove(id);
                        drop(owners);
                        if let Some(detail) = &detail {
                            state.acp_control_cache.record_start_error(id, detail);
                        }
                        if let Some(diagnostic) = &diagnostic {
                            state.acp_control_cache.record_start_error(id, diagnostic);
                        }
                        let fence = publish_status_change(&state.status_tx, row, old)
                            .unwrap_or_else(PublicationFence::capture);
                        state.note_row_mutation();
                        Ok(Some(fence))
                    })
            else {
                return;
            };
            drop(rows);
            match result {
                Ok(fence) => {
                    if let Some(fence) = fence {
                        state.runtime.request_publish_after(fence);
                    }
                    return;
                }
                Err(latest) if latest > frontier => {
                    // Read outside rows, counter and owner locks; a later
                    // allocation will be rechecked under those locks.
                    let supervisor = Arc::clone(&state.acp_supervisor);
                    let store = Arc::clone(&state.acp_event_store);
                    let session = id.to_owned();
                    let Ok(Ok(neutral)) = tokio::task::spawn_blocking(move || {
                        // A notice can be allocated but not yet queued.
                        supervisor.wait_for_retry_history(&session);
                        supervisor.flush_events();
                        let failed = supervisor
                            .retry_history_failed_neutral_writes(&session, frontier, latest);
                        store
                            .replay_through(&session, frontier, latest)
                            .map(|events| {
                                retry_failure_tail_is_neutral(frontier, latest, events, failed)
                            })
                    })
                    .await
                    else {
                        return;
                    };
                    if !neutral {
                        return;
                    }
                    frontier = latest;
                }
                Err(_) => return,
            }
        }
    }
}

/// Fold a projected status into an `Instance` under `policy`. Pure mutation;
/// callers hold the write lock. Sends a `StatusChange` on
/// `status_tx` so push notifications and the dashboard see the
/// transition like any tmux-driven one. Returns that broadcast's commit fence so a delayed
/// publication request can share a subscriber's projection of the same change.
pub(crate) fn apply_status_intent(
    inst: &mut Instance,
    policy: StatusPolicy,
    target: Status,
    status_tx: &broadcast::Sender<StatusChange>,
) -> Option<PublicationFence> {
    commit_status_intent(inst, policy, target)
        .and_then(|prev| publish_status_change(status_tx, inst, prev))
}

/// [`apply_status_intent`] without the publish: the status it moved the row from, if it did.
fn commit_status_intent(
    inst: &mut Instance,
    policy: StatusPolicy,
    target: Status,
) -> Option<Status> {
    // Genuine in-flight terminal states: never fight them.
    if inst.is_trashed() || matches!(inst.status, Status::Deleting | Status::Creating) {
        return None;
    }
    match policy {
        // A Stopped session must not be woken by a trailing worker event.
        StatusPolicy::Authoritative if inst.status == Status::Stopped => return None,
        StatusPolicy::Authoritative => {}
        // Background work cannot resolve main-turn Waiting, Error or Stopped.
        // Error describes a failed operation or connection, not necessarily death.
        StatusPolicy::Background => {
            if matches!(
                inst.status,
                Status::Stopped | Status::Waiting | Status::Error
            ) {
                return None;
            }
        }
        // Lifecycle authority can repair a stale Error/Stopped projection.
        StatusPolicy::Heal => {
            if !matches!(
                inst.status,
                Status::Error | Status::Stopped | Status::Starting
            ) {
                return None;
            }
        }
        StatusPolicy::Launch => {
            if inst.status != Status::Error {
                return None;
            }
        }
        StatusPolicy::ResumedLaunch => {
            if inst.status != Status::Idle {
                return None;
            }
        }
    }
    // A plugin's sessions.turn.send marks a resting session pending right before waking it, so
    // the active-session cap counts it before this, its first real status report, lands.
    // Checked against `target` ahead of the no-op return below (not gated by it): a redundant
    // intent that resolves to a status the row is already in must still release a stale mark.
    if revival_pending_clears_on(target) {
        inst.plugin_revival_pending = false;
    }
    if inst.status == target {
        return None;
    }
    let prev = inst.status;
    inst.status = target;
    // last_accessed_at is deliberately NOT stamped here (#3465 residual).
    inst.set_idle_entry((target == Status::Idle).then(crate::time::Timestamp::now));
    inst.note_structured_first_turn_status();
    Some(prev)
}

/// Write `at` into the row's `last_idle_at` on disk, never moving it back. Structured rows get no
/// passive status patch, so without this a daemon restart drops the stamp.
async fn persist_last_idle_at(
    file_watch: std::sync::Arc<crate::file_watch::FileWatchService>,
    id: String,
    profile: String,
    at: crate::time::Timestamp,
) {
    _ = api::persist_session_update(profile, "acp idle time", file_watch, move |all| {
        if let Some(inst) = all.iter_mut().find(|i| i.id == id) {
            inst.last_idle_at = inst.last_idle_at.max(Some(at));
        }
    })
    .await;
}

/// Whether a structured row whose ACP status just moved should take the
/// automatic unread mark, i.e. whether its turn just finished.
///
/// `inst` is the row *after* [`apply_status_intent`] ran and `old_status` is
/// the snapshot taken before it. The predicate is deliberately byte-identical
/// to the one in [`super::status_poll::decide_passive_transition`] and in the
/// TUI's
/// `apply_status_update`, so "a turn just finished" means the same thing on
/// every surface.
///
/// `Running -> Idle` is the whole edge. An approval or elicitation excursion
/// comes back through `Set(Running)` (`ApprovalResolved` /
/// `ElicitationResolved`) before the turn's `Stopped`, so an answered-then-
/// completed turn still ends on this edge and needs no case of its own. A
/// direct `Waiting -> Idle` means the turn stopped while still blocked on the
/// user, who is by construction present for it. Successful and parked stops
/// project `Idle`; `prompt_failed` projects `Error`, so it does not mark unread.
pub(super) fn should_mark_acp_unread(
    inst: &Instance,
    old_status: Status,
    unread_enabled: bool,
) -> bool {
    unread_enabled
        && inst.is_structured()
        && old_status == Status::Running
        && inst.status == Status::Idle
        && !inst.unread
}

/// Serialize the durable unread mark and its mirror with explicit unread edits.
/// A missing disk row must never produce a live mark. `last_idle_at` rides the same write.
pub(super) async fn persist_and_mirror_unread(
    instances: &RwLock<Vec<Instance>>,
    instance_lock: &tokio::sync::Mutex<()>,
    file_watch: Arc<crate::file_watch::FileWatchService>,
    id: &str,
    profile: String,
    last_idle_at: Option<crate::time::Timestamp>,
) -> bool {
    let _guard = instance_lock.lock().await;
    let persist_id = id.to_string();
    let persisted = api::persist_session_update(
        profile.clone(),
        "acp turn-end unread",
        file_watch,
        move |instances| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) {
                inst.mark_unread();
                inst.last_idle_at = inst.last_idle_at.max(last_idle_at);
                true
            } else {
                false
            }
        },
    )
    .await;
    let Ok((marked, _, _)) = persisted else {
        return false;
    };
    if !marked {
        tracing::debug!(
            target: "acp.event_listener",
            session = %id,
            profile = %profile,
            "turn-end unread write found no row in that profile store (moved?); \
             not mirroring so memory cannot disagree with disk"
        );
        return false;
    }
    let mut instances = instances.write().await;
    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
        inst.mark_unread();
    }
    true
}

/// Re-derive every structured row's status from the durable event log after the
/// ACP broadcast dropped frames, marking any row whose turn ended while we were
/// not listening. Returns the number of rows marked.
///
/// `acp_events_tx` is a `broadcast` of [`super::state::ACP_CHANNEL_CAPACITY`],
/// and a lagged
/// receiver is told only *how many* frames it missed, never which. Status
/// tolerated that because it is level-triggered: any later event re-derives the
/// right value. The unread mark is edge-triggered, so a dropped `Stopped` loses
/// it permanently, and nothing else would ever produce it.
///
/// The events themselves are durable (recorded before broadcast), so the log is
/// the recovery source: it hydrates the same fold `seed_acp_statuses` reads at
/// boot.
///
/// This deliberately does NOT reuse `seed_acp_statuses`, despite the shared
/// shape, because the two differ on both points that matter:
///
/// - **Boot must not mark.** Its replay re-reads history, so a `Stopped` from
///   before the restart would re-mark a row the user has already read, on every
///   restart. Here a `Stopped` under a still-`Running` memory status is evidence
///   of a turn that ended during this daemon's life and was missed.
/// - **Boot lifts a stale `Stopped`**, because a persisted `Stopped` from a
///   daemon that died mid-turn would otherwise trap the dot grey. Mid-run a
///   `Stopped` in memory is a deliberate stop, so `apply_status_intent`'s guard
///   should keep it.
pub(super) async fn recover_structured_unread_after_lag(
    instances: &RwLock<Vec<Instance>>,
    service: &crate::server::session_service::SessionService,
    instance_locks: &RwLock<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    file_watch: Arc<crate::file_watch::FileWatchService>,
    status_tx: &broadcast::Sender<StatusChange>,
    retry_starting: &RetryStarting,
    boot_seeds: &BootSeeds,
) -> usize {
    let ids: Vec<String> = instances
        .read()
        .await
        .iter()
        .filter(|i| i.is_structured())
        .map(|i| i.id.clone())
        .collect();
    let unread_enabled = crate::session::unread_enabled();
    let mut marked = 0usize;
    for id in ids {
        // Still deferred means no frame of it was dropped.
        if boot_seed_head(boot_seeds, &id).is_some() {
            continue;
        }
        let Some(mut observation) =
            recoverable_sidebar_observation(service, &id, retry_starting).await
        else {
            continue;
        };
        let namespace = Arc::clone(&observation.owner.profile_namespace);
        let _namespace = namespace.read().await;
        let lock = instance_lock_in(instance_locks, &id).await;
        let _mutation = lock.lock().await;
        let mut rows = instances.write().await;
        let Some(inst) = rows.iter_mut().find(|row| row.id == id) else {
            continue;
        };
        let applied = observation.try_apply(&id, inst, |inst, storage, observation| {
            let old_status = inst.status;
            let idle_before = inst.last_idle_at;
            let _ = apply_retry_projection(
                &observation.owner,
                inst,
                observation.seq,
                observation.status,
                |inst| {
                    apply_status_intent(
                        inst,
                        StatusPolicy::Authoritative,
                        observation.status,
                        status_tx,
                    )
                },
            );
            let unread = should_mark_acp_unread(inst, old_status, unread_enabled);
            let idle_stamp = inst
                .last_idle_at
                .filter(|_| inst.last_idle_at != idle_before);
            if unread || idle_stamp.is_some() {
                storage.update(|disk, _| {
                    let row = disk
                        .iter_mut()
                        .find(|row| row.id == id)
                        .ok_or(crate::session::SessionGone)?;
                    anyhow::ensure!(
                        observation.matches_row(row, storage)?,
                        crate::session::LifecycleReservationError::Superseded
                    );
                    row.last_idle_at = row.last_idle_at.max(idle_stamp);
                    if unread {
                        row.mark_unread();
                    }
                    Ok(())
                })?;
                if unread {
                    inst.mark_unread();
                }
                file_watch.notify_local_change(storage.sessions_path());
            }
            if old_status != inst.status || unread {
                service
                    .mutation_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                observation.owner.runtime.request_publish();
            }
            Ok(unread)
        });
        if applied == Some(true) {
            marked += 1;
        }
    }
    marked
}

/// Fold a derived `AcpSessionChange` into an `Instance`. Returns the
/// owning profile when sessions.json needs to be re-saved (so the new
/// `acp_session_id` survives daemon restart), or `None` if the
/// change was a no-op or no change was emitted.
/// `assignment_scoped` requires native launch admission or the matching retained
/// handoff. An identity observation alone cannot complete pending work or alter a pin.
/// `live_worker` never grants admission; only typed launch completion ends dormancy.
pub(super) fn apply_acp_session_change(
    inst: &mut Instance,
    session_id: &str,
    change: Option<&AcpSessionChange>,
    assignment_scoped: bool,
    live_worker: bool,
) -> Option<String> {
    let assignment_scoped = assignment_scoped && live_worker;
    if !inst.is_structured()
        || inst.terminal_handoff.as_ref().is_some_and(|intent| {
            intent.stage != crate::session::TerminalHandoffStage::RetirementPending
        })
    {
        return None;
    }
    let AcpSessionChange::Assigned(new_id) = change?;
    let same_acp_session = inst.acp_session_id.as_deref() == Some(new_id.as_str());
    if !assignment_scoped {
        let pin_matches = matches!(&inst.resume_intent,
                    crate::session::ResumeIntent::Use(target) if target == new_id);
        let contradicts_choice = match &inst.resume_intent {
            crate::session::ResumeIntent::Default => false,
            crate::session::ResumeIntent::Use(target) => target != new_id,
            crate::session::ResumeIntent::Cleared | crate::session::ResumeIntent::Fork { .. } => {
                true
            }
        };
        let contradicts_binding = inst.resume_binding.as_ref().is_some_and(|binding| {
            binding.provenance == crate::session::ConversationProvenance::Asserted
                && binding.session_id != *new_id
        });
        let pending_flow = inst.fork_pending.is_some() || inst.import_pending == Some(true);
        if contradicts_choice
            || contradicts_binding
            || (pending_flow && !same_acp_session && !pin_matches)
        {
            return None;
        }
    }
    let cleared_import_pending = if assignment_scoped && same_acp_session {
        inst.import_pending.take().unwrap_or(false)
    } else {
        false
    };
    if same_acp_session {
        if cleared_import_pending {
            tracing::info!(
                target: "acp.event_listener",
                session = %session_id,
                cleared_import_pending,
                "cleared import marker on ACP reassignment"
            );
            return Some(inst.source_profile.clone());
        }
        return None;
    }
    tracing::info!(
        target: "acp.event_listener",
        session = %session_id,
        acp_session_id = %new_id,
        "persisting agent-assigned ACP session id"
    );
    inst.acp_session_id = Some(new_id.clone());
    if assignment_scoped && inst.fork_pending.take().is_some() {
        inst.import_pending = None;
    }
    if !assignment_scoped || !matches!(inst.resume_intent, crate::session::ResumeIntent::Default) {
        return Some(inst.source_profile.clone());
    }
    if let Some(stale) = inst.resume_binding.as_ref().filter(|binding| {
        binding.provenance == crate::session::ConversationProvenance::Asserted
            && inst.acp_session_id.as_deref() != Some(binding.session_id.as_str())
    }) {
        tracing::info!(
            target: "acp.event_listener",
            session = %session_id,
            stale_id = %stale.session_id,
            "dropping asserted conversation binding that no longer matches the ACP id"
        );
        inst.resume_binding = None;
    }
    Some(inst.source_profile.clone())
}

pub(super) fn derive_acp_session_change(event: &crate::acp::Event) -> Option<AcpSessionChange> {
    AcpSessionChange::from_event(event)
}

/// How an event's projected sidebar status may overwrite the row's current
/// one. The value itself always comes from the folded `AcpState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusPolicy {
    Authoritative,
    /// A no-op while the sidebar sits on a status only the main turn may
    /// resolve: `Waiting`, `Stopped` or `Error`. Used only by background
    /// work events (#4001).
    Background,
    /// Only takes effect from `Error`, `Stopped` or a Retry's `Starting`: a fresh worker attached.
    Heal,
    /// A Retry starting the Agent from `Error`. Set by handlers, never by an event.
    Launch,
    /// A Retry starting the Agent from a `Stopped` row that `resume_structured_stop` saved
    /// `Idle`. The handler still holds the launch admission, so no worker has moved it since.
    ResumedLaunch,
}

/// The events that move the sidebar status, and how.
pub(crate) fn status_policy(event: &crate::acp::Event) -> Option<StatusPolicy> {
    status_policy_for_subject(event, event.native_subject())
}

fn status_policy_for_subject(
    event: &crate::acp::Event,
    subject: Option<crate::acp::state::NativeEventSubject>,
) -> Option<StatusPolicy> {
    use crate::acp::state::NativeSubjectEvent;
    match subject.map(|subject| subject.kind) {
        Some(
            NativeSubjectEvent::ChannelUnavailable(_) | NativeSubjectEvent::AdmissionRefusal(_),
        ) => {
            return Some(StatusPolicy::Authoritative);
        }
        Some(NativeSubjectEvent::ChannelReady) => return Some(StatusPolicy::Heal),
        _ => {}
    }
    use crate::acp::Event;
    match event {
        Event::UserPromptSent { .. }
        | Event::UserDiffCommentsPrompt { .. }
        | Event::ApprovalRequested { .. }
        | Event::ApprovalResolved { .. }
        | Event::ElicitationRequested { .. }
        | Event::ElicitationResolved { .. }
        | Event::ThinkingStarted
        | Event::AgentThoughtChunk { .. }
        | Event::AgentMessageChunk { .. }
        | Event::AgentMessageImage { .. }
        | Event::ToolCallStarted { .. }
        | Event::Stopped { .. }
        | Event::PromptRuntimeError { .. }
        | Event::AgentStartupError { .. }
        | Event::IncompatibleAgent { .. }
        | Event::IntegrationLost { .. } => Some(StatusPolicy::Authoritative),
        Event::BackgroundAgentLaunched { .. }
        | Event::BackgroundTaskStarted { .. }
        | Event::BackgroundAgentProgress {
            status: crate::acp::state::BackgroundAgentStatus::Running,
            ..
        }
        | Event::BackgroundAgentCompleted { .. }
        | Event::BackgroundTaskFinished { .. }
        | Event::SubagentUpdated { .. } => Some(StatusPolicy::Background),
        Event::RateLimitAutoResumed { .. } => Some(StatusPolicy::Heal),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::event_sender::EventMetadata;
    use crate::acp::protocol::AcpBroadcastFrame;
    use crate::server::acp_ws::replay_fixture_metadata;
    use crate::server::test_support;

    /// An epoch no worker is installed under, for a Retry whose launch these tests never install.
    const NO_LAUNCH: u64 = 0;

    /// Seed `profile`'s store with `rows`, so a persist closure has a matching
    /// id to mark. Mirrors the shape used by the `flush_passive_transition_*`
    /// tests in `status_poll.rs`.
    fn seed_profile_store(profile: &str, rows: Vec<Instance>) {
        crate::session::Storage::new_unwatched(profile)
            .expect("storage")
            .update(move |instances, _groups| {
                *instances = rows;
                Ok(())
            })
            .expect("seed write");
    }

    fn load_profile_row(profile: &str, id: &str) -> Option<Instance> {
        crate::session::Storage::new_unwatched(profile)
            .expect("storage")
            .load()
            .expect("load")
            .into_iter()
            .find(|i| i.id == id)
    }

    /// A structured row's idle stamp reaches the stored row, and an older one never moves it back.
    #[tokio::test]
    #[serial_test::serial]
    async fn persist_last_idle_at_writes_forward_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());

        let profile = "acp-idle-stamp";
        let mut inst = Instance::new("acp-session", "/tmp/acp");
        inst.runtime = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        let id = inst.id.clone();
        seed_profile_store(profile, vec![inst]);

        let late = crate::time::Timestamp::now();
        let early = late - crate::time::Duration::hours(1);
        let noop = crate::file_watch::FileWatchService::noop;
        persist_last_idle_at(noop(), id.clone(), profile.to_string(), late).await;
        assert_eq!(
            load_profile_row(profile, &id).unwrap().last_idle_at,
            Some(late)
        );
        persist_last_idle_at(noop(), id.clone(), profile.to_string(), early).await;
        assert_eq!(
            load_profile_row(profile, &id).unwrap().last_idle_at,
            Some(late)
        );

        let gone = "acp-idle-stamp-deleted";
        persist_last_idle_at(noop(), id, gone.to_string(), late).await;
        let gone_dir = crate::session::get_app_dir()
            .unwrap()
            .join("profiles")
            .join(gone);
        assert!(
            !gone_dir.exists(),
            "a late save must not recreate a deleted profile"
        );
    }

    /// A failed write must not strand a memory-only mark, the #2755 rule that
    /// `flush_passive_transition_defers_unread_until_persist_ok` (in
    /// `status_poll.rs`) locks for the tmux poller. Separate test rather than a
    /// row in the one above because it needs the store deliberately broken.
    #[tokio::test]
    #[serial_test::serial]
    async fn persist_and_mirror_unread_skips_the_mirror_on_a_failed_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());

        // A failed write must not strand a memory-only mark (#2755), the rule
        // `flush_passive_transition_defers_unread_until_persist_ok` (in
        // `status_poll.rs`) locks for the tmux poller.
        let profile = "acp-unread-write-failure";
        // Making `sessions.json` a directory makes the read-modify-write fail.
        let dir = crate::session::get_profile_dir(profile).expect("profile dir");
        std::fs::create_dir_all(dir.join("sessions.json")).expect("sessions.json dir");

        let mut inst = Instance::new("acp-session", "/tmp/acp");
        inst.runtime = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        let id = inst.id.clone();
        let instances = RwLock::new(vec![inst]);
        let lock = tokio::sync::Mutex::new(());

        let landed = persist_and_mirror_unread(
            &instances,
            &lock,
            crate::file_watch::FileWatchService::noop(),
            &id,
            profile.to_string(),
            None,
        )
        .await;

        assert!(!landed);
        assert!(
            !instances.read().await[0].unread,
            "a failed persist must not leave a phantom in-memory unread mark"
        );
    }

    /// Lag recovery marks a missed actual terminal, not an already observed turn or a terminal row.
    #[tokio::test]
    #[serial_test::serial]
    async fn recover_structured_unread_after_lag_marks_only_a_missed_turn_end() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                crate::session::set_unread_enabled(true);
                let mut missed =
                    test_support::managed_control_session(scope, "lag-missed", "claude", None)
                        .await;
                let missed_id = missed.id().to_owned();
                let request = missed.start_prompt("actual missed terminal").await;
                missed.finish_prompt(&request, None).await;
                let mut already =
                    test_support::managed_control_session(scope, "lag-observed", "claude", None)
                        .await;
                let already_id = already.id().to_owned();
                let request = already.start_prompt("already observed terminal").await;
                already.finish_prompt(&request, None).await;
                let state = missed.state.clone();
                let mut terminal = Instance::new("tmux-row", "/tmp/tmux");
                terminal.source_profile = "test".into();
                terminal.status = Status::Running;
                let terminal_id = terminal.id.clone();
                let persisted = terminal.clone();
                tokio::task::spawn_blocking(move || {
                    crate::session::Storage::open_reference("test")
                        .unwrap()
                        .update(|rows, _| {
                            rows.push(persisted);
                            Ok(())
                        })
                })
                .await
                .unwrap()
                .unwrap();
                {
                    let mut rows = state.instances.write().await;
                    rows.iter_mut()
                        .find(|row| row.id == missed_id)
                        .unwrap()
                        .status = Status::Running;
                    rows.iter_mut()
                        .find(|row| row.id == already_id)
                        .unwrap()
                        .status = Status::Idle;
                    rows.push(terminal);
                }
                state.acp_control_cache.forget(&missed_id);
                state.acp_control_cache.forget(&already_id);
                let marked = recover_structured_unread_after_lag(
                    &state.instances,
                    &state.session_service,
                    &state.instance_locks,
                    state.file_watch.clone(),
                    &state.status_tx,
                    &state.retry_starting,
                    &state.boot_seeds,
                )
                .await;
                assert_eq!(
                    marked, 1,
                    "only the actual missed terminal creates an unread edge"
                );
                let rows = state.instances.read().await;
                let missed = rows.iter().find(|row| row.id == missed_id).unwrap();
                assert_eq!(missed.status, Status::Idle);
                assert!(missed.unread);
                assert!(load_profile_row("test", &missed_id).unwrap().unread);
                assert!(!rows.iter().find(|row| row.id == already_id).unwrap().unread);
                let terminal = rows.iter().find(|row| row.id == terminal_id).unwrap();
                assert_eq!(terminal.status, Status::Running);
                assert!(!terminal.unread);
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn current_channel_ready_and_initialize_metadata_do_not_prove_a_finished_turn() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                crate::session::set_unread_enabled(true);
                let live = test_support::managed_control_session(
                    scope,
                    "ready-is-not-terminal",
                    "claude",
                    None,
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                let fold = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(
                    fold.connection_ready,
                    "this is a genuinely qualified current Native source"
                );
                assert_eq!(
                    fold.sidebar_observation_seq, 0,
                    "initialize and readiness are not a turn outcome"
                );
                assert_eq!(
                    folded_sidebar_status(&state.session_service, &id).await,
                    None
                );
                state
                    .instances
                    .write()
                    .await
                    .iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .status = Status::Running;
                seed_acp_statuses(state.clone()).await.await.unwrap();
                let marked = recover_structured_unread_after_lag(
                    &state.instances,
                    &state.session_service,
                    &state.instance_locks,
                    state.file_watch.clone(),
                    &state.status_tx,
                    &state.retry_starting,
                    &state.boot_seeds,
                )
                .await;
                assert_eq!(marked, 0);
                let rows = state.instances.read().await;
                let row = rows.iter().find(|row| row.id == id).unwrap();
                assert_eq!(row.status, Status::Running);
                assert!(!row.unread);
                assert!(!load_profile_row("test", &id).unwrap().unread);
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn qualified_background_task_end_is_sidebar_evidence_without_a_main_turn() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                crate::session::set_unread_enabled(true);
                let mut live = test_support::managed_control_session(
                    scope,
                    "background-only-status",
                    "claude",
                    None,
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                let path = start_projection_resource(&mut live, false).await;
                let started = state.session_service.fold_control_state(&id).await.unwrap();
                assert_eq!(started.native_control_seq, 0, "no main turn was admitted");
                assert!(started.sidebar_observation_seq > 0);
                assert_eq!(started.sidebar_status(), Status::Running);
                let mut unmatched = started.clone();
                unmatched
                    .apply_scoped_event(
                        started.last_seq + 1,
                        &Event::BackgroundTaskFinished {
                            task_id: "projection-task".into(),
                            status: None,
                            exit_code: None,
                            ended_at: None,
                        },
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
                assert_eq!(
                    unmatched.sidebar_observation_seq, started.sidebar_observation_seq,
                    "an unqualified end cannot become evidence for the actual allocation"
                );
                assert_eq!(unmatched.sidebar_status(), Status::Running);
                state
                    .instances
                    .write()
                    .await
                    .iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .status = Status::Running;
                finish_projection_resource(&mut live, &path, false).await;
                let ended = state.session_service.fold_control_state(&id).await.unwrap();
                assert_eq!(ended.native_control_seq, 0);
                assert!(ended.sidebar_observation_seq > started.sidebar_observation_seq);
                assert_eq!(ended.sidebar_status(), Status::Idle);
                let marked = recover_structured_unread_after_lag(
                    &state.instances,
                    &state.session_service,
                    &state.instance_locks,
                    state.file_watch.clone(),
                    &state.status_tx,
                    &state.retry_starting,
                    &state.boot_seeds,
                )
                .await;
                assert_eq!(marked, 1, "the exact allocated task really finished");
                assert!(load_profile_row("test", &id).unwrap().unread);
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn historical_lifecycle_events_cannot_repaint_status_or_mark_a_turn_unread() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::set_unread_enabled(true);
        let mut row = Instance::new("history-only status", "/tmp/history-only");
        row.runtime = crate::session::View::Structured;
        row.source_profile = "history-only-status".into();
        row.status = Status::Running;
        let id = row.id.clone();
        seed_profile_store(&row.source_profile, vec![row.clone()]);
        let state = test_support::build_test_app_state(vec![row]);
        for (index, event) in [
            crate::acp::state::test_support::prompt("retained prompt"),
            Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            },
            Event::AgentStartupError {
                message: "retained failure".into(),
                native_subject: None,
                cause: None,
                scheduled_wake: false,
            },
            Event::AcpSessionAssigned {
                acp_session_id: "retained identity".into(),
                connection_ready: true,
                native_subject: None,
            },
            Event::BackgroundTaskStarted {
                task_id: "historical-task".into(),
                tool_call_id: None,
                description: Some("retained task".into()),
                workflow: None,
                started_at: None,
            },
        ]
        .iter()
        .enumerate()
        {
            state
                .acp_event_store
                .record(
                    &id,
                    index as u64 + 1,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        assert_eq!(
            folded_sidebar_status(&state.session_service, &id).await,
            None
        );
        seed_acp_statuses(state.clone()).await.await.unwrap();
        let marked = recover_structured_unread_after_lag(
            &state.instances,
            &state.session_service,
            &state.instance_locks,
            state.file_watch.clone(),
            &state.status_tx,
            &state.retry_starting,
            &state.boot_seeds,
        )
        .await;
        assert_eq!(
            marked, 0,
            "history is not evidence that the current turn completed"
        );
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.status, Status::Running);
        assert!(!row.unread);
        assert!(!load_profile_row("history-only-status", &id).unwrap().unread);
    }

    async fn observed_frame(
        publications: &mut broadcast::Receiver<AcpBroadcastFrame>,
        id: &str,
        matches: impl Fn(&Event) -> bool,
    ) -> AcpBroadcastFrame {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let frame = publications.recv().await.unwrap();
                if frame.session_id == id && matches(&frame.event) {
                    return frame;
                }
            }
        })
        .await
        .expect("actual source publication arrives")
    }

    async fn start_projection_resource(
        live: &mut crate::server::test_support::ManagedControlSession,
        agent: bool,
    ) -> std::path::PathBuf {
        let workdir = live
            .state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == live.id())
            .unwrap()
            .project_path
            .clone();
        let project = if agent {
            std::path::PathBuf::from(&workdir)
        } else {
            let actual = live.client.actual();
            let home = actual
                .native_store
                .as_ref()
                .filter(|store| store.agent == "claude" && store.filesystem == "host")
                .and_then(|store| store.stores.first())
                .expect("the actual Claude Bash original declares its native store");
            home.join("projects")
                .join(crate::session::capture::encode_claude_project_path(
                    &workdir,
                ))
        };
        std::fs::create_dir_all(&project).unwrap();
        let transcript = if agent {
            project.join("projection-agent.jsonl")
        } else {
            project.join(format!("{}.jsonl", live.sid))
        };
        std::fs::write(&transcript, "").unwrap();
        let response = if agent {
            serde_json::json!({"toolName":"Agent","toolResponse":{
                "agentId":"projection-agent","description":"keep working",
                "prompt":"continue","resolvedModel":"test-model",
                "outputFile":transcript,"status":"async_launched"
            }})
        } else {
            serde_json::json!({"toolName":"Bash","toolResponse":{"backgroundTaskId":"projection-task"}})
        };
        live.native
            .send(serde_json::json!({
                "jsonrpc":"2.0","method":"session/update","params":{"sessionId":live.sid,
                    "update":{"sessionUpdate":"tool_call_update","toolCallId":"projection-tool",
                        "_meta":{"claudeCode":response}}}
            }))
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = live.client.next_event().await.unwrap();
                if matches!(event, Event::BackgroundAgentLaunched { .. }) && agent
                    || matches!(event, Event::BackgroundTaskStarted { .. }) && !agent
                {
                    break;
                }
            }
        })
        .await
        .expect("actual Native resource starts");
        let history = live
            .state
            .acp_event_store
            .replay_from(live.id(), 0)
            .unwrap();
        let launch = history
            .iter()
            .find(|stored| {
                matches!(stored.event.as_ref(), Event::BackgroundAgentLaunched { .. }) && agent
                    || matches!(stored.event.as_ref(), Event::BackgroundTaskStarted { .. })
                        && !agent
            })
            .unwrap();
        assert!(
            launch.metadata.resource_witness.is_some(),
            "actual first-I/O resource custody"
        );
        transcript
    }

    async fn finish_projection_resource(
        live: &mut crate::server::test_support::ManagedControlSession,
        path: &std::path::Path,
        agent: bool,
    ) {
        let line = if agent {
            serde_json::json!({"type":"assistant","message":{"stop_reason":"end_turn",
                "content":[{"type":"text","text":"done"}]}})
        } else {
            serde_json::json!({"type":"user","message":{"content":
                "<task-notification>\n<task-id>projection-task</task-id>\n<tool-use-id>projection-tool</tool-use-id>\n<status>completed</status>\n</task-notification>"}})
        };
        std::fs::write(path, format!("{line}\n")).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = live.client.next_event().await.unwrap();
                if matches!(event, Event::BackgroundAgentCompleted { .. }) && agent
                    || matches!(event, Event::BackgroundTaskFinished { .. }) && !agent
                {
                    break;
                }
            }
        })
        .await
        .expect("actual resource transcript completes");
    }

    #[tokio::test]
    async fn acp_event_listener_tracks_only_actual_current_load_session_capability() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let state = scope.state.clone();
                let listener = start_managed_listener(scope, &state).await;
                let live = crate::server::test_support::managed_control_session(
                    scope,
                    "listener-capability",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let row = await_row(
                    &state,
                    &id,
                    |row| row.acp_load_session_capable == Some(true),
                    "actual initialize capability reaches the row",
                )
                .await;
                assert_eq!(row.acp_load_session_capable, Some(true));
                let before = state.acp_event_store.highest_seq(&id).unwrap();
                let history = crate::acp::Event::PromptCapabilities {
                    image: false,
                    audio: false,
                    embedded_context: false,
                    load_session: Some(false),
                    steering: false,
                };
                let metadata = crate::acp::event_sender::EventMetadata::history();
                state
                    .acp_event_store
                    .record(&id, before + 1, &history, &metadata)
                    .unwrap();
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame::from_qualified(
                        id.clone(),
                        before + 1,
                        Arc::new(history),
                        &metadata,
                        Some(live.client.lease.epoch()),
                        None,
                        None,
                    ))
                    .unwrap();
                state
                    .acp_supervisor
                    .hydrate_seqs(state.acp_event_store.all_session_seqs().unwrap());
                let request_count = live.native.requests().len();
                tokio::task::yield_now().await;
                assert_eq!(
                    state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .acp_load_session_capable,
                    Some(true)
                );
                assert_eq!(live.native.requests().len(), request_count);
                listener.abort();
                _ = listener.await;
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_retired_workers_assigned_id_does_not_wake_a_committed_stop() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let mut publications = scope.state.acp_events_tx.subscribe();
                let live = test_support::managed_control_session(
                    scope,
                    "listener-retired-identity",
                    "claude",
                    None,
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                await_row(
                    &state,
                    &id,
                    Instance::launch_is_finalized,
                    "the actual original launch finalizes before Stop",
                )
                .await;
                let frame = observed_frame(&mut publications, &id, |event| {
                    matches!(
                        event,
                        Event::AcpSessionAssigned {
                            connection_ready: true,
                            ..
                        }
                    )
                })
                .await;
                assert_ne!(
                    frame.scope,
                    crate::acp::protocol::AcpEventScope::HistoryOnly
                );
                assert_eq!(frame.worker_generation, Some(live.client.lease.epoch()));
                let gate = pause_assignment_listener_for_test(&id, frame.seq);
                let listener = start_managed_listener(scope, &state).await;
                state.acp_events_tx.send(frame).unwrap();
                let timeout = std::time::Duration::from_secs(5);
                tokio::time::timeout(timeout, gate.arrived)
                    .await
                    .unwrap()
                    .unwrap();
                let namespace = state.profile_namespace.read().await;
                let submission = state.session_service.prompt_submission(&id).await;
                let instance = state.instance_lock(&id).await;
                let mutation = instance.lock().await;
                crate::server::api::sessions::stop_structured_with_commit(
                    &state,
                    "test".into(),
                    &id,
                    crate::server::api::sessions::StructuredStopTarget::Session {
                        turn: None,
                        highest_seq: None,
                    },
                    None,
                )
                .await
                .unwrap_or_else(|response| panic!("Stop failed: {}", response.status()));
                let stopped = load_profile_row("test", &id).unwrap();
                assert_eq!(stopped.status, Status::Stopped);
                assert!(state.acp_supervisor.current_lease(&id).is_none());
                drop(mutation);
                drop(submission);
                drop(namespace);
                gate.release.send(()).unwrap();
                tokio::time::timeout(timeout, gate.applied)
                    .await
                    .unwrap()
                    .unwrap();
                listener.abort();
                _ = listener.await;
                let memory = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .clone();
                let disk = load_profile_row("test", &id).unwrap();
                for row in [&memory, &disk] {
                    assert_eq!(row.status, Status::Stopped);
                    assert_eq!(row.idle_dormant_since, stopped.idle_dormant_since);
                    assert_eq!(row.acp_session_id, stopped.acp_session_id);
                    assert_eq!(row.lifecycle_generation, stopped.lifecycle_generation);
                    assert!(stopped.conversation_state().matches(row));
                }
            })
        })
        .await;
    }
    /// The real original terminal durably marks unread and mirrors it into daemon memory.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_marks_a_finished_turn_unread_on_disk_and_in_memory() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                crate::session::set_unread_enabled(true);
                let mut live = test_support::managed_control_session(
                    scope,
                    "listener-turn-end",
                    "claude",
                    None,
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                let listener = start_managed_listener(scope, &state).await;
                let request = live.start_prompt("finish this turn").await;
                await_row(
                    &state,
                    &id,
                    |row| row.status == Status::Running,
                    "actual prompt opens the turn",
                )
                .await;
                live.finish_prompt(&request, None).await;
                let row = await_row(
                    &state,
                    &id,
                    |row| row.unread,
                    "durable unread mark reaches memory",
                )
                .await;
                assert_eq!(row.status, Status::Idle);
                assert!(load_profile_row("test", &id).unwrap().unread);
                listener.abort();
                if let Err(error) = listener.await {
                    assert!(error.is_cancelled(), "listener failed: {error}");
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn legacy_native_idle_work_is_visible_and_blocks_provider_switch() {
        use crate::acp::protocol::{AcpEventScope, AcpPromptObservation, SwitchProviderRequest};
        use crate::server::managed::with_managed;
        use axum::{
            extract::{Path, State},
            response::IntoResponse,
            Json,
        };

        with_managed(|scope| {
            Box::pin(async move {
                let mut live = test_support::managed_control_session_without_autonomous(
                    scope, "legacy-idle",
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                let mut publications = state.acp_events_tx.subscribe();
                let listener = start_managed_listener(scope, &state).await;
                let emit_text = |text| {
                    serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk",
                            "content":{"type":"text","text":text}}
                    }})
                };
                let written = emit_text("written reply");
                live.native.send(emit_text("monitor response")).await;
                let idle_started = observed_frame(&mut publications, &id, |event| {
                    matches!(event, Event::TurnStarted { .. })
                })
                .await;
                assert_eq!(idle_started.scope, AcpEventScope::SessionCurrent);
                assert_eq!(idle_started.prompt_observation, Some(AcpPromptObservation::NoWrittenPrompt));
                let output = observed_frame(&mut publications, &id, |event| {
                    matches!(event, Event::AgentMessageChunk { text, .. } if text == "monitor response")
                })
                .await;
                assert_eq!(output.scope, AcpEventScope::HistoryOnly, "content remains transcript-only");
                await_row(&state, &id, |row| row.status == Status::Running, "live agent-initiated work")
                    .await;
                let running = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(running.turn_active && !running.native_autonomous_active);

                let response = crate::server::api::switch_acp_provider(
                    State(state.clone()),
                    Path(id.clone()),
                    Ok(Json(SwitchProviderRequest { provider: "vertex".into() })),
                )
                .await
                .into_response();
                assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "turn_active");
                assert!(state.acp_supervisor.is_running(&id).await);

                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{"sessionUpdate":"usage_update",
                        "used":10,"size":1000,"cost":{"amount":0,"currency":"USD"}}
                }})).await;
                let stopped = observed_frame(&mut publications, &id, |event| {
                    matches!(event, Event::Stopped { reason, .. } if reason == "agent_idle")
                })
                .await;
                assert_eq!(stopped.scope, AcpEventScope::SessionCurrent);
                await_row(&state, &id, |row| row.status == Status::Idle, "idle accounting settles autonomous work")
                    .await;
                let mut idle = state.session_service.fold_control_state(&id).await.unwrap();
                assert!(!idle.turn_active);
                let mut retained = state.acp_event_store
                    .replay_through(&id, idle_started.seq - 1, idle_started.seq)
                    .unwrap()
                    .pop()
                    .unwrap();
                // Retirement or replay can keep the physical witness and
                // transcript while stripping current authority.
                retained.metadata.make_historical();
                idle.apply_scoped_event(idle.last_seq + 1, &retained.event, &retained.metadata)
                    .unwrap();
                assert!(!idle.turn_active);
                assert_eq!(idle.sidebar_status(), Status::Idle);

                let prompt = live.start_prompt("go").await;
                live.native.send(written).await;
                let written_output = observed_frame(&mut publications, &id, |event| {
                    matches!(event, Event::AgentMessageChunk { text, .. } if text == "written reply")
                })
                .await;
                assert_eq!(written_output.scope, AcpEventScope::HistoryOnly);
                assert!(matches!(
                    written_output.prompt_observation,
                    Some(AcpPromptObservation::Written { .. })
                ));
                live.finish_prompt(&prompt, None).await;
                await_row(&state, &id, |row| row.status == Status::Idle, "written prompt ended")
                    .await;
                assert!(!state.session_service.fold_control_state(&id).await.unwrap().turn_active);
                listener.abort();
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_daemon_startup_error_updates_the_sidebar_and_notifies() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("acp-startup-error", "/tmp/acp");
        inst.runtime = crate::session::View::Structured;
        inst.status = Status::Idle;
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);
        let mut changes = state.status_tx.subscribe();
        let listener = tokio::spawn(acp_event_listener(state.clone()));

        state
            .acp_supervisor
            .publish_launch_error(&id, "scheduled wake failed".into(), None, true);

        let change = tokio::time::timeout(std::time::Duration::from_secs(5), changes.recv())
            .await
            .expect("startup failure notifies")
            .expect("status listener remains connected");
        assert_eq!(change.new, Status::Error);
        assert_eq!(state.instances.read().await[0].status, Status::Error);
        let control = state.session_service.fold_control_state(&id).await.unwrap();
        assert!(!control.connection_ready);
        assert!(!control.turn_active);
        listener.abort();
    }

    /// Replay-only diagnostics cannot overwrite current runtime status.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_ignores_a_historical_startup_error_outside_the_log() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("acp-unpersisted", "/tmp/acp");
        inst.runtime = crate::session::View::Structured;
        inst.status = Status::Idle;
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);
        let listener = tokio::spawn(acp_event_listener(state.clone()));
        let event = Arc::new(Event::auth_required("retained startup diagnostic"));
        let gate = assignment_listener_gate_for_test(&id, Some(8));
        for (seq, event) in [
            (7, event),
            (
                8,
                Arc::new(Event::AcpSessionAssigned {
                    acp_session_id: "history-only".into(),
                    connection_ready: false,
                    native_subject: None,
                }),
            ),
        ] {
            state
                .acp_events_tx
                .send(AcpBroadcastFrame::from_qualified(
                    id.clone(),
                    seq,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        }
        gate.arrived.await.unwrap();
        assert_eq!(state.instances.read().await[0].status, Status::Idle);
        gate.release.send(()).unwrap();
        gate.applied.await.unwrap();
        assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), 0);
        let control = state.session_service.fold_control_state(&id).await.unwrap();
        assert!(!control.sign_in_required);
        listener.abort();
        _ = listener.await;
    }

    #[test]
    fn qualified_sign_in_loss_survives_stop_and_waits_for_current_channel_ready() {
        use crate::acp::state::{
            AcpConnectionCause, AcpConnectionPhase, AcpConnectionSource,
            AcpConnectionUnavailability, AcpState, NativeEventSubject, NativeSubjectEvent,
            StartupCause,
        };

        // This fixture represents events after the publisher has checked the owner.
        // The managed channel recovery tests exercise that check with the real actor.
        let current = replay_fixture_metadata();
        let origin = current.native_origin.unwrap();
        let unavailable = AcpConnectionUnavailability {
            source: AcpConnectionSource::Native,
            cause: AcpConnectionCause::StdoutEof,
            phase: AcpConnectionPhase::Established,
        };
        let lost = Event::AgentStartupError {
            message: "Authentication required".into(),
            cause: Some(StartupCause::AuthRequired),
            scheduled_wake: false,
            native_subject: Some(NativeEventSubject {
                context: origin.context,
                owner: origin.owner,
                kind: NativeSubjectEvent::ChannelUnavailable(unavailable),
            }),
        };
        let stopped = crate::acp::state::test_support::stopped("user_stopped");
        let ready = Event::AcpSessionAssigned {
            acp_session_id: "same-conversation".into(),
            connection_ready: true,
            native_subject: Some(NativeEventSubject {
                context: origin.context,
                owner: origin.owner,
                kind: NativeSubjectEvent::ChannelReady,
            }),
        };
        let mut fold = AcpState::default();
        fold.apply_scoped_event(
            1,
            &lost,
            &EventMetadata {
                availability_denial: true,
                ..current.clone()
            },
        )
        .unwrap();
        fold.apply_scoped_event(2, &stopped, &EventMetadata::host(&stopped))
            .unwrap();
        fold.apply_scoped_event(3, &ready, &EventMetadata::history())
            .unwrap();
        assert_eq!(fold.sidebar_status(), Status::Error);
        assert!(fold.sign_in_required);
        assert_eq!(fold.connection_unavailable, Some(unavailable));
        assert!(!fold.turn_active);

        fold.apply_scoped_event(4, &ready, &current).unwrap();
        assert_eq!(fold.sidebar_status(), Status::Idle);
        assert!(!fold.sign_in_required);
        assert!(fold.connection_unavailable.is_none());
        assert!(!fold.turn_active);
    }

    /// #5671: a Retry's `Starting` ignores the retired worker's trailing frames and moves on the
    /// new worker's first one. The trailing frame is sent first, so the new one's change proves
    /// it was handled.
    #[tokio::test]
    async fn acp_event_listener_holds_a_retry_starting_against_the_retired_worker() {
        use crate::acp::Event;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let fresh_turn_end = Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        // (new worker's first frame, the status it settles the row on)
        let cases = [
            (fresh_turn_end, Status::Idle),
            (Event::startup_error("adapter exited"), Status::Error),
        ];
        for (fresh, want) in cases {
            let mut inst = Instance::new("acp-5671", "/tmp/acp");
            inst.runtime = crate::session::View::Structured;
            inst.status = Status::Error;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.hydrate_seqs([(id.clone(), 5)]);
            let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .expect("an Error row starts");
            guard.disarm();
            let mut changes = state.status_tx.subscribe();

            // Startup can publish before the listener task is first polled (#6718).
            let listener = acp_event_listener(state.clone());
            let frame =
                |seq, event, sidebar_status| retry_status_frame(&id, seq, event, sidebar_status);
            let retired = Event::Stopped {
                reason: "user_stopped".into(),
                initiator: None,
            };
            for frame in [
                frame(5, retired, Some(Status::Stopped)),
                frame(6, fresh, (want != Status::Error).then_some(want)),
            ] {
                state
                    .acp_events_tx
                    .send(frame)
                    .expect("listener is subscribed");
            }

            let listener = tokio::spawn(listener);
            let change = tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
                .await
                .expect("the new worker's frame moves the row")
                .expect("status channel open");
            listener.abort();
            _ = listener.await;
            assert_eq!(
                (change.old, change.new),
                (Status::Starting, want),
                "{want:?}"
            );
            assert!(changes.try_recv().is_err(), "{want:?}: one change only");
            assert!(state.retry_starting.lock().unwrap().is_empty(), "{want:?}");
        }
    }

    fn retry_status_frame(
        id: &str,
        seq: u64,
        event: Event,
        sidebar_status: Option<Status>,
    ) -> AcpBroadcastFrame {
        use crate::acp::event_sender::{EventMetadata, EventScope};
        AcpBroadcastFrame::from_qualified(
            id.to_owned(),
            seq,
            Arc::new(event),
            &EventMetadata {
                scope: EventScope::SessionCurrent,
                ..EventMetadata::history()
            },
            None,
            None,
            sidebar_status,
        )
    }

    /// #5921: lag recovery re-arms Error push once for a fresh owned failure after rollback.
    #[tokio::test]
    #[serial_test::serial]
    async fn lag_recovery_reports_a_retry_failure_after_its_rollback() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = test_support::managed_control_session(
                    scope,
                    "retry-rollback-lag",
                    "claude",
                    None,
                )
                .await;
                let state = live.state.clone();
                let id = live.id().to_owned();
                let old = live.start_prompt("before Retry").await;
                live.finish_prompt(&old, None).await;
                state.instances.write().await[0].status = Status::Error;
                let mut changes = state.status_tx.subscribe();
                drop(
                    RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                        .await
                        .expect("an Error row starts"),
                );
                drained(&state).await;
                let recover = || {
                    recover_structured_unread_after_lag(
                        &state.instances,
                        &state.session_service,
                        &state.instance_locks,
                        state.file_watch.clone(),
                        &state.status_tx,
                        &state.retry_starting,
                        &state.boot_seeds,
                    )
                };
                recover().await;
                assert_eq!(state.instances.read().await[0].status, Status::Error);
                assert!(state.retry_starting.lock().unwrap()[&id].is_rolled_back());

                let request = live.start_prompt("after Retry").await;
                live.finish_prompt(&request, Some("internal_error")).await;
                recover().await;
                recover().await;
                assert_eq!(state.instances.read().await[0].status, Status::Error);
                assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                let seen = std::iter::from_fn(|| changes.try_recv().ok());
                assert_eq!(crate::server::push::errors_pushed(seen), 1);
            })
        })
        .await;
    }

    /// Joins the Retry rollbacks this test released, with a deadline.
    async fn drained(state: &Arc<AppState>) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.runtime.work.drain(),
        )
        .await
        .expect("the released rollback finishes");
    }

    /// A quiet rollback can carry the resumed origin through preparation or
    /// admission, but only for its same row and unchanged allocation frontier.
    #[tokio::test]
    #[serial_test::serial]
    async fn refused_preparation_origin_is_fenced_to_the_same_resumed_row() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        for phase in [
            "preparing",
            "admitted",
            "begin",
            "takeover",
            "admitted-takeover",
        ] {
            for case in ["same", "generation", "frame", "dormant", "forgotten"] {
                let mut inst = stopped_structured_instance();
                inst.status = Status::Idle;
                let id = inst.id.clone();
                let state = test_support::build_test_app_state(vec![inst]);
                let guard = if phase == "begin" {
                    RetryStartingGuard::begin(&state, &id, RetryOrigin::ResumedStop, NO_LAUNCH)
                        .await
                        .expect("resumed stop enters admitted launch")
                } else {
                    let mut guard =
                        RetryStartingGuard::prepare(&state, &id, RetryOrigin::ResumedStop)
                            .await
                            .expect("resumed stop enters preparation");
                    if phase == "admitted" {
                        guard.admit(NO_LAUNCH).await;
                    }
                    if phase.ends_with("takeover") {
                        let old = state.retry_starting.lock().unwrap()[&id].attempt;
                        let takeover = if phase == "admitted-takeover" {
                            RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                                .await
                        } else {
                            RetryStartingGuard::prepare(&state, &id, RetryOrigin::Error).await
                        }
                        .expect("same resumed row's newer attempt takes over");
                        let current = state.retry_starting.lock().unwrap()[&id].attempt;
                        assert_ne!(old, current);
                        drop(guard);
                        drained(&state).await;
                        assert_eq!(state.instances.read().await[0].status, Status::Starting);
                        assert_eq!(state.retry_starting.lock().unwrap()[&id].attempt, current);
                        takeover
                    } else {
                        guard
                    }
                };
                drop(guard);
                drained(&state).await;
                assert_eq!(state.instances.read().await[0].status, Status::Idle);
                let watermark = {
                    let owners = state.retry_starting.lock().unwrap();
                    let owner = &owners[&id];
                    assert_eq!(owner.origin, RetryOrigin::ResumedStop);
                    assert!(owner.rolled_back && owner.restored_idle, "{phase}/{case}");
                    assert_eq!(
                        owner.epoch.is_some(),
                        matches!(phase, "admitted" | "begin" | "admitted-takeover"),
                        "{phase}/{case}"
                    );
                    owner.watermark
                };
                match case {
                    "generation" => state.instances.write().await[0].lifecycle_generation += 1,
                    // Exercise the real allocation frontier independently of a
                    // listener: the new event has not projected into the row.
                    "frame" => state.acp_supervisor.observe_stored_seq(&id, watermark + 1),
                    "dormant" => state.instances.write().await[0].mark_idle_dormant(),
                    "forgotten" => {
                        state.retry_starting.lock().unwrap().remove(&id);
                    }
                    _ => {}
                }
                let next = RetryStartingGuard::prepare(&state, &id, RetryOrigin::Error).await;
                let recovered = case == "same";
                assert_eq!(next.is_some(), recovered, "{phase}/{case}");
                assert_eq!(
                    state.instances.read().await[0].status,
                    if recovered {
                        Status::Starting
                    } else {
                        Status::Idle
                    },
                    "{phase}/{case}"
                );
                if recovered {
                    let owners = state.retry_starting.lock().unwrap();
                    assert_eq!(owners[&id].origin, RetryOrigin::ResumedStop);
                    assert!(owners[&id].epoch.is_none());
                }
                drop(next);
                drained(&state).await;
            }
        }
    }

    /// Settlement never appends an admitted failure; a refusal restores the prior status.
    #[tokio::test]
    #[serial_test::serial]
    async fn retry_guard_settles_final_failures_without_publishing_and_rolls_back_refusals() {
        use crate::acp::{acp_client::AcpError, supervisor::SupervisorError};
        use crate::process::worker_registry::ControlAdmissionRefusal;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        for (case, error) in [
            (
                "spawn-failed",
                SupervisorError::Acp(AcpError::Spawn("boom".into())),
            ),
            ("agent-exited", SupervisorError::Acp(AcpError::AgentExited)),
            (
                "invalid-agent-command",
                SupervisorError::InvalidAgentCommand("bad".into()),
            ),
            ("cancelled", SupervisorError::SpawnCancelled("s".into())),
            (
                "already-running",
                SupervisorError::AlreadyRunning("s".into()),
            ),
            (
                "blocked-archived",
                // A peer archived the row after the handler's check.
                SupervisorError::Blocked(crate::session::StartBlocked::Archived),
            ),
            (
                "unknown-agent",
                SupervisorError::UnknownAgent("nope".into()),
            ),
            ("session-gone", SupervisorError::SessionGone("s".into())),
            (
                "capacity-full",
                SupervisorError::CapacityFull {
                    current: 1,
                    limit: 1,
                },
            ),
            // The supervisor already parked it: Stopped{rate_limited} follows from its frames.
            (
                "rate-limited",
                SupervisorError::Acp(AcpError::RateLimited(Box::new(
                    crate::acp::state::RateLimitInfo {
                        status: "limited".into(),
                        resets_at: None,
                        kind: "usage".into(),
                    },
                ))),
            ),
            ("registry-busy", SupervisorError::RegistryBusy),
            (
                "acp-registry-busy",
                SupervisorError::Acp(AcpError::RegistryBusy),
            ),
            (
                "retained-runtime-unavailable",
                SupervisorError::Acp(AcpError::RetainedRuntimeUnavailable(Box::new(
                    ControlAdmissionRefusal::unconfirmed(None),
                ))),
            ),
            (
                "stop-superseded",
                SupervisorError::StopSuperseded("s".into()),
            ),
            // As with other final failures, the supervisor's event settles the row.
            (
                "incompatible",
                SupervisorError::Acp(AcpError::IncompatibleAgent(Box::new(
                    crate::acp::acp_client::IncompatibleAgentError {
                        detail: crate::acp::state::StartupErrorDetail::InvalidProxyHello {
                            reason: "no hello".into(),
                        },
                        message: "incompatible".into(),
                    },
                ))),
            ),
        ] {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Idle;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            let mut changes = state.status_tx.subscribe();
            let mut guard =
                RetryStartingGuard::begin(&state, &id, RetryOrigin::ResumedStop, NO_LAUNCH)
                    .await
                    .expect("a resumed stop starts");
            if error.is_final_resumed_retry_failure() {
                guard.launch_failure = Some(RetryStartupPublication::NotReported);
            }
            drop(guard);
            drained(&state).await;
            let mut rolled_back = false;
            while let Ok(change) = changes.try_recv() {
                rolled_back |= change.new == Status::Idle && change.restores_prior;
            }
            let published = state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .into_iter()
                .filter(|stored| {
                    matches!(
                        stored.event.as_ref(),
                        crate::acp::Event::AgentStartupError { .. }
                    )
                })
                .count();
            let final_failure = matches!(
                case,
                "spawn-failed" | "agent-exited" | "invalid-agent-command" | "incompatible"
            );
            let (status, rollback) = if final_failure {
                (Status::Error, false)
            } else {
                (Status::Idle, true)
            };
            assert_eq!(published, 0, "{case}: only the supervisor can publish");
            assert_eq!(state.instances.read().await[0].status, status, "{case}");
            assert_eq!(rolled_back, rollback, "{case}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_is_rejected_after_queue_gate() {
        assert_resumed_retry_startup_publication("queue").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_is_rejected_after_writer_accepted_gate() {
        assert_resumed_retry_startup_publication("accepted").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_cannot_change_replacement_through_delayed_listener() {
        assert_resumed_retry_startup_publication("delayed-listener").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_still_reports_current_row_failure() {
        assert_resumed_retry_startup_publication("same-row").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_settles_after_later_conversation_summary() {
        assert_resumed_retry_startup_publication("summary").await;
        assert_resumed_retry_startup_publication("summary-replacement").await;
    }

    #[test]
    fn only_unkeyed_host_notices_are_neutral_notices_after_retry_failure() {
        let notice = |key| Event::SessionNotice {
            key,
            severity: "error".into(),
            title: "MCP servers changed".into(),
            description: None,
        };
        let plain = notice(None);
        let host = EventMetadata::host(&plain);
        assert!(neutral_after_retry_failure(&plain, &host));
        assert!(!neutral_after_retry_failure(
            &plain,
            &EventMetadata::history()
        ));
        let quota = notice(Some(
            crate::acp::event_store::LEGACY_REPLAY_SKIPPED_NOTICE.into(),
        ));
        assert!(!neutral_after_retry_failure(&quota, &host));
        assert!(!neutral_after_retry_failure(&Event::ThinkingStarted, &host));
    }

    #[test]
    fn retry_replay_rejects_duplicate_evidence_at_a_sequence() {
        let event = Arc::new(Event::SessionNotice {
            key: None,
            severity: "info".into(),
            title: "notice".into(),
            description: None,
        });
        let stored = crate::acp::event_store::StoredEvent {
            seq: 2,
            metadata: EventMetadata::host(&event),
            event,
        };
        assert!(!retry_failure_tail_is_neutral(
            1,
            2,
            vec![stored.clone(), stored.clone()],
            vec![],
        ));
        assert!(!retry_failure_tail_is_neutral(1, 2, vec![stored], vec![2]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_restores_only_acknowledged_incompatible_detail() {
        for case in [
            "incompatible",
            "incompatible-detail-failed",
            "incompatible-replacement",
        ] {
            assert_resumed_retry_startup_publication(case).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_settles_acknowledged_detail_after_both_primary_writes_fail() {
        assert_resumed_retry_startup_publication("incompatible-primary-failed").await;
        assert_resumed_retry_startup_publication("incompatible-primary-failed-replacement").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_after_a_rejected_predecessor_summary() {
        assert_resumed_retry_startup_publication("pre-report-summary-failed").await;
        assert_resumed_retry_startup_publication("pre-report-summary-failed-replacement").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_preserves_replay_after_late_neutral_write_failures() {
        for case in [
            "incompatible-notice-failed",
            "incompatible-summary-failed",
            "incompatible-handoff-failed",
            "incompatible-unknown-gap",
            "incompatible-keyed-notice",
        ] {
            assert_resumed_retry_startup_publication(case).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_detail_cannot_be_overtaken_by_a_handoff() {
        assert_resumed_retry_startup_publication("incompatible-handoff-queue").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_settles_after_later_session_notice() {
        assert_resumed_retry_startup_publication("notice").await;
        assert_resumed_retry_startup_publication("notice-replacement").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_cannot_be_cancelled_by_a_notice() {
        assert_resumed_retry_startup_publication("notice-accepted").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_cannot_be_overtaken_by_an_unqueued_notice() {
        assert_resumed_retry_startup_publication("notice-queue").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_cannot_be_overtaken_by_a_summary() {
        assert_resumed_retry_startup_publication("summary-queue").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn resumed_retry_startup_settles_before_an_unqueued_notice_allocates() {
        assert_resumed_retry_startup_publication("notice-reserved").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn admitted_retry_startup_follows_a_profile_move_before_receipt() {
        assert_resumed_retry_startup_publication("profile-move").await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ErrorRetryAdoption {
        ReplaceBeforeCommit,
        ReplaceAfterCommit,
        ConfirmedMove,
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn error_retry_startup_is_rejected_after_canonical_replacement_before_commit() {
        assert_error_retry_startup_adoption(ErrorRetryAdoption::ReplaceBeforeCommit).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn error_retry_startup_cannot_settle_canonical_replacement_after_commit() {
        assert_error_retry_startup_adoption(ErrorRetryAdoption::ReplaceAfterCommit).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn error_retry_startup_settles_in_confirmed_destination_profile() {
        assert_error_retry_startup_adoption(ErrorRetryAdoption::ConfirmedMove).await;
    }

    async fn assert_error_retry_startup_adoption(case: ErrorRetryAdoption) {
        use crate::acp::acp_client::AcpError;
        use crate::acp::state::StartupCause;
        use crate::acp::supervisor::{
            test_support::spawn_request, LaunchAdmission, Launcher, SupervisorError,
        };
        use crate::process::worker_registry::ResumeAuthority;
        use crate::server::session_store::NativeSessionStore;
        use retry_test_gate::{BlockingGate, RevertGate};
        use std::time::Duration;

        // The real reservation probes a Unix socket even with no retained worker.
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let deadline = Duration::from_secs(10);
        let moved = case == ErrorRetryAdoption::ConfirmedMove;
        let mut row = stopped_structured_instance();
        row.project_path = temp.path().to_str().unwrap().into();
        row.tool = "codex".into();
        row.acp_session_id = Some("retained-conversation".into());
        row.agent_session_id = row.acp_session_id.clone();
        row.status = Status::Error;
        row.source_profile = if moved { "source" } else { "default" }.into();
        let id = row.id.clone();
        let mut sentinel = stopped_structured_instance();
        sentinel.id = "retry-listener-barrier".into();
        sentinel.source_profile = "default".into();
        sentinel.status = Status::Idle;
        let sentinel_id = sentinel.id.clone();
        const MISSING_CLI: &str = "test Error retry CLI is missing";
        let launcher: Launcher = Arc::new(|_, _| {
            Box::pin(async {
                Err(AcpError::AgentCliMissing {
                    agent: "codex".into(),
                    message: MISSING_CLI.into(),
                })
            })
        });
        let state = test_support::build_test_app_state_with_launcher(
            vec![row.clone(), sentinel.clone()],
            launcher,
        );
        test_support::seed_native_rows_for_test(&state).await;
        let (store, ()) = NativeSessionStore::open_for_launch(state.clone(), &row, ())
            .await
            .expect("open bound source store");
        let mut req = spawn_request(&id);
        req.agent = row.tool.clone();
        req.tool = row.tool.clone();
        req.cwd = temp.path().to_path_buf();
        req.config_path = row.repo_config_path().to_path_buf();
        req.source_profile = Some(row.source_profile.clone());
        req.expected_lifecycle_generation = row.lifecycle_generation;
        req.stored_acp_session_id = row.acp_session_id.clone();
        req.launch_admission = Some(LaunchAdmission {
            store,
            generation: row.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
            native_scope: None,
            establishment: None,
        });
        let reservation = state
            .acp_supervisor
            .reserve_spawn(&id, req.resume_kind(), ResumeAuthority::Explicit)
            .await
            .expect("reserve the Error retry");
        let epoch = reservation.lease().epoch();
        let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, epoch)
            .await
            .expect("Error retry owns Starting");
        let attempt = guard.attempt;
        let initial_seq = state.acp_supervisor.latest_seq(&id);
        let (writer, accepted) = BlockingGate::arm(&format!("{id}#accepted"));
        let (settlement, settling) = RevertGate::arm(&id);
        // Subscribe now but leave the listener unpolled until canonical adoption.
        let listener = acp_event_listener(state.clone());
        let mut raw = state.acp_events_tx.subscribe();
        let mut changes = state.status_tx.subscribe();
        let launch = tokio::spawn(guard.launch(req, reservation));
        tokio::time::timeout(deadline, accepted)
            .await
            .expect("startup report reached the writer before commit")
            .unwrap();
        assert_eq!(state.acp_supervisor.latest_seq(&id), initial_seq);

        let writer = if case == ErrorRetryAdoption::ReplaceAfterCommit {
            writer.release();
            tokio::time::timeout(deadline, settling)
                .await
                .expect("receipt reached settlement")
                .unwrap();
            assert_eq!(
                state.acp_event_store.highest_seq(&id).unwrap(),
                initial_seq + 1
            );
            None
        } else {
            Some(writer)
        };
        assert!(state.acp_control_cache.start_error(&id).is_none());
        let original_generation = row.lifecycle_generation;
        let expected_status = match case {
            ErrorRetryAdoption::ReplaceBeforeCommit => Status::Stopped,
            ErrorRetryAdoption::ReplaceAfterCommit => Status::Starting,
            ErrorRetryAdoption::ConfirmedMove => Status::Error,
        };
        // Unissued launch cleanup rereads the bound source after the writer resumes.
        if moved {
            seed_profile_store("source", Vec::new());
            seed_profile_store("target", vec![row.clone()]);
            crate::server::reload::commit_retry_move_for_test(&state, row).await;
            let rows = state.instances.read().await;
            let destination = rows.iter().find(|row| row.id == id).unwrap();
            assert_eq!(destination.source_profile, "target");
            assert_eq!(destination.status, Status::Starting);
            let owners = state.retry_starting.lock().unwrap();
            let owner = &owners[&id];
            assert!(owner.matches_retry_row(destination));
            assert_eq!(owner.origin, RetryOrigin::Error);
            assert_eq!(owner.attempt, attempt);
            assert_eq!(owner.epoch, Some(epoch));
            assert_eq!(owner.watermark, initial_seq);
        } else {
            row.lifecycle_generation += 1;
            row.status = expected_status;
            seed_profile_store("default", vec![row.clone(), sentinel.clone()]);
            test_support::reload_disk_only_for_test(&state, vec![row, sentinel], Vec::new()).await;
            assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
            let rows = state.instances.read().await;
            assert_eq!(
                rows.iter().find(|row| row.id == id).unwrap().status,
                expected_status
            );
        }
        if let Some(writer) = writer {
            writer.release();
        }
        settlement.release();
        let result = tokio::time::timeout(deadline, launch)
            .await
            .expect("launch returns")
            .expect("launch task");
        assert!(matches!(
            result,
            Err(SupervisorError::Acp(AcpError::AgentCliMissing { agent, message }))
                if agent == "codex" && message == MISSING_CLI
        ));
        drained(&state).await;

        let listener = tokio::spawn(listener);
        // This later event proves the listener consumed the earlier diagnostic, if any.
        state.acp_supervisor.publish_launch_error(
            &sentinel_id,
            "listener barrier".into(),
            None,
            false,
        );
        let error_transitions = tokio::time::timeout(deadline, async {
            let mut errors = 0;
            loop {
                let change = changes.recv().await.unwrap();
                if change.instance_id == id && change.new == Status::Error {
                    errors += 1;
                }
                if change.instance_id == sentinel_id && change.new == Status::Error {
                    break errors;
                }
            }
        })
        .await
        .expect("listener passed the startup diagnostic");
        listener.abort();
        _ = listener.await;
        assert_eq!(error_transitions, usize::from(moved));

        let committed = case != ErrorRetryAdoption::ReplaceBeforeCommit;
        let frontier = initial_seq + u64::from(committed);
        assert_eq!(state.acp_supervisor.latest_seq(&id), frontier);
        assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), frontier);
        let replay = state.acp_event_store.replay_from(&id, initial_seq).unwrap();
        let is_typed = |event: &Event| {
            matches!(
                event,
                Event::AgentStartupError {
                    cause: Some(StartupCause::AgentCliMissing { agent }),
                    message,
                    ..
                } if agent == "codex" && message.contains(MISSING_CLI)
            )
        };
        assert_eq!(replay.len(), usize::from(committed));
        if let Some(stored) = replay.first() {
            assert_eq!(stored.seq, frontier);
            assert!(is_typed(stored.event.as_ref()));
        }
        let mut live =
            std::iter::from_fn(|| raw.try_recv().ok()).filter(|frame| frame.session_id == id);
        if committed {
            let frame = live.next().expect("one live startup diagnostic");
            assert_eq!(frame.seq, frontier);
            assert!(is_typed(frame.event.as_ref()));
        }
        assert!(live.next().is_none());
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.status, expected_status);
        assert_eq!(
            row.lifecycle_generation,
            original_generation + u64::from(!moved)
        );
        assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
        let cache = state.acp_control_cache.start_error(&id);
        if moved {
            assert_eq!(row.source_profile, "target");
            assert!(cache
                .expect("startup receipt reached the cache")
                .message
                .contains(MISSING_CLI));
        } else {
            assert!(
                cache.is_none(),
                "replacement has no stale startup diagnostic"
            );
        }
    }

    /// Retry startup publication is an attempt-owned diagnostic. A replacement
    /// before commit cannot receive the proposed event. After commit, neither a
    /// delayed listener nor a delayed receipt may fail the replacement.
    async fn assert_resumed_retry_startup_publication(case: &str) {
        use crate::acp::acp_client::{AcpError, IncompatibleAgentError};
        use crate::acp::event_store::ControlKnowledge;
        use crate::acp::state::{
            PromptHandoffFailure, PromptHandoffOutcome, StartupCause, StartupErrorDetail,
        };
        use crate::acp::supervisor::{
            test_support::spawn_request, LaunchAdmission, Launcher, SupervisorError,
        };
        use crate::process::worker_registry::ResumeAuthority;
        use crate::server::{peer::ConnectionPeer, session_store::NativeSessionStore};
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use retry_test_gate::{BlockingGate, RevertGate};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::sync::broadcast::error::TryRecvError;
        use tower::ServiceExt;

        // The real ownership probe needs a short control socket path even with a long TMPDIR.
        let temp = tempfile::tempdir_in("/tmp").expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let deadline = Duration::from_secs(10);
        let mut inst = stopped_structured_instance();
        inst.project_path = temp.path().to_str().unwrap().into();
        inst.tool = "codex".into();
        inst.acp_session_id = Some("retained-conversation".into());
        inst.agent_session_id = inst.acp_session_id.clone();
        inst.status = Status::Idle;
        inst.source_profile = if case == "profile-move" {
            "source".into()
        } else {
            "default".into()
        };
        let moving = (case == "profile-move").then(|| inst.clone());
        let id = inst.id.clone();
        let mut sentinel = stopped_structured_instance();
        sentinel.id = "retry-startup-sentinel".into();
        sentinel.source_profile = "default".into();
        sentinel.status = Status::Idle;
        let sentinel_id = sentinel.id.clone();
        assert_ne!(id, sentinel_id);
        const INSTALL_COMMAND: &str = "npm install -g @test/codex-acp";
        const MISSING_CLI: &str = "test codex CLI is missing";
        const NEXT_RETRY_DIAGNOSTIC: &str = "test next Retry launcher: codex CLI is missing";
        let summary_before_report = case.starts_with("pre-report-summary-failed");
        let summary_replacement = case == "pre-report-summary-failed-replacement";
        let late_neutral_failure = matches!(
            case,
            "incompatible-notice-failed"
                | "incompatible-summary-failed"
                | "incompatible-handoff-failed"
        );
        if summary_before_report || late_neutral_failure {
            test_support::select_retained_for_test(&mut inst);
        }
        if late_neutral_failure {
            inst.agent_name = Some("codex".into());
        }
        let incompatible = case.starts_with("incompatible");
        let primary_failed = matches!(
            case,
            "incompatible-primary-failed" | "incompatible-primary-failed-replacement"
        );
        let unknown_tail = matches!(
            case,
            "incompatible-unknown-gap" | "incompatible-keyed-notice"
        );
        let detail = StartupErrorDetail::IncompatibleAgentVersion {
            package_name: "@test/codex-acp".into(),
            installed: "1.0.0".into(),
            required: "2.0.0".into(),
            install_command: INSTALL_COMMAND.into(),
            auto_install: true,
        };
        let diagnostic = if incompatible {
            detail.user_message()
        } else {
            "test Retry preparation diagnostic".into()
        };
        let launches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&launches);
        let launcher_detail = detail.clone();
        let launcher: Launcher = Arc::new(move |config, session| {
            let lease = config
                .launch_lease
                .expect("admitted spawn reaches launcher");
            assert_eq!(lease.session_id(), session.0.as_str());
            assert!(lease
                .admission()
                .is_some_and(|admission| admission.native_scope.is_some()));
            let previous_launches = counted.fetch_add(1, Ordering::SeqCst);
            let error = if late_neutral_failure && previous_launches == 1 {
                AcpError::AgentCliMissing {
                    agent: "codex".into(),
                    message: NEXT_RETRY_DIAGNOSTIC.into(),
                }
            } else if incompatible {
                AcpError::IncompatibleAgent(Box::new(IncompatibleAgentError {
                    detail: launcher_detail.clone(),
                    message: launcher_detail.user_message(),
                }))
            } else if summary_before_report {
                AcpError::AgentCliMissing {
                    agent: "codex".into(),
                    message: MISSING_CLI.into(),
                }
            } else {
                AcpError::Spawn("test Retry preparation diagnostic".into())
            };
            Box::pin(async { Err(error) })
        });
        let state = test_support::build_test_app_state_with_launcher(
            vec![inst.clone(), sentinel],
            launcher,
        );
        test_support::seed_native_rows_for_test(&state).await;
        let assert_quota_clear = |phase| {
            assert!(
                matches!(
                    state.acp_event_store.rate_limit_park(&id).unwrap(),
                    ControlKnowledge::Known(None)
                ),
                "{case}: {phase} quota must be known clear"
            );
        };
        let assert_frontiers = |seq| {
            assert_eq!(
                state.acp_supervisor.latest_seq(&id),
                seq,
                "{case}: live frontier"
            );
            assert_eq!(
                state.acp_event_store.highest_seq(&id).unwrap(),
                seq,
                "{case}: durable frontier"
            );
        };
        if summary_before_report {
            // Establish a nonempty prefix and prove the same producer can write this topic.
            state
                .acp_supervisor
                .publish_conversation_summary(&id, "prior summary".into(), 0);
            assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), 1);
            assert_quota_clear("initial");
        }
        let (store, ()) = NativeSessionStore::open_for_launch(state.clone(), &inst, ())
            .await
            .expect("open bound source store");
        let mut req = spawn_request(&id);
        req.agent = inst.tool.clone();
        req.tool = inst.tool.clone();
        req.cwd = temp.path().to_path_buf();
        req.config_path = inst.repo_config_path().to_path_buf();
        req.source_profile = Some(inst.source_profile.clone());
        req.expected_lifecycle_generation = inst.lifecycle_generation;
        req.stored_acp_session_id = inst.acp_session_id.clone();
        req.launch_admission = Some(LaunchAdmission {
            store,
            generation: inst.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
            native_scope: None,
            establishment: None,
        });
        let reservation = state
            .acp_supervisor
            .reserve_spawn(&id, req.resume_kind(), ResumeAuthority::Explicit)
            .await
            .expect("reserve the resumed launch");
        // Subscribes synchronously. The sentinel's ordinary host failure,
        // sent after the test publication, proves this real listener has
        // consumed the earlier broadcast, even when it updates no row.
        let listener = tokio::spawn(acp_event_listener(state.clone()));
        let mut raw = state.acp_events_tx.subscribe();
        let guard = RetryStartingGuard::begin(
            &state,
            &id,
            RetryOrigin::ResumedStop,
            reservation.lease().epoch(),
        )
        .await
        .expect("resume owns Starting");
        let mut changes = state.status_tx.subscribe();
        let reject_append = |discriminant: &str| {
            state
                .acp_event_store
                .hold_writer()
                .execute_batch(&format!(
                    "CREATE TRIGGER reject_retry_event BEFORE INSERT ON acp_events \
                 WHEN NEW.session_id = '{id}' AND NEW.discriminant = '{discriminant}' \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END"
                ))
                .unwrap();
        };
        if case == "incompatible-detail-failed" {
            reject_append("IncompatibleAgent");
        }
        if primary_failed {
            reject_append("AgentStartupError");
        }
        let initial_seq = state.acp_supervisor.latest_seq(&id);
        // A previous worker's MCP check can finish after the failure was stored.
        let notice_fence = state.acp_supervisor.notice_fence(&id);
        let gate_at = if summary_before_report {
            "fetch"
        } else if matches!(
            case,
            "queue" | "notice-queue" | "summary-queue" | "incompatible-handoff-queue"
        ) {
            "queue"
        } else {
            "accepted"
        };
        let (gate, entered) = BlockingGate::arm(&format!("{id}#{gate_at}"));
        let rollback = primary_failed.then(|| RevertGate::arm(&id));
        let launch = tokio::spawn(guard.launch(req, reservation));
        tokio::time::timeout(deadline, entered)
            .await
            .expect("startup publication reaches its gate")
            .expect("gate open");
        assert_eq!(
            launches.load(Ordering::SeqCst),
            1,
            "{case}: launcher caused the report"
        );
        let mut count_raw = 0;
        let mut late_frontier = None;
        let original_generation = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .lifecycle_generation;

        match case {
            "pre-report-summary-failed" | "pre-report-summary-failed-replacement" => {
                // The launch has not returned: #fetch is before retry_history and before
                // the primary is submitted. Tail replay cannot fix this predecessor.
                assert_eq!(initial_seq, 1);
                assert_eq!(state.acp_supervisor.latest_seq(&id), initial_seq);
                assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), initial_seq);
                reject_append("ConversationSummary");
                let supervisor = Arc::clone(&state.acp_supervisor);
                let session = id.clone();
                let summary = tokio::task::spawn_blocking(move || {
                    supervisor.publish_conversation_summary(
                        &session,
                        "rejected predecessor".into(),
                        initial_seq,
                    );
                });
                tokio::time::timeout(deadline, summary)
                    .await
                    .expect("summary receives its writer result before the report")
                    .expect("summary publisher");
                assert!(!launch.is_finished(), "the startup report is still gated");
                assert!(
                    matches!(
                        raw.try_recv(),
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                    ),
                    "{case}: rejected summary must not broadcast"
                );
                assert_eq!(
                    state.acp_event_store.highest_seq(&id).unwrap(),
                    initial_seq,
                    "{case}: rejected summary must not move the durable frontier"
                );
                assert_eq!(
                    state.acp_supervisor.latest_seq(&id),
                    initial_seq,
                    "{case}: rejected summary must not spend a sequence before the report"
                );
                let mut rows = state.instances.write().await;
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                assert_eq!(row.status, Status::Starting);
                assert!(state.retry_starting.lock().unwrap().contains_key(&id));
                if summary_replacement {
                    // The replacement cannot inherit the old launch's pending selection.
                    *row = inst.clone();
                    row.status = Status::Starting;
                    row.lifecycle_generation = original_generation + 1;
                    prune_superseded_resumed_retries(&state.retry_starting, &rows);
                    assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                }
                drop(rows);
                if summary_replacement {
                    test_support::seed_native_rows_for_test(&state).await;
                }
                gate.release();
            }
            "incompatible-primary-failed" | "incompatible-primary-failed-replacement" => {
                let (rollback_gate, settling) = rollback.unwrap();
                gate.release();
                tokio::time::timeout(deadline, settling)
                    .await
                    .expect("confirmed startup failures reach settlement")
                    .expect("settlement gate open");
                assert_eq!(
                    state.acp_event_store.test_claimed_startup_append_attempts(),
                    2,
                    "{case}: both primary attempts failed before settlement"
                );
                assert_eq!(state.acp_supervisor.latest_seq(&id), initial_seq + 1);
                let mut rows = state.instances.write().await;
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                assert_eq!(row.status, Status::Starting);
                assert!(state.acp_control_cache.start_error(&id).is_none());
                if case == "incompatible-primary-failed-replacement" {
                    row.lifecycle_generation += 1;
                    prune_superseded_resumed_retries(&state.retry_starting, &rows);
                    assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                }
                drop(rows);
                rollback_gate.release();
            }
            "incompatible-handoff-queue" => {
                let detail_seq = initial_seq + 1;
                assert_eq!(state.acp_supervisor.latest_seq(&id), initial_seq);
                assert!(state
                    .acp_event_store
                    .replay_through(&id, detail_seq - 1, detail_seq)
                    .unwrap()
                    .is_empty());
                let (handoff_gate, parked) = BlockingGate::arm(&format!("{id}#notice_order"));
                let supervisor = Arc::clone(&state.acp_supervisor);
                let session = id.clone();
                let publication = tokio::task::spawn_blocking(move || {
                    supervisor.publish_prompt_handoff_failed(
                        &session,
                        "test-prompt".into(),
                        PromptHandoffFailure {
                            outcome: PromptHandoffOutcome::Refused,
                            reason: "previous worker retired".into(),
                            attempt: 1,
                        },
                    )
                });
                tokio::time::timeout(deadline, parked)
                    .await
                    .expect("handoff reaches the shared producer-order gate")
                    .expect("handoff gate open");
                assert_eq!(state.acp_supervisor.latest_seq(&id), initial_seq);
                // Force settlement to replay the handoff, but release both publisher
                // gates before awaiting the handoff receipt.
                let rows = state.instances.write().await;
                gate.release();
                handoff_gate.release();
                assert!(tokio::time::timeout(deadline, publication)
                    .await
                    .expect("handoff finishes")
                    .expect("handoff task"));
                let persisted = state
                    .acp_event_store
                    .replay_through(&id, detail_seq - 1, detail_seq + 2)
                    .unwrap();
                assert!(matches!(persisted.as_slice(), [detail, startup, handoff]
                    if detail.seq == detail_seq && matches!(detail.event.as_ref(), Event::IncompatibleAgent { .. })
                    && startup.seq == detail_seq + 1 && matches!(startup.event.as_ref(), Event::AgentStartupError { .. })
                    && handoff.seq == detail_seq + 2 && matches!(handoff.event.as_ref(),
                        Event::PromptHandoffFailed { row_id, failure }
                            if row_id == "test-prompt" && failure.outcome == PromptHandoffOutcome::Refused)));
                drop(rows);
            }
            "notice-accepted" | "notice-queue" | "summary-queue" | "notice-reserved" => {
                let seq = state.acp_supervisor.latest_seq(&id);
                let reserved = case == "notice-reserved";
                // Keep startup paused in the ordering cases. In the reserved case,
                // publish startup first, then hold settlement while parking the notice.
                let mut startup = Some(gate);
                let rows = if reserved {
                    let rows = state.instances.write().await;
                    startup.take().unwrap().release();
                    tokio::time::timeout(deadline, async {
                        loop {
                            let frame = raw.recv().await.expect("broadcast open");
                            if frame.session_id == id
                                && matches!(
                                    frame.event.as_ref(),
                                    crate::acp::Event::AgentStartupError { .. }
                                )
                            {
                                count_raw += 1;
                                break;
                            }
                        }
                    })
                    .await
                    .expect("startup error is durable");
                    Some(rows)
                } else {
                    None
                };
                let point = if reserved { "reserved" } else { "order" };
                let (notice_gate, parked) = BlockingGate::arm(&format!("{id}#notice_{point}"));
                let supervisor = Arc::clone(&state.acp_supervisor);
                let session = id.clone();
                let summary = case == "summary-queue";
                let publication = tokio::task::spawn_blocking(move || {
                    if summary {
                        supervisor.publish_conversation_summary(&session, "late summary".into(), 0);
                        return true;
                    }
                    supervisor.publish_notice(
                        &notice_fence,
                        &session,
                        "info",
                        "MCP change pending",
                        "Background work is still running.",
                    )
                });
                tokio::time::timeout(deadline, parked)
                    .await
                    .expect("neutral event reaches the publication boundary")
                    .expect("publication gate open");
                if let Some(startup) = startup {
                    assert_eq!(seq, initial_seq);
                    assert_eq!(state.acp_supervisor.latest_seq(&id), seq);
                    assert!(state
                        .acp_event_store
                        .replay_through(&id, seq, seq + 1)
                        .unwrap()
                        .is_empty());
                    startup.release();
                } else {
                    let startup_seq = seq + 1;
                    assert_frontiers(startup_seq);
                    // The notice has not reached the writer and owns no sequence.
                    // Settlement can use its receipt without waiting for the notice.
                    let mut settled = changes.resubscribe();
                    drop(rows);
                    tokio::time::timeout(deadline, async {
                        loop {
                            let change = settled.recv().await.expect("status stream open");
                            if change.instance_id == id && change.new == Status::Error {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("Retry settles while the unqueued notice is paused");
                    assert_frontiers(startup_seq);
                }
                notice_gate.release();
                assert!(tokio::time::timeout(deadline, publication)
                    .await
                    .expect("publication finishes")
                    .expect("publication thread"));
                // In both schedules, startup spends seq + 1 and the later producer
                // spends seq + 2, even though neither was spent at the startup gate.
                let notice_seq = seq + 2;
                let later = state
                    .acp_event_store
                    .replay_through(&id, notice_seq - 1, notice_seq)
                    .unwrap();
                assert_eq!(later.len(), 1);
                assert_eq!(later[0].seq, notice_seq);
                assert!(matches!(
                    (summary, later[0].event.as_ref()),
                    (true, crate::acp::Event::ConversationSummary { .. })
                        | (false, crate::acp::Event::SessionNotice { key: None, .. })
                ));
            }
            "queue" | "accepted" => {
                assert_eq!(state.acp_supervisor.latest_seq(&id), initial_seq);
                // Same-id Starting replacement, using the canonical
                // identity invalidator under its required rows lock.
                let mut rows = state.instances.write().await;
                rows.iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .lifecycle_generation += 1;
                prune_superseded_resumed_retries(&state.retry_starting, &rows);
                assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                drop(rows);
                gate.release();
            }
            "profile-move" => {
                // The report has read the bound source store and reached the writer.
                // Adopt the committed move before the receipt: a disk Group move
                // itself refuses the unresolved ACP establishment of this spawn.
                crate::server::reload::commit_retry_move_for_test(&state, moving.unwrap()).await;
                gate.release();
            }
            "delayed-listener"
            | "summary"
            | "summary-replacement"
            | "notice"
            | "notice-replacement"
            | "incompatible-replacement"
            | "incompatible-notice-failed"
            | "incompatible-summary-failed"
            | "incompatible-handoff-failed"
            | "incompatible-unknown-gap"
            | "incompatible-keyed-notice" => {
                // Force the durable publication to precede replacement,
                // while both the listener and rollback receipt are unable
                // to acquire the rows lock. Writer must not require it.
                let mut rows = state.instances.write().await;
                gate.release();
                tokio::time::timeout(deadline, async {
                    loop {
                        let frame = raw.recv().await.expect("broadcast open");
                        if frame.session_id == id
                            && matches!(
                                frame.event.as_ref(),
                                crate::acp::Event::AgentStartupError { .. }
                            )
                        {
                            count_raw += 1;
                            break;
                        }
                    }
                })
                .await
                .expect("writer persists and broadcasts without the rows lock");
                let startup_seq = state.acp_supervisor.latest_seq(&id);
                let assert_rejected_neutral = |raw: &mut broadcast::Receiver<_>, seq| {
                    assert_frontiers(seq);
                    assert!(
                        matches!(raw.try_recv(), Err(TryRecvError::Empty)),
                        "{case}: rejected neutral write must not broadcast"
                    );
                };
                if late_neutral_failure {
                    assert_frontiers(startup_seq);
                    assert_quota_clear("before rejection");
                }
                match case {
                    "notice" | "notice-replacement" => {
                        assert!(state.acp_supervisor.publish_notice(
                            &notice_fence,
                            &id,
                            "info",
                            "MCP change pending",
                            "Background work is still running.",
                        ));
                    }
                    "summary" | "summary-replacement" => {
                        state.acp_supervisor.publish_conversation_summary(
                            &id,
                            "summary written after startup".into(),
                            0,
                        );
                    }
                    "incompatible-notice-failed" => {
                        reject_append("SessionNotice");
                        assert!(!state.acp_supervisor.publish_notice(
                            &notice_fence,
                            &id,
                            "info",
                            "MCP change pending",
                            "test",
                        ));
                        assert_rejected_neutral(&mut raw, startup_seq);
                        // A successful summary takes the immediate successor. A
                        // second failed notice also leaves that new frontier intact.
                        state.acp_supervisor.publish_conversation_summary(
                            &id,
                            "late summary".into(),
                            0,
                        );
                        let summary = raw.try_recv().expect("successful summary broadcasts");
                        assert_eq!(summary.session_id, id);
                        assert_eq!(summary.seq, startup_seq + 1);
                        assert!(
                            matches!(summary.event.as_ref(), Event::ConversationSummary { text, .. }
                            if text == "late summary")
                        );
                        assert!(!state.acp_supervisor.publish_notice(
                            &notice_fence,
                            &id,
                            "info",
                            "MCP change pending",
                            "test",
                        ));
                        assert_rejected_neutral(&mut raw, startup_seq + 1);
                        late_frontier = Some(startup_seq + 1);
                    }
                    "incompatible-summary-failed" | "incompatible-handoff-failed" => {
                        if case == "incompatible-summary-failed" {
                            reject_append("ConversationSummary");
                            state.acp_supervisor.publish_conversation_summary(
                                &id,
                                "late summary".into(),
                                0,
                            );
                        } else {
                            reject_append("PromptHandoffFailed");
                            assert!(!state.acp_supervisor.publish_prompt_handoff_failed(
                                &id,
                                "test-prompt".into(),
                                PromptHandoffFailure {
                                    outcome: PromptHandoffOutcome::Refused,
                                    reason: "previous worker retired".into(),
                                    attempt: 1,
                                },
                            ));
                        }
                        assert_rejected_neutral(&mut raw, startup_seq);
                        late_frontier = Some(startup_seq);
                    }
                    "incompatible-unknown-gap" => {
                        reject_append("ThinkingStarted");
                        assert!(!state.acp_supervisor.publish_if_seq(
                            &id,
                            &Event::ThinkingStarted,
                            startup_seq
                        ));
                        assert_eq!(state.acp_supervisor.latest_seq(&id), startup_seq + 1);
                        assert!(state
                            .acp_event_store
                            .replay_through(&id, startup_seq, startup_seq + 1)
                            .unwrap()
                            .is_empty());
                    }
                    "incompatible-keyed-notice" => {
                        assert!(state.acp_supervisor.publish_if_seq(
                            &id,
                            &Event::SessionNotice {
                                key: Some("not-neutral".into()),
                                severity: "info".into(),
                                title: "keyed notice".into(),
                                description: None,
                            },
                            startup_seq
                        ));
                        assert_eq!(state.acp_supervisor.latest_seq(&id), startup_seq + 1);
                    }
                    _ => {}
                }
                if matches!(
                    case,
                    "summary" | "summary-replacement" | "notice" | "notice-replacement"
                ) {
                    state.acp_supervisor.flush_events();
                    assert_eq!(state.acp_supervisor.latest_seq(&id), startup_seq + 1);
                }
                assert!(rows
                    .iter()
                    .any(|row| row.id == id && row.status == Status::Starting));
                if matches!(
                    case,
                    "delayed-listener"
                        | "summary-replacement"
                        | "notice-replacement"
                        | "incompatible-replacement"
                ) {
                    rows.iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .lifecycle_generation += 1;
                    prune_superseded_resumed_retries(&state.retry_starting, &rows);
                    assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                }
                drop(rows);
            }
            "same-row" | "incompatible" | "incompatible-detail-failed" => gate.release(),
            _ => unreachable!(),
        }
        let launch_error = tokio::time::timeout(deadline, launch)
            .await
            .expect("admitted launch finishes")
            .expect("launch task")
            .expect_err("launcher fails");
        if incompatible {
            assert!(
                matches!(
                    launch_error,
                    SupervisorError::Acp(AcpError::IncompatibleAgent(_))
                ),
                "{case}: {launch_error}"
            );
        }
        if summary_before_report {
            assert!(
                matches!(
                    &launch_error,
                    SupervisorError::Acp(AcpError::AgentCliMissing { agent, message })
                        if agent == "codex" && message == MISSING_CLI
                ),
                "{case}: original launcher error, got {launch_error}"
            );
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1, "{case}: one launch");
        drained(&state).await;
        state.acp_supervisor.flush_events();

        state.acp_supervisor.publish_launch_error(
            &sentinel_id,
            "listener barrier".into(),
            None,
            false,
        );
        let mut errors = 0;
        tokio::time::timeout(deadline, async {
            loop {
                let change = changes.recv().await.expect("status stream open");
                if change.instance_id == id && change.new == Status::Error {
                    errors += 1;
                }
                if change.instance_id == sentinel_id && change.new == Status::Error {
                    break;
                }
            }
        })
        .await
        .expect("real listener consumed the earlier broadcast");
        listener.abort();
        _ = listener.await;

        let is_typed_primary = |event: &Event| {
            matches!(
                event,
                Event::AgentStartupError {
                    message,
                    cause: Some(StartupCause::AgentCliMissing { agent }),
                    scheduled_wake: false,
                    ..
                } if agent == "codex" && message.contains(MISSING_CLI)
            )
        };
        while let Ok(frame) = raw.try_recv() {
            if frame.session_id != id {
                continue;
            }
            if summary_before_report {
                assert!(
                    !summary_replacement,
                    "{case}: replacement must receive no frame"
                );
                assert_eq!(frame.seq, initial_seq + 1);
                assert!(
                    is_typed_primary(frame.event.as_ref()),
                    "{case}: expected only the typed startup frame"
                );
            }
            if matches!(frame.event.as_ref(), Event::AgentStartupError { .. }) {
                count_raw += 1;
            }
        }
        let persisted = state.acp_event_store.replay_from(&id, 0).unwrap();
        if primary_failed {
            assert_eq!(
                state.acp_event_store.test_claimed_startup_append_attempts(),
                2,
                "{case}: settlement does not retry publication"
            );
        }
        let messages: Vec<_> = persisted
            .iter()
            .filter_map(|stored| match stored.event.as_ref() {
                Event::AgentStartupError { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        if incompatible {
            let mut details = persisted
                .iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::IncompatibleAgent { detail } => Some(detail),
                    _ => None,
                });
            assert_eq!(
                details.next(),
                (case != "incompatible-detail-failed").then_some(&detail),
                "{case}"
            );
            assert!(details.next().is_none(), "{case}: no duplicate detail");
        }
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .clone();
        let cache = state.acp_control_cache.start_error(&id);
        if summary_before_report {
            let expected = if summary_replacement { 0 } else { 1 };
            let frontier = initial_seq + expected as u64;
            assert_eq!(state.acp_supervisor.latest_seq(&id), frontier);
            assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), frontier);
            assert_eq!(count_raw, expected, "{case}: number of live startup frames");
            assert_eq!(errors, expected, "{case}: number of Error transitions");
            assert_eq!(
                persisted.len(),
                1 + expected,
                "{case}: no rejected summary in replay"
            );
            assert_eq!(persisted[0].seq, initial_seq);
            assert!(matches!(
                persisted[0].event.as_ref(),
                Event::ConversationSummary { text, .. } if text == "prior summary"
            ));
            if summary_replacement {
                assert_eq!(row.lifecycle_generation, original_generation + 1);
                assert_eq!(row.status, Status::Starting);
                assert!(
                    cache.is_none(),
                    "{case}: no stale error cached for the replacement"
                );
            } else {
                let primary = &persisted[1];
                assert_eq!(primary.seq, initial_seq + 1);
                assert!(
                    is_typed_primary(primary.event.as_ref()),
                    "{case}: typed primary in replay"
                );
                assert_eq!(row.lifecycle_generation, original_generation);
                assert_eq!(row.status, Status::Error);
            }
            assert_quota_clear("warm");
            state.acp_control_cache.invalidate_fold(&id);
            assert_quota_clear("cold");
        } else if case == "incompatible-primary-failed" {
            assert_eq!(row.lifecycle_generation, original_generation);
            assert_eq!(row.status, Status::Error);
            assert_eq!(errors, 1, "{case}");
            assert_eq!(count_raw, 0, "{case}: no primary broadcast");
            assert!(messages.is_empty(), "{case}: no durable primary");
            let cache = cache.expect("acknowledged detail reaches the plugin cache");
            assert_eq!(cache.kind, "incompatible_agent_version", "{case}");
            assert_eq!(cache.hint.as_deref(), Some(INSTALL_COMMAND), "{case}");
            assert!(cache.message.contains(diagnostic.as_str()), "{case}");
        } else if matches!(
            case,
            "same-row"
                | "summary"
                | "notice"
                | "profile-move"
                | "notice-accepted"
                | "notice-queue"
                | "summary-queue"
                | "notice-reserved"
                | "incompatible"
                | "incompatible-detail-failed"
                | "incompatible-notice-failed"
                | "incompatible-summary-failed"
                | "incompatible-handoff-failed"
                | "incompatible-handoff-queue"
        ) {
            if case == "profile-move" {
                assert_eq!(row.source_profile, "target");
            }
            assert_eq!(row.lifecycle_generation, original_generation);
            assert_eq!(row.status, Status::Error);
            assert_eq!(errors, 1, "{case}");
            assert_eq!(count_raw, 1, "{case}");
            assert!(
                matches!(messages.as_slice(), [message] if message.contains(diagnostic.as_str()))
            );
            let cache = cache.expect("current diagnostic reaches the plugin cache");
            assert!(cache.message.contains(diagnostic.as_str()));
            if incompatible && case != "incompatible-detail-failed" {
                assert_eq!(cache.kind, "incompatible_agent_version", "{case}");
                assert_eq!(cache.hint.as_deref(), Some(INSTALL_COMMAND), "{case}");
            } else {
                assert_eq!(cache.kind, "startup_failed", "{case}");
                assert_eq!(cache.hint, None, "{case}");
            }
        } else if unknown_tail {
            assert_eq!(row.lifecycle_generation, original_generation);
            assert_eq!(row.status, Status::Starting, "{case}");
            assert_eq!(errors, 0, "{case}: unproven tail cannot settle");
            assert_eq!(count_raw, 1, "{case}");
            assert!(
                matches!(messages.as_slice(), [message] if message.contains(diagnostic.as_str()))
            );
            assert!(
                cache.is_none(),
                "{case}: no cache update without settlement"
            );
        } else {
            assert_eq!(row.lifecycle_generation, original_generation + 1);
            assert_eq!(row.status, Status::Starting, "{case}");
            assert_eq!(errors, 0, "{case}: replacement never receives Error");
            assert!(
                cache.is_none(),
                "{case}: replacement has no stale start error"
            );
            if matches!(
                case,
                "delayed-listener"
                    | "summary-replacement"
                    | "notice-replacement"
                    | "incompatible-replacement"
            ) {
                // This diagnostic was legitimately stored for the old
                // generation, before the replacement; retain it as history.
                assert_eq!(count_raw, 1, "{case}");
                assert!(
                    matches!(messages.as_slice(), [message] if message.contains(diagnostic.as_str()))
                );
            } else {
                assert_eq!(count_raw, 0, "{case}: rejected startup must not broadcast");
                assert!(
                    messages.is_empty(),
                    "{case}: rejected startup must not persist"
                );
            }
        }
        assert_eq!(
            state.retry_starting.lock().unwrap().contains_key(&id),
            unknown_tail,
            "{case}"
        );
        if let Some(frontier) = late_frontier {
            let assert_contiguous = |rows: &[crate::acp::event_store::StoredEvent], through| {
                assert!(
                    rows.iter().map(|row| row.seq).eq(1..=through),
                    "{case}: expected contiguous replay through {through}: {rows:?}"
                );
            };
            assert_frontiers(frontier);
            assert_contiguous(&persisted, frontier);
            if case == "incompatible-notice-failed" {
                assert!(matches!(persisted.last().unwrap().event.as_ref(),
                    Event::ConversationSummary { text, .. } if text == "late summary"));
            }
            assert_quota_clear("warm");
            state.acp_control_cache.invalidate_fold(&id);
            assert_quota_clear("cold");
            assert!(state.acp_supervisor.current_lease(&id).is_none(), "{case}");
            assert!(!state.acp_supervisor.has_unstopped_worker(&id), "{case}");
            state
                .acp_event_store
                .hold_writer()
                .execute_batch("DROP TRIGGER reject_retry_event")
                .unwrap();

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
            let response = tokio::time::timeout(
                deadline,
                test_support::build_router_for_test(state.clone()).oneshot(request),
            )
            .await
            .expect("ordinary next Retry settles")
            .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert_eq!(
                status,
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "{case}: {body}"
            );
            assert_eq!(
                body,
                format!("spawn failed: acp client error: {NEXT_RETRY_DIAGNOSTIC}"),
                "{case}"
            );
            assert_eq!(
                launches.load(Ordering::SeqCst),
                2,
                "{case}: next Retry reaches launcher"
            );
            drained(&state).await;
            state.acp_supervisor.flush_events();
            assert_frontiers(frontier + 1);
            let replay = state.acp_event_store.replay_from(&id, 0).unwrap();
            assert_contiguous(&replay, frontier + 1);
            assert!(
                matches!(replay.last().unwrap().event.as_ref(),
                Event::AgentStartupError {
                    cause: Some(StartupCause::AgentCliMissing { agent }),
                    message,
                    ..
                } if agent == "codex" && message.contains(NEXT_RETRY_DIAGNOSTIC)),
                "{case}: next Retry persists its own diagnostic"
            );
            assert_eq!(
                state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .status,
                Status::Error,
                "{case}: next Retry settles"
            );
            assert!(
                !state.retry_starting.lock().unwrap().contains_key(&id),
                "{case}"
            );
        }
    }

    /// A permanent purge that lands while a failed Retry's rollback is between
    /// releasing the rows and storing its startup error leaves the purged topic empty, and a row
    /// that later comes back under the same id still publishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn a_rollback_resuming_after_a_purge_leaves_its_topic_deleted() {
        use retry_test_gate::BlockingGate;
        use std::time::{Duration, Instant};
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let errors = |state: &Arc<AppState>, id: &str| -> usize {
            state
                .acp_event_store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .filter(|stored| {
                    matches!(
                        stored.event.as_ref(),
                        crate::acp::Event::AgentStartupError { .. }
                    )
                })
                .count()
        };
        let purge = |state: &Arc<AppState>, id: &str| {
            let (state, id) = (state.clone(), id.to_string());
            tokio::task::spawn_blocking(move || {
                crate::server::api::sessions::forget_structured_topic(&state, &id, false)
            })
        };
        async fn fail(state: &Arc<AppState>, id: &str) {
            RetryStartingGuard::begin(state, id, RetryOrigin::ResumedStop, NO_LAUNCH)
                .await
                .expect("a resumed stop starts")
                .fail_preparation("codex", &anyhow::anyhow!("boom"), None);
        }
        async fn until(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        for case in [
            "before-it-fetches-the-counter",
            "after-it-allocates",
            "behind-a-queued-error",
            "the-id-comes-back",
        ] {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Idle;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.hydrate_seqs([(id.clone(), 5)]);
            let remove_row = || async { state.instances.write().await.retain(|i| i.id != id) };
            match case {
                "before-it-fetches-the-counter" | "after-it-allocates" => {
                    // `#fetch`: rows released, before the counter is looked up. `#queue`: the
                    // claim passed and the seq is allocated, before the error is queued.
                    let at = if case == "after-it-allocates" {
                        "queue"
                    } else {
                        "fetch"
                    };
                    let (gate, entered) = BlockingGate::arm(&format!("{id}#{at}"));
                    fail(&state, &id).await;
                    tokio::time::timeout(Duration::from_secs(10), entered)
                        .await
                        .unwrap_or_else(|_| panic!("{case}: the rollback parks"))
                        .expect("gate open");
                    remove_row().await;
                    purge(&state, &id)
                        .await
                        .expect("purge task")
                        .expect("purged");
                    gate.release();
                    drained(&state).await;
                    assert_eq!(
                        errors(&state, &id),
                        0,
                        "{case}: the purged topic stays empty"
                    );
                }
                "behind-a-queued-error" => {
                    let (entered_tx, entered) = std::sync::mpsc::sync_channel::<()>(1);
                    let (release, held) = std::sync::mpsc::sync_channel::<()>(1);
                    state.acp_supervisor.test_run_on_writer(move || {
                        entered_tx.send(()).expect("test waits");
                        _ = held.recv_timeout(Duration::from_secs(30));
                    });
                    entered
                        .recv_timeout(Duration::from_secs(10))
                        .expect("the writer is held");
                    fail(&state, &id).await;
                    // Queued: allocated, and the counter released after queueing.
                    until("the error is queued", || {
                        state.acp_supervisor.latest_seq(&id) == 6
                            && !state.acp_supervisor.test_seq_counter_held(&id)
                    })
                    .await;
                    remove_row().await;
                    let deletes = state.acp_supervisor.test_topic_deletes();
                    let purging = purge(&state, &id);
                    until("the purge deletes or queues its delete", || {
                        purging.is_finished() || state.acp_supervisor.test_topic_deletes() > deletes
                    })
                    .await;
                    release.send(()).expect("the writer is held");
                    purging.await.expect("purge task").expect("purged");
                    drained(&state).await;
                    assert_eq!(
                        errors(&state, &id),
                        0,
                        "{case}: the purged topic stays empty"
                    );
                }
                "the-id-comes-back" => {
                    remove_row().await;
                    purge(&state, &id)
                        .await
                        .expect("purge task")
                        .expect("purged");
                    let mut back = stopped_structured_instance();
                    back.id = id.clone();
                    back.status = Status::Idle;
                    state.instances.write().await.push(back);
                    fail(&state, &id).await;
                    drained(&state).await;
                    assert_eq!(
                        errors(&state, &id),
                        1,
                        "{case}: the returned row's error is stored"
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    // A structured fork mints a brand-new child id on its first session/fork,
    // so the assigned id differs from the (None) acp_session_id and we take the
    // new-assignment path. That path must consume the one-shot fork_pending seed
    // and persist, so a restart resumes the child via session/load rather than
    // re-forking the parent.
    // A different-id assignment that is NOT consuming a fork (fork_pending is
    // None) must leave import_pending alone: that marker belongs to the import
    // flow, which lands on the same-id path, and clearing it here would block a
    // legitimate import retry from re-seeding the transcript.
    #[test]
    fn non_fork_assignment_preserves_import_pending() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.runtime = crate::session::View::Structured;
        inst.acp_session_id = None;
        inst.fork_pending = None;
        inst.import_pending = Some(true);

        let profile = apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Assigned("some-new-id".into())),
            true,
            true,
        );

        assert_eq!(inst.acp_session_id.as_deref(), Some("some-new-id"));
        assert_eq!(
            inst.import_pending,
            Some(true),
            "a non-fork different-id assignment must not consume import_pending"
        );
        assert!(
            profile.is_some(),
            "a new id assignment must persist regardless of markers"
        );
    }

    #[test]
    fn a_new_acp_id_drops_only_a_stale_asserted_binding() {
        let binding = |provenance| crate::session::ConversationBinding {
            session_id: "old-id".into(),
            execution: None,
            provenance,
            transcript_path: None,
        };
        let new_id = AcpSessionChange::Assigned("new-id".into());
        for (provenance, pinned, kept) in [
            (
                crate::session::ConversationProvenance::Asserted,
                false,
                false,
            ),
            (
                crate::session::ConversationProvenance::Observed,
                false,
                true,
            ),
            (crate::session::ConversationProvenance::Asserted, true, true),
        ] {
            let mut inst = Instance::new("seed", "/tmp/seed");
            inst.runtime = crate::session::View::Structured;
            inst.acp_session_id = Some("old-id".into());
            inst.resume_binding = Some(binding(provenance));
            if pinned {
                inst.resume_intent = crate::session::ResumeIntent::Use("old-id".into());
            }
            apply_acp_session_change(&mut inst, "sess-1", Some(&new_id), true, true);
            assert_eq!(inst.resume_binding.is_some(), kept);
            assert_eq!(inst.acp_session_id.as_deref(), Some("new-id"));
            if pinned {
                assert_eq!(
                    inst.resume_intent,
                    crate::session::ResumeIntent::Use("old-id".into())
                );
            }
        }
    }

    #[test]
    fn identity_observation_cannot_mutate_terminal_conversation() {
        let mut inst = Instance::new("terminal", "/tmp/terminal");
        inst.runtime = crate::session::View::Terminal;
        inst.resume_intent = crate::session::ResumeIntent::Use("native-id".into());
        let expected = inst.conversation_state();

        assert_eq!(
            apply_acp_session_change(
                &mut inst,
                "terminal",
                Some(&AcpSessionChange::Assigned("acp-id".into())),
                false,
                false,
            ),
            None
        );
        assert!(expected.matches(&inst));
        assert_eq!(inst.acp_session_id, None);
    }

    // --- #2248: a structured session must heal out of a stale Stopped ---

    fn stopped_structured_instance() -> Instance {
        let mut inst = Instance::new("s", "/tmp/s");
        inst.runtime = crate::session::View::Structured;
        inst.status = Status::Stopped;
        inst
    }

    fn apply(inst: &mut Instance, policy: StatusPolicy, target: Status) {
        let tx = broadcast::channel(8).0;
        apply_status_intent(inst, policy, target, &tx);
    }

    /// Consumers scope a change by profile after the row may be gone, so the published change
    /// carries the profile it was made under.
    #[test]
    fn apply_status_intent_publishes_the_effective_profile() {
        let mut inst = stopped_structured_instance();
        inst.source_profile = "work".to_string();
        inst.status = Status::Idle;
        let (tx, mut rx) = broadcast::channel(8);
        apply_status_intent(&mut inst, StatusPolicy::Authoritative, Status::Running, &tx);
        assert_eq!(rx.try_recv().unwrap().effective_profile, "work");
    }

    /// A `sessions.turn.send` revival marks the row pending before the wake; `HealError`'s
    /// `Idle` hop must not release that mark; only the `UserPromptSent` that actually drives
    /// it to `Running` may.
    #[test]
    fn heal_error_does_not_clear_a_pending_plugin_revival() {
        let mut inst = stopped_structured_instance();
        inst.plugin_revival_pending = true;

        apply(&mut inst, StatusPolicy::Heal, Status::Idle);
        assert_eq!(inst.status, Status::Idle);
        assert!(
            inst.plugin_revival_pending,
            "the heal's Idle hop must not release the mark early"
        );

        apply(&mut inst, StatusPolicy::Authoritative, Status::Running);
        assert_eq!(inst.status, Status::Running);
        assert!(
            !inst.plugin_revival_pending,
            "reaching a counted status must release the mark"
        );
    }

    /// Which policies may move which statuses. Background sub-agent events
    /// (`Background`) must not speak for the main turn's Waiting, Error, or
    /// Stopped (#4001); trailing events never wake a Stopped or trashed row;
    /// and no transition stamps `last_accessed_at` (#3465).
    #[test]
    fn apply_status_intent_matrix() {
        use Status::{Creating, Deleting, Error, Idle, Running, Starting, Stopped, Waiting};
        use StatusPolicy::{Authoritative, Background, Heal, Launch, ResumedLaunch};
        let user_touch = crate::time::Timestamp::now() - crate::time::Duration::seconds(60);
        let idled = user_touch + crate::time::Duration::seconds(10);
        // (from, trashed, policy, target, want)
        let cases = [
            (Stopped, false, Heal, Idle, Idle),
            (Error, false, Heal, Idle, Idle),
            (Running, false, Heal, Idle, Running),
            (Starting, false, Heal, Idle, Idle),
            (Error, false, Launch, Starting, Starting),
            (Stopped, false, Launch, Starting, Stopped),
            (Idle, false, Launch, Starting, Idle),
            (Running, false, Launch, Starting, Running),
            (Idle, false, ResumedLaunch, Starting, Starting),
            (Error, false, ResumedLaunch, Starting, Error),
            (Stopped, false, ResumedLaunch, Starting, Stopped),
            (Waiting, false, Launch, Starting, Waiting),
            (Error, true, Launch, Starting, Error),
            (Starting, false, Authoritative, Error, Error),
            (Idle, false, Authoritative, Running, Running),
            (Running, false, Authoritative, Idle, Idle),
            (Waiting, false, Authoritative, Running, Running),
            (Stopped, false, Authoritative, Running, Stopped),
            (Stopped, false, Authoritative, Waiting, Stopped),
            (Stopped, false, Authoritative, Idle, Stopped),
            (Running, true, Authoritative, Error, Running),
            (Idle, false, Background, Running, Running),
            (Running, false, Background, Idle, Idle),
            (Waiting, false, Background, Running, Waiting),
            (Waiting, false, Background, Idle, Waiting),
            (Error, false, Background, Running, Error),
            (Error, false, Background, Idle, Error),
            (Stopped, false, Background, Running, Stopped),
            (Deleting, false, Authoritative, Running, Deleting),
            (Deleting, false, Heal, Idle, Deleting),
            (Creating, false, Authoritative, Running, Creating),
            (Creating, false, Heal, Idle, Creating),
        ];
        for (from, trashed, policy, target, want) in cases {
            let case = format!("{from:?} trashed={trashed} {policy:?} {target:?}");
            let mut inst = stopped_structured_instance();
            inst.status = from;
            inst.last_accessed_at = Some(user_touch);
            if from == Idle {
                inst.idle_entered_at = Some(idled);
            }
            if trashed {
                inst.trash();
            }
            apply(&mut inst, policy, target);
            assert_eq!(inst.status, want, "{case}");
            assert_eq!(inst.last_accessed_at, Some(user_touch), "{case}");
            if want != from {
                assert_eq!(inst.idle_entered_at.is_some(), want == Idle, "{case}");
                if from == Idle {
                    assert_eq!(inst.last_idle_at, Some(idled), "{case}");
                } else {
                    assert_eq!(inst.last_idle_at.is_some(), want == Idle, "{case}");
                }
            }
        }
    }

    /// An unreadable log gives no verdict, never the empty fold's `Idle`.
    #[tokio::test]
    async fn an_unreadable_log_projects_no_sidebar_status() {
        let inst = stopped_structured_instance();
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);
        let store = &state.acp_event_store;
        let stopped = crate::acp::Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        let metadata = EventMetadata::host(&stopped);
        store.record(&id, 1, &stopped, &metadata).expect("record");
        store.record(&id, 2, &stopped, &metadata).expect("record");
        let service = &state.session_service;

        store.test_set_unavailable(true);
        assert_eq!(service.sidebar_status_at(&id, 2).await, None);
        store.test_set_unavailable(false);

        assert!(service.sidebar_status_at(&id, 2).await.is_some());
        assert!(service.sidebar_status_at(&id, 1).await.is_some());
        store.record(&id, 3, &stopped, &metadata).expect("record");
        store.test_fail_through_reads();
        assert_eq!(service.sidebar_status_at(&id, 3).await, None);
        assert_eq!(service.sidebar_status_at(&id, 1).await, None);
    }

    /// Daemon restart uses the original request's real admission and terminal.
    #[tokio::test]
    #[serial_test::serial]
    async fn seed_acp_statuses_follows_the_folded_status() {
        use crate::server::managed::with_managed;
        for running in [false, true] {
            with_managed(|scope| {
                Box::pin(async move {
                    let mut live =
                        test_support::managed_control_session(scope, "seed-status", "claude", None)
                            .await;
                    let id = live.id().to_owned();
                    let request = live.start_prompt("go").await;
                    if !running {
                        live.finish_prompt(&request, None).await;
                    }
                    live.state.acp_control_cache.forget(&id);
                    live.state
                        .instances
                        .write()
                        .await
                        .iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .status = Status::Stopped;
                    seed_acp_statuses(live.state.clone()).await.await.unwrap();
                    assert_eq!(
                        live.state
                            .instances
                            .read()
                            .await
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .status,
                        if running {
                            Status::Running
                        } else {
                            Status::Stopped
                        },
                    );
                })
            })
            .await;
        }
        let mut fresh = stopped_structured_instance();
        fresh.status = Status::Starting;
        let state = test_support::build_test_app_state(vec![fresh]);
        seed_acp_statuses(state.clone()).await.await.unwrap();
        assert_eq!(state.instances.read().await[0].status, Status::Starting);
    }

    /// Boot reads no event rows for quiet sessions whose checkpoint is current,
    /// however long their logs, and leaves their folds cold.
    #[tokio::test]
    async fn boot_seeds_from_current_checkpoints_without_reading_the_log() {
        use crate::acp::state::Event;
        let mut rows_read = Vec::new();
        let admission = replay_fixture_metadata();
        let history = EventMetadata::history();
        for events_per_session in [10u64, 100] {
            let instances = (0..3).map(|_| stopped_structured_instance()).collect();
            let state = test_support::build_test_app_state(instances);
            let store = &state.acp_event_store;
            for inst in state.instances.read().await.iter() {
                let mut fold = crate::acp::state::AcpState::default();
                for seq in 1..=events_per_session {
                    let (event, metadata) = if seq == 1 {
                        (Event::ThinkingStarted, &admission)
                    } else {
                        (Event::ThinkingEnded, &history)
                    };
                    store.record(&inst.id, seq, &event, metadata).unwrap();
                    fold.apply_scoped_event(seq, &event, metadata).unwrap();
                }
                let json = fold.to_checkpoint().unwrap();
                let status = fold.sidebar_status();
                assert_eq!(status, Status::Running);
                assert_eq!(
                    store.write_checkpoint(&inst.id, events_per_session, status, &json),
                    crate::acp::event_store::CheckpointWrite::Written
                );
            }
            let before = store.rows_read();
            seed_acp_statuses(state.clone()).await.await.unwrap();
            rows_read.push(store.rows_read() - before);
            for inst in state.instances.read().await.iter() {
                assert_eq!(
                    inst.status,
                    Status::Stopped,
                    "a checkpoint is not live native authority"
                );
                assert!(!state.acp_control_cache.is_hydrated(&inst.id));
            }
        }
        assert_eq!(rows_read, [0, 0]);
    }

    #[tokio::test]
    async fn a_deferred_seed_leaves_a_row_that_moved_since_boot_or_a_retry_owns() {
        type Move = fn(&mut Instance);
        let idle: Move = |i| i.status = Status::Idle;
        // A user start then stop with no frame between: back to its boot status.
        let restarted: Move = |i| {
            let generation = i.lifecycle_generation;
            i.resume_structured_after_retirement(generation).unwrap();
            crate::server::api::sessions::reserve_structured_user_stop(i).unwrap();
        };
        // (how the row moved after boot, a Retry owns it, want)
        for (moved_to, retrying, want) in [
            (None, false, Status::Stopped),
            (Some(("idle", idle)), false, Status::Idle),
            (Some(("restarted", restarted)), false, Status::Stopped),
            (None, true, Status::Stopped),
        ] {
            let (state, id) = deferred_seed_fixture(Status::Stopped);
            let task = seed_acp_statuses(state.clone()).await;
            if let Some((_, move_row)) = moved_to {
                move_row(&mut state.instances.write().await[0]);
            }
            let moved_to = moved_to.map(|(name, _)| name);
            if retrying {
                state
                    .retry_starting
                    .lock()
                    .unwrap()
                    .insert(id.clone(), RetryAttempt::rolled_back_for_test());
            }
            let before = state.acp_event_store.rows_read();
            task.await.unwrap();
            assert_eq!(
                state.instances.read().await[0].status,
                want,
                "{moved_to:?} {retrying}"
            );
            let skipped = moved_to.is_some() || retrying;
            assert_eq!(
                state.acp_event_store.rows_read() - before,
                u64::from(!skipped),
                "a skipped seed folds nothing: {moved_to:?} {retrying}"
            );
        }
    }

    /// A structured row with `status` at boot whose log holds one prompt.
    fn deferred_seed_fixture(status: Status) -> (Arc<AppState>, String) {
        let mut inst = stopped_structured_instance();
        inst.source_profile = "acp-deferred-seed".to_string();
        inst.status = status;
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);
        let go = crate::acp::state::test_support::prompt("go");
        state
            .acp_event_store
            .record(&id, 1, &go, &EventMetadata::host(&go))
            .unwrap();
        (state, id)
    }

    #[tokio::test]
    async fn a_boot_head_projection_replays_the_log_only_while_the_seed_is_pending() {
        let go = crate::acp::state::test_support::prompt("go");
        for seed_pending in [true, false] {
            let (state, id) = deferred_seed_fixture(Status::Stopped);
            state
                .acp_event_store
                .record(&id, 2, &go, &EventMetadata::host(&go))
                .unwrap();
            state.session_service.fold_control_state(&id).await.unwrap();
            if seed_pending {
                let row = BootRow::of(&state.instances.read().await[0]);
                lock_boot_seeds(&state.boot_seeds).insert(id.clone(), BootSeed::new(row, 1));
                state.acp_control_cache.mark(&id, 1);
            }
            assert_eq!(state.acp_control_cache.marked_status(&id), None);
            let before = state.acp_event_store.rows_read();
            let evidence = boot_head_evidence(&state, &id, 1).await;
            let read = state.acp_event_store.rows_read() - before;
            assert_eq!(
                (evidence.is_some(), read > 0),
                (false, seed_pending),
                "seed_pending {seed_pending}, rows read {read}"
            );
        }
    }

    /// A deferred seed published after the first snapshot runs no status hook,
    /// and a live move afterwards still runs one, even back to the boot status.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_deferred_seed_runs_no_status_hook() {
        use crate::status_hooks::{take_recorded_launches, StatusHookConfig};
        for reverted_first in [false, true] {
            crate::server::managed::with_managed(|scope| {
                Box::pin(async move {
                    let mut live = test_support::managed_control_session(
                        scope,
                        "boot-seed-hook",
                        "claude",
                        None,
                    )
                    .await;
                    let state = live.state.clone();
                    let id = live.id().to_owned();
                    let _request = live.start_prompt("go").await;
                    let head = state.acp_event_store.highest_seq(&id).unwrap();
                    state.instances.write().await[0].status = Status::Idle;
                    let row = BootRow::of(&state.instances.read().await[0]);
                    lock_boot_seeds(&state.boot_seeds).insert(id.clone(), BootSeed::new(row, head));
                    take_recorded_launches();
                    state.canonical_metadata.write().await.status_hooks.insert(
                        "test".into(),
                        StatusHookConfig {
                            enabled: true,
                            on_change: Some("notify".into()),
                            ..Default::default()
                        },
                    );
                    state.runtime.publish(&state).await.unwrap();
                    seed_boot_status(&state, &id).await;
                    assert_eq!(state.instances.read().await[0].status, Status::Running);
                    if reverted_first {
                        state.instances.write().await[0].status = Status::Idle;
                        state.runtime.publish(&state).await.unwrap();
                        state.instances.write().await[0].status = Status::Running;
                    } else {
                        state.runtime.publish(&state).await.unwrap();
                        state.instances.write().await[0].status = Status::Idle;
                    }
                    state.runtime.publish(&state).await.unwrap();
                    state.runtime.work.drain().await;
                    let launches: Vec<_> = take_recorded_launches()
                        .into_iter()
                        .map(|l| (l.context.old_status, l.context.new_status))
                        .collect();
                    let live = if reverted_first {
                        (Status::Idle, Status::Running)
                    } else {
                        (Status::Running, Status::Idle)
                    };
                    assert_eq!(launches, [live], "reverted_first={reverted_first}");
                })
            })
            .await;
        }
    }

    /// Reattachment preserves the route attested by the actual original establishment.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_attests_the_observed_store_on_a_reused_acp_session() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let live =
                    test_support::managed_control_session(scope, "attested-reuse", "claude", None)
                        .await;
                let observed_store = live
                    .client
                    .establishment_projection()
                    .unwrap()
                    .receipt_snapshot()
                    .unwrap()
                    .store
                    .clone()
                    .expect("actual Native store observation");
                let id = live.id().to_owned();
                let sid = live.sid.clone();
                let original = load_profile_row("test", &id).unwrap();
                assert_eq!(
                    original
                        .agent_session_binding
                        .as_ref()
                        .and_then(|binding| binding.execution.as_ref()),
                    Some(&observed_store)
                );
                let binding = original.agent_session_binding.clone();
                let (listener, handoff) = prepare_managed_listener(scope);
                let (attached_state, reconciled_state) = tokio::sync::oneshot::channel();
                let attached = scope
                    .reconcile_after(live.client, |state, id| async move {
                        activate_managed_listener(handoff, &state).await;
                        attached_state
                            .send(state.clone())
                            .unwrap_or_else(|_| panic!("reconciled state receiver remains open"));
                        let project = state
                            .instances
                            .read()
                            .await
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .project_path
                            .clone();
                        state
                            .acp_supervisor
                            .attach(id.clone(), project.into(), Vec::new(), false, None)
                            .await
                            .unwrap();
                    })
                    .await;
                let state = reconciled_state.await.unwrap();
                assert_eq!(attached.selected_native_session(), sid);
                let row = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .clone();
                let durable = load_profile_row("test", &id).unwrap();
                for row in [&row, &durable] {
                    assert_eq!(row.acp_session_id.as_deref(), Some(sid.as_str()));
                    assert_eq!(row.agent_session_binding, binding);
                    assert_eq!(
                        row.agent_session_binding
                            .as_ref()
                            .and_then(|binding| binding.execution.as_ref()),
                        Some(&observed_store),
                        "reuse cannot replace the observed store with configuration"
                    );
                }
                listener.abort();
                _ = listener.await;
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn delayed_assignment_preserves_newer_choice_and_uncompleted_flow() {
        use crate::acp::establishment::{
            EstablishmentExpected, EstablishmentRecovery, EstablishmentRecoveryAction,
        };
        use crate::server::managed::with_managed;
        use crate::session::{ConversationProvenance, ResumeIntent};
        for case in [
            "use_other",
            "use_same",
            "cleared",
            "fork",
            "import_new",
            "import_same",
        ] {
            with_managed(|scope| {
                Box::pin(async move {
                    let mut publications = scope.state.acp_events_tx.subscribe();
                    let live = test_support::managed_control_session(
                        scope,
                        "delayed-assignment",
                        "claude",
                        None,
                    )
                    .await;
                    let state = live.state.clone();
                    let id = live.id().to_owned();
                    await_row(
                        &state,
                        &id,
                        Instance::launch_is_finalized,
                        "actual original creation finalizes before a newer user choice",
                    )
                    .await;
                    let submission = state.session_service.prompt_submission(&id).await;
                    drop(submission);
                    let original = load_profile_row("test", &id).unwrap();
                    let frame = observed_frame(&mut publications, &id, |event| {
                        matches!(
                            event,
                            Event::AcpSessionAssigned {
                                connection_ready: true,
                                ..
                            }
                        )
                    })
                    .await;
                    let original_epoch = live.client.lease.epoch();
                    assert_ne!(
                        frame.scope,
                        crate::acp::protocol::AcpEventScope::HistoryOnly
                    );
                    let gate = pause_assignment_listener_for_test(&id, frame.seq);
                    let listener = start_managed_listener(scope, &state).await;
                    state.acp_events_tx.send(frame).unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(5), gate.arrived)
                        .await
                        .unwrap()
                        .unwrap();
                    let storage =
                        Arc::new(crate::session::Storage::open_reference("test").unwrap());
                    let mut chosen = original.clone();
                    chosen.lifecycle_generation += 1;
                    match case {
                        "use_other" | "use_same" => {
                            let target = if case == "use_same" {
                                live.sid.clone()
                            } else {
                                "33333333-3333-4333-8333-333333333333".into()
                            };
                            chosen.resume_intent = ResumeIntent::Use(target.clone());
                            let mut pin = original.agent_session_binding.clone().unwrap();
                            pin.session_id = target;
                            pin.provenance = ConversationProvenance::Asserted;
                            chosen.resume_binding = Some(pin);
                            chosen.import_pending = Some(true);
                        }
                        "cleared" => {
                            let recovery = EstablishmentRecovery {
                                expected: EstablishmentExpected::capture(&chosen, &storage)
                                    .unwrap(),
                                action: EstablishmentRecoveryAction::Fresh,
                            };
                            chosen
                                .arm_acp_establishment(&storage, Some(&recovery))
                                .unwrap();
                        }
                        "fork" => {
                            let parent = "44444444-4444-4444-8444-444444444444".to_owned();
                            chosen.resume_intent = ResumeIntent::Fork {
                                from: parent.clone(),
                            };
                            chosen.fork_pending = Some(parent);
                            chosen.import_pending = Some(true);
                        }
                        "import_new" => {
                            chosen.acp_session_id =
                                Some("55555555-5555-4555-8555-555555555555".into());
                            chosen.import_pending = Some(true);
                        }
                        "import_same" => chosen.import_pending = Some(true),
                        _ => unreachable!(),
                    }
                    if case != "cleared" {
                        chosen.arm_acp_establishment(&storage, None).unwrap();
                    }
                    chosen.validate_acp_establishment(&storage).unwrap();
                    let disk = storage.clone();
                    let replacement = chosen.clone();
                    let disk_id = id.clone();
                    tokio::task::spawn_blocking(move || {
                        let _lifecycle = disk.acquire_instance_lifecycle_lock(&disk_id)?;
                        disk.update(|rows, _| {
                            *rows.iter_mut().find(|row| row.id == disk_id).unwrap() = replacement;
                            Ok(())
                        })
                    })
                    .await
                    .unwrap()
                    .unwrap();
                    let mut cached = chosen.clone();
                    cached.status = Status::Error;
                    cached.last_error.set("operation A failed".to_owned());
                    *state
                        .instances
                        .write()
                        .await
                        .iter_mut()
                        .find(|row| row.id == id)
                        .unwrap() = cached;
                    let before_effect = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    gate.release.send(()).unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(5), gate.applied)
                        .await
                        .unwrap()
                        .unwrap();
                    listener.abort();
                    _ = listener.await;
                    let cached = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    let durable = load_profile_row("test", &id).unwrap();
                    let observed_epoch = state
                        .acp_supervisor
                        .current_lease(&id)
                        .map(|lease| lease.epoch());
                    let restore = original.clone();
                    let restore_id = id.clone();
                    tokio::task::spawn_blocking(move || {
                        storage.update(|rows, _| {
                            *rows.iter_mut().find(|row| row.id == restore_id).unwrap() = restore;
                            Ok(())
                        })
                    })
                    .await
                    .unwrap()
                    .unwrap();
                    *state
                        .instances
                        .write()
                        .await
                        .iter_mut()
                        .find(|row| row.id == id)
                        .unwrap() = original;
                    for candidate in [&cached, &durable] {
                        assert_eq!(
                            candidate.acp_session_id, chosen.acp_session_id,
                            "{case}: no stale SID grant"
                        );
                        assert!(
                            chosen.conversation_state().matches(candidate),
                            "{case}: preserve newer choice"
                        );
                        assert_eq!(candidate.fork_pending, chosen.fork_pending, "{case}");
                        assert_eq!(candidate.import_pending, chosen.import_pending, "{case}");
                        assert_eq!(
                            candidate.lifecycle_generation, chosen.lifecycle_generation,
                            "{case}"
                        );
                        assert_eq!(
                            candidate.acp_establishment, chosen.acp_establishment,
                            "{case}"
                        );
                    }
                    assert_eq!(cached.status, Status::Error);
                    assert_eq!(cached.last_error, before_effect.last_error, "{case}");
                    assert_eq!(
                        observed_epoch,
                        Some(original_epoch),
                        "same original epoch does not authorize a different physical context"
                    );
                })
            })
            .await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn real_attach_commits_pending_fork_and_same_sid_import_without_reseeding_history() {
        use crate::server::managed::with_managed;
        for fork in [false, true] {
            with_managed(|scope| Box::pin(async move {
                let project = scope.tempdir();
                let native_store = project.path().join("native-store");
                std::fs::create_dir(&native_store).unwrap();
                scope.save_environment(&["CLAUDE_CONFIG_DIR"]);
                std::env::set_var("CLAUDE_CONFIG_DIR", &native_store);
                let parent = uuid::Uuid::new_v4().to_string();
                let child = uuid::Uuid::new_v4().to_string();
                let source_sid = parent.clone();
                let source_cwd = project.path().to_path_buf();
                let source_transcripts = native_store.join("projects").join("managed-native");
                std::fs::create_dir_all(&source_transcripts).unwrap();
                let (source_config, _source_native) = scope.native_peer(
                    project.path().into(), "claude", "claude", move |request| {
                        Some(match request["method"].as_str().unwrap() {
                            "initialize" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                                "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}),
                            "session/new" => {
                                std::fs::write(
                                    source_transcripts.join(format!("{source_sid}.jsonl")),
                                    format!("{}\n", serde_json::json!({
                                        "type":"system","subtype":"init","sessionId":source_sid,"cwd":source_cwd,
                                    })),
                                ).unwrap();
                                serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                                    "result":{"sessionId":source_sid}})
                            }
                            "session/cancel" => return None,
                            method => panic!("unexpected original Native method: {method}"),
                        })
                    },
                );
                let original = scope.spawn(source_config, "attach-source").await.unwrap();
                original.ready().await;
                let selected = if fork { child.clone() } else { parent.clone() };
                let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
                let (config, native) = scope.native_peer(
                    project.path().into(), "claude", "claude", move |request| {
                        Some(match request["method"].as_str().unwrap() {
                            "initialize" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                                "result":{"protocolVersion":1,"agentCapabilities":{
                                    "loadSession":true,"sessionCapabilities":{"fork":{}}}}}),
                            "session/load" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                            "session/fork" => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                                "result":{"sessionId":child}}),
                            "session/prompt" => { sent.send(request.clone()).unwrap(); return None; }
                            "session/cancel" => return None,
                            method => panic!("unexpected Native method: {method}"),
                        })
                    },
                );
                let mut client = if fork {
                    scope.fork_after(original, config, "attach-pending-context").await
                } else {
                    scope.import_after(original, config, "attach-pending-context").await
                };
                client.ready().await;
                let id = client.id.clone();
                let owner = client.connected_runner();
                assert_eq!(client.selected_native_session(), selected);
                use axum::response::IntoResponse;
                let state = client.app_state();
                let response = crate::server::api::acp_prompt(
                    axum::extract::State(state.clone()), axum::extract::Path(id.clone()),
                    axum::http::HeaderMap::new(),
                    Ok(axum::Json(crate::acp::protocol::PromptRequest {
                        text: "original explicit request".into(), attachments: Vec::new(),
                        prompt_id: None, no_revive: false, queued_prompt_id: None,
                        recovery_expected: None,
                    })),
                ).await.into_response();
                assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
                let request = tokio::time::timeout(std::time::Duration::from_secs(10), prompts.recv())
                    .await.unwrap().unwrap();
                native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":selected,"update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"history before daemon restart"}}}})).await;
                native.send(serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                    "result":{"stopReason":"end_turn"}})).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !matches!(client.next_event().await.unwrap(), Event::Stopped { .. }) {}
                }).await.unwrap();
                let original_inputs = native.requests();
                for round in 0..2 {
                    client = scope.adopt(client, false).await;
                    client.ready().await;
                    let state = client.app_state();
                    let cached = state.instances.read().await.iter().find(|row| row.id == id).unwrap().clone();
                    let durable = load_profile_row("test", &id).unwrap();
                    for row in [&cached, &durable] {
                        assert_eq!(row.acp_session_id.as_deref(), Some(selected.as_str()), "round {round}");
                        assert!(row.fork_pending.is_none(), "never fork the parent twice");
                        assert!(row.import_pending.is_none(), "never seed imported history twice");
                    }
                    let history = state.acp_event_store.replay_from(&id, 0).unwrap();
                    assert_eq!(history.iter().filter(|stored| matches!(stored.event.as_ref(),
                        Event::UserPromptSent { text, .. } if text == "original explicit request"
                    )).count(), 1, "round {round}: retain actual user request");
                    assert_eq!(history.iter().filter(|stored| matches!(stored.event.as_ref(),
                        Event::AgentMessageChunk { text, .. } if text == "history before daemon restart"
                    )).count(), 1, "round {round}: retain actual output without replay duplicates");
                    assert_eq!(client.connected_runner(), owner);
                    for method in ["session/new", "session/load", "session/fork", "session/prompt"] {
                        assert_eq!(native.requests().iter().filter(|seen| seen.as_str() == method).count(),
                            original_inputs.iter().filter(|seen| seen.as_str() == method).count(),
                            "round {round}: attach does not repeat {method}");
                    }
                }
            })).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stale_sidebar_observation_cannot_replace_a_later_native_failure() {
        use crate::server::managed::with_managed;

        with_managed(|scope| {
            Box::pin(async move {
                let state = scope.state.clone();
                let listener = start_managed_listener(scope, &state).await;
                let mut live =
                    test_support::managed_control_session(scope, "stale-sidebar", "claude", None)
                        .await;
                let id = live.id().to_owned();
                let first = live.start_prompt("the original completed input").await;
                live.finish_prompt(&first, None).await;
                await_row(
                    &state,
                    &id,
                    |row| row.status == Status::Idle,
                    "the first actual Native result reaches the sidebar",
                )
                .await;
                let mut observation = folded_sidebar_observation(&state.session_service, &id)
                    .await
                    .expect("actual qualified completed Native observation");
                assert_eq!(observation.status, Status::Idle);
                let frontier = state
                    .session_service
                    .fold_control_state(&id)
                    .await
                    .unwrap()
                    .last_seq;

                let failed = live.start_prompt("a distinct later input fails").await;
                live.finish_prompt(&failed, Some("internal_error")).await;
                let failure = await_row(
                    &state,
                    &id,
                    |row| row.status == Status::Error,
                    "the later real Native failure reaches the sidebar before the old commit",
                )
                .await;
                assert!(
                    state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .unwrap()
                        .last_seq
                        > frontier
                );
                assert!(live.client.connection_ready());
                assert!(live.client.connection_unavailable().is_none());
                let namespace = state.profile_namespace.read().await;
                let mut rows = state.instances.write().await;
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                let applied = observation.try_apply(&id, row, |row, _, captured| {
                    let _ = apply_status_seed(row, captured.status, &state.status_tx);
                    Ok(())
                });
                assert_eq!(
                    row.status,
                    Status::Error,
                    "the old Idle observation cannot overwrite a later same-owner Native failure"
                );
                assert_eq!(row.last_error, failure.last_error);
                assert!(
                    applied.is_none(),
                    "a changed control frontier refuses the old observation"
                );
                drop(rows);
                drop(namespace);
                listener.abort();
                _ = listener.await;
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn owned_channel_ready_heals_only_the_current_identity_fenced_connection_error() {
        use crate::server::managed::with_managed;
        const TEST_NAME: &str = "server::acp_events::tests::owned_channel_ready_heals_only_the_current_identity_fenced_connection_error";
        for condition in [
            "ready",
            "sticky_loss",
            "superseded",
            "operation_error",
            "retry_ready",
        ] {
            with_managed(|scope| {
                Box::pin(async move {
                    let inspection = scope.inspect_next_runner(TEST_NAME);
                    let initial_state = scope.state.clone();
                    let initial_listener = start_managed_listener(scope, &initial_state).await;
                    let mut live = test_support::managed_control_session(
                        scope,
                        "ready-repair",
                        "claude",
                        None,
                    )
                    .await;
                    let (attached_state, reconciled_state) = tokio::sync::oneshot::channel();
                    let id = live.id().to_owned();
                    let original = load_profile_row("test", &id).unwrap();
                    let owner = live.client.connected_runner();
                    let original_receipt = live
                        .client
                        .establishment_projection()
                        .unwrap()
                        .receipt_snapshot()
                        .unwrap();
                    let request = live
                        .start_prompt("original operation before control loss")
                        .await;
                    await_row(
                        &live.state,
                        &id,
                        |row| row.status == Status::Running,
                        "the original Native input reaches the sidebar before its result",
                    )
                    .await;
                    live.finish_prompt(
                        &request,
                        (condition == "operation_error").then_some("internal_error"),
                    )
                    .await;
                    let terminal = await_row(
                        &live.state,
                        &id,
                        |row| matches!(row.status, Status::Idle | Status::Error),
                        "the original Native result reaches the sidebar before control loss",
                    )
                    .await;
                    assert_eq!(
                        terminal.status,
                        if condition == "operation_error" {
                            Status::Error
                        } else {
                            Status::Idle
                        },
                        "{condition}"
                    );
                    let folded = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        loop {
                            if let Some(status) =
                                folded_sidebar_status(&live.state.session_service, &id).await
                            {
                                break status;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("the fenced original sidebar becomes observable");
                    assert_eq!(
                        folded,
                        if condition == "operation_error" {
                            Status::Error
                        } else {
                            Status::Idle
                        },
                        "the original Native turn, not establishment metadata, owns the sidebar"
                    );
                    let native_requests = live.native.requests();
                    initial_listener.abort();
                    _ = initial_listener.await;
                    let mut publications = live.client.subscribe_publications();
                    let (loss_gate, original_drain, loss_published) = scope.gate();
                    live.client
                        .actual()
                        .gate_connection_loss_publication(loss_gate);
                    inspection.query("close-control").await;
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while live.client.connection_unavailable().is_none() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("actual daemon control EOF becomes observable");
                    assert_eq!(
                        live.client.connection_unavailable().unwrap().source,
                        crate::acp::state::AcpConnectionSource::Control
                    );
                    let loss = observed_frame(&mut publications, &id, |event| {
                        matches!(
                            event,
                            Event::AcpConnectionUnavailable {
                                source: crate::acp::state::AcpConnectionSource::Control,
                                ..
                            }
                        )
                    })
                    .await;
                    assert!(loss.availability_denial);
                    assert_eq!(loss.native_origin.unwrap().owner, owner);
                    assert_eq!(loss.native_subject.unwrap().owner, owner);
                    assert_eq!(loss.worker_generation, Some(live.client.lease.epoch()));
                    tokio::time::timeout(std::time::Duration::from_secs(10), loss_published)
                        .await
                        .unwrap()
                        .expect("the original loss publishes before recovery");
                    let folded = live
                        .state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .unwrap();
                    assert_eq!(
                        folded.connection_unavailable,
                        live.client.connection_unavailable(),
                        "the current original connection retains its actual Control loss"
                    );
                    assert_eq!(
                        folded.sidebar_status(),
                        Status::Error,
                        "the actual Control loss denies current input"
                    );
                    seed_acp_statuses(live.state.clone()).await.await.unwrap();
                    let failed = await_row(
                        &live.state,
                        &id,
                        |row| row.status == Status::Error,
                        "qualified actual control loss seeds the connection Error",
                    )
                    .await;
                    let error_baseline = failed.last_error.clone();
                    assert!(original_drain.release());
                    let gate = assignment_listener_gate_for_test(&id, None);
                    let (listener, handoff) = prepare_managed_listener(scope);
                    let attached = scope
                        .reconcile_after(live.client, |state, id| async move {
                            activate_managed_listener(handoff, &state).await;
                            attached_state
                                .send((state.clone(), state.acp_events_tx.subscribe()))
                                .unwrap_or_else(|_| {
                                    panic!("reconciled state receiver remains open")
                                });
                            {
                                let mut rows = state.instances.write().await;
                                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                                assert_eq!(row.source_profile, failed.source_profile);
                                assert_eq!(row.created_at, failed.created_at);
                                assert_eq!(row.lifecycle_generation, failed.lifecycle_generation);
                                assert!(row.conversation_state().matches(&failed));
                                assert_eq!(row.acp_establishment, failed.acp_establishment);
                                row.merge_runtime_from_reload(&failed);
                            }
                            if condition == "retry_ready" {
                                RetryStartingGuard::begin(
                                    &state,
                                    &id,
                                    RetryOrigin::Error,
                                    NO_LAUNCH,
                                )
                                .await
                                .expect("the connection Error starts")
                                .disarm();
                            }
                            let project = state
                                .instances
                                .read()
                                .await
                                .iter()
                                .find(|row| row.id == id)
                                .unwrap()
                                .project_path
                                .clone();
                            state
                                .acp_supervisor
                                .attach(id, project.into(), Vec::new(), false, None)
                                .await
                                .unwrap();
                        })
                        .await;
                    let (state, mut attached_publications) = reconciled_state.await.unwrap();
                    let attached_receipt = attached
                        .establishment_projection()
                        .unwrap()
                        .receipt_snapshot()
                        .unwrap();
                    assert_eq!(attached_receipt.owner, original_receipt.owner);
                    assert_eq!(attached_receipt.attempt, original_receipt.attempt);
                    assert_eq!(attached.connected_runner(), owner);
                    let timeout = std::time::Duration::from_secs(10);
                    tokio::time::timeout(timeout, gate.arrived)
                        .await
                        .unwrap()
                        .unwrap();
                    let assignment = observed_frame(&mut attached_publications, &id, |event| {
                        matches!(
                            event,
                            Event::AcpSessionAssigned {
                                connection_ready: true,
                                ..
                            }
                        )
                    })
                    .await;
                    assert!(assignment.seq > loss.seq);
                    assert_eq!(assignment.worker_generation, Some(attached.lease.epoch()));
                    assert_eq!(
                        assignment.scope,
                        crate::acp::protocol::AcpEventScope::HistoryOnly,
                        "read-only attach does not create an Original constructor observation"
                    );
                    // Assignment usability precedes the final SDK capability publication.
                    // Finish that real frontier before pausing and taking a fenced seed.
                    let capabilities = observed_frame(&mut attached_publications, &id, |event| {
                        matches!(event, Event::PromptCapabilities { .. })
                    })
                    .await;
                    assert_eq!(capabilities.worker_generation, Some(attached.lease.epoch()));
                    assert!(attached.connection_ready());
                    assert!(attached.connection_unavailable().is_none());
                    assert_eq!(
                        state
                            .instances
                            .read()
                            .await
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .status,
                        if condition == "retry_ready" {
                            Status::Starting
                        } else {
                            Status::Error
                        }
                    );
                    let drain_pause = attached.pause_drain().await;
                    if condition == "sticky_loss" {
                        live.native.close_stdout().await;
                        tokio::time::timeout(timeout, async {
                            while attached.connection_unavailable().is_none() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .expect("real Native EOF precedes the current-availability refresh");
                    } else if condition == "superseded" {
                        let disk_id = id.clone();
                        tokio::task::spawn_blocking(move || {
                            crate::session::Storage::open_reference("test")
                                .unwrap()
                                .update(|rows, _| {
                                    rows.iter_mut()
                                        .find(|row| row.id == disk_id)
                                        .unwrap()
                                        .lifecycle_generation += 1;
                                    Ok(())
                                })
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        state
                            .instances
                            .write()
                            .await
                            .iter_mut()
                            .find(|row| row.id == id)
                            .unwrap()
                            .lifecycle_generation += 1;
                    }
                    gate.release.send(()).unwrap();
                    tokio::time::timeout(timeout, gate.applied)
                        .await
                        .unwrap()
                        .unwrap();
                    // The delayed assignment is history, not fresh readiness authority.
                    // Refresh through the actual current actor at this receive frontier.
                    seed_acp_statuses(state.clone()).await.await.unwrap();
                    let row = state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone();
                    listener.abort();
                    _ = listener.await;
                    if condition == "superseded" {
                        let restore = original.clone();
                        let restore_id = id.clone();
                        tokio::task::spawn_blocking(move || {
                            crate::session::Storage::open_reference("test")
                                .unwrap()
                                .update(|rows, _| {
                                    *rows.iter_mut().find(|row| row.id == restore_id).unwrap() =
                                        restore;
                                    Ok(())
                                })
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        *state
                            .instances
                            .write()
                            .await
                            .iter_mut()
                            .find(|row| row.id == id)
                            .unwrap() = original;
                    }
                    assert_eq!(
                        row.status,
                        match condition {
                            "ready" => Status::Idle,
                            "retry_ready" => Status::Starting,
                            _ => Status::Error,
                        },
                        "{condition}"
                    );
                    assert_eq!(row.last_error, error_baseline, "{condition}");
                    assert_eq!(
                        live.native.requests(),
                        native_requests,
                        "same-owner reattachment must not repeat Native input"
                    );
                    if condition == "retry_ready" {
                        assert!(state.retry_starting.lock().unwrap().contains_key(&id));
                    }
                    if matches!(condition, "ready" | "retry_ready") {
                        let folded = state.session_service.fold_control_state(&id).await.unwrap();
                        assert!(folded.connection_ready && folded.connection_unavailable.is_none());
                        assert_eq!(folded.sidebar_status(), Status::Idle);
                        assert_eq!(folded.native_availability.unwrap().0, loss.seq);
                        assert_eq!(folded.sidebar_observation_seq, loss.seq);
                        assert_eq!(state.acp_supervisor.running_identity(&id), owner);
                    }
                    drop(drain_pause);
                })
            })
            .await;
        }
    }
    type ManagedListenerHandoff =
        tokio::sync::oneshot::Sender<(Arc<AppState>, tokio::sync::oneshot::Sender<()>)>;

    fn prepare_managed_listener(
        scope: &mut crate::server::managed::ManagedScope,
    ) -> (crate::server::managed::ManagedTask, ManagedListenerHandoff) {
        let (handoff, state) =
            tokio::sync::oneshot::channel::<(Arc<AppState>, tokio::sync::oneshot::Sender<()>)>();
        let listener = scope.spawn_helper(async move {
            if let Ok((state, subscribed)) = state.await {
                let listener = acp_event_listener(state);
                _ = subscribed.send(());
                listener.await;
            }
        });
        (listener, handoff)
    }

    async fn activate_managed_listener(handoff: ManagedListenerHandoff, state: &Arc<AppState>) {
        let (subscribed, ready) = tokio::sync::oneshot::channel();
        handoff
            .send((state.clone(), subscribed))
            .unwrap_or_else(|_| panic!("managed listener awaits its actual AppState"));
        tokio::time::timeout(std::time::Duration::from_secs(10), ready)
            .await
            .expect("the new listener subscribes")
            .expect("managed listener acknowledges subscription");
    }

    async fn start_managed_listener(
        scope: &mut crate::server::managed::ManagedScope,
        state: &Arc<AppState>,
    ) -> crate::server::managed::ManagedTask {
        let (listener, handoff) = prepare_managed_listener(scope);
        activate_managed_listener(handoff, state).await;
        listener
    }

    /// Poll the session row until `want` holds, bounded so a failure reports the reason.
    async fn await_row(
        state: &AppState,
        id: &str,
        want: fn(&Instance) -> bool,
        why: &str,
    ) -> Instance {
        for _ in 0..500 {
            let row = state
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == id)
                .cloned();
            if let Some(row) = row.filter(want) {
                return row;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        panic!("{why}");
    }

    /// A tool title is agent-authored text (Claude's Bash reporter uses the
    /// full command), so an inline credential must never reach the log.
    #[test]
    fn approval_request_log_carries_the_call_id_and_never_the_title() {
        let frame = AcpBroadcastFrame::from_qualified(
            "sess1".into(),
            1,
            Arc::new(crate::acp::Event::ApprovalRequested {
                approval: crate::acp::approvals::Approval {
                    nonce: crate::acp::approvals::Nonce("n1".into()),
                    tool_call: crate::acp::state::ToolCall {
                        prompt: None,
                        id: "call-7".into(),
                        name: "curl -H 'Authorization: Bearer SECRET_SENTINEL_9f3'".into(),
                        kind: "execute".into(),
                        args_preview: String::new(),
                        started_at: crate::time::Timestamp::now(),
                        parent_tool_call_id: None,
                        memory_recall: None,
                        tool_presentation: None,
                        diffs: Vec::new(),
                    },
                    destructive: false,
                    options: Vec::new(),
                    choice: false,
                    plan: None,
                    requested_at: crate::time::Timestamp::now(),
                    resolved: None,
                },
            }),
            &crate::acp::event_sender::EventMetadata::history(),
            None,
            None,
            None,
        );
        let out = test_support::capture_log(|| log_frame(&frame));
        assert!(out.contains("approval requested"), "{out}");
        assert!(out.contains("call=call-7"), "{out}");
        assert!(out.contains("kind=execute"), "{out}");
        assert!(!out.contains("SECRET_SENTINEL_9f3"), "{out}");
    }

    /// A failed one-shot's message is its last stderr/stdout line, which can echo
    /// prompt text or credentials; the warning must name the outcome only.
    #[test]
    fn smart_rename_failure_log_never_carries_child_output() {
        use crate::server::smart_rename::SmartRenameError;
        let cases = [
            (
                Err(SmartRenameError::Failed(
                    "`claude` failed: token=SECRET_SENTINEL_c41".into(),
                )),
                "smart rename failed",
            ),
            (Err(SmartRenameError::TimedOut), "smart rename timed out"),
            (
                Err(SmartRenameError::Skipped("Session not found".into())),
                "smart rename skipped",
            ),
        ];
        for (result, expected) in cases {
            let out = test_support::capture_log(|| log_smart_rename_outcome("sess1", &result));
            assert!(out.contains(expected), "{out}");
            assert!(out.contains("session=sess1"), "{out}");
            assert!(!out.contains("SECRET_SENTINEL_c41"), "{out}");
        }
        let out = test_support::capture_log(|| log_smart_rename_outcome("sess1", &Ok(())));
        assert!(out.is_empty(), "{out}");
    }

    fn approval_requested(nonce: &str) -> crate::acp::state::Event {
        crate::acp::state::Event::ApprovalRequested {
            approval: crate::acp::approvals::Approval {
                nonce: crate::acp::approvals::Nonce(nonce.into()),
                tool_call: crate::acp::state::ToolCall {
                    prompt: None,
                    id: format!("call-{nonce}"),
                    name: "Bash".into(),
                    kind: "execute".into(),
                    args_preview: String::new(),
                    started_at: crate::time::Timestamp::now(),
                    parent_tool_call_id: None,
                    memory_recall: None,
                    tool_presentation: None,
                    diffs: Vec::new(),
                },
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        }
    }

    fn approval_resolved(nonce: &str) -> crate::acp::state::Event {
        crate::acp::state::Event::ApprovalResolved {
            nonce: crate::acp::approvals::Nonce(nonce.into()),
            decision: crate::acp::approvals::ApprovalDecision::Allow,
        }
    }

    /// Record an event as the sink does: the store first, then the live fold.
    fn record_and_fold(state: &AppState, id: &str, seq: u64, event: &crate::acp::state::Event) {
        let metadata = EventMetadata::history();
        state
            .acp_event_store
            .record(id, seq, event, &metadata)
            .expect("record");
        state
            .acp_control_cache
            .apply_if_cached(id, seq, event, &metadata);
    }

    /// Poll the cold cache until the helper's initial fold lands. The predicate,
    /// not a fixed sleep, decides when the request is captured, and the deadline
    /// bounds a failed capture.
    async fn await_hydrated(state: &AppState, id: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !state.acp_control_cache.is_hydrated(id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the response window never hydrated the fold"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A session a delayed push can still reach: listed, not trashed, worker running.
    async fn live_window_session(state: &AppState, title: &str) -> String {
        let mut row = Instance::new(title, "/tmp/aoe-response-window");
        row.runtime = crate::session::View::Structured;
        let id = row.id.clone();
        state.instances.write().await.push(row);
        let lease = state.acp_supervisor.test_hold_starting(&id);
        state.acp_supervisor.test_finish_starting(&lease);
        assert_eq!(
            state.acp_supervisor.worker_state(&id).await,
            crate::daemon::AcpWorkerState::Running,
            "the fixture's worker must be running"
        );
        id
    }

    /// The window must judge the request it was scheduled for, and it must re-read
    /// the fold after the wait: A answered during the wait is suppressed while B,
    /// still pending, still delivers.
    #[tokio::test]
    async fn response_window_rechecks_an_approval_answered_during_the_wait() {
        use crate::acp::approvals::Nonce;

        let state = test_support::build_test_app_state(vec![]);
        let id = live_window_session(&state, "window approval").await;
        state
            .acp_event_store
            .record(&id, 1, &approval_requested("a"), &replay_fixture_metadata())
            .expect("record");
        state
            .acp_event_store
            .record(&id, 2, &approval_requested("b"), &replay_fixture_metadata())
            .expect("record");
        assert!(!state.acp_control_cache.is_hydrated(&id));

        let a = Nonce("a".into());
        let state_for_task = state.clone();
        let id_for_task = id.clone();
        let waiting = tokio::spawn(async move {
            response_window_allows(
                &state_for_task,
                &id_for_task,
                Duration::from_secs(1),
                PendingRequest::Approval(&a),
            )
            .await
        });
        await_hydrated(&state, &id).await;
        record_and_fold(&state, &id, 3, &approval_resolved("a"));
        assert!(
            !waiting.await.expect("task"),
            "an answer during the window must suppress the push"
        );

        let b = Nonce("b".into());
        let pending = response_window_allows(
            &state,
            &id,
            Duration::from_millis(20),
            PendingRequest::Approval(&b),
        )
        .await;
        assert!(pending, "still-pending approval was suppressed");

        let answered = Nonce("answered".into());
        let immediate = response_window_allows(
            &state,
            &id,
            Duration::ZERO,
            PendingRequest::Approval(&answered),
        )
        .await;
        assert!(immediate, "0 must deliver without waiting or checking");
    }

    /// A failed log read must not read as an answered request: the push is kept
    /// instead of silently dropped, and the empty fold is not cached.
    #[tokio::test]
    async fn an_unreadable_fold_after_the_window_still_delivers() {
        use crate::acp::approvals::Nonce;

        let state = test_support::build_test_app_state(vec![]);
        let id = live_window_session(&state, "window unreadable").await;
        state
            .acp_event_store
            .record(&id, 1, &approval_requested("a"), &replay_fixture_metadata())
            .expect("record");
        assert!(!state.acp_control_cache.is_hydrated(&id));

        let a = Nonce("a".into());
        state.acp_event_store.test_set_unavailable(true);
        let delivers = response_window_allows(
            &state,
            &id,
            Duration::from_millis(20),
            PendingRequest::Approval(&a),
        )
        .await;
        state.acp_event_store.test_set_unavailable(false);
        assert!(
            delivers,
            "an unreadable log must not suppress the unanswered approval"
        );
        assert!(
            !state.acp_control_cache.is_hydrated(&id),
            "a failed fold must not be cached as an empty log"
        );
    }
}
