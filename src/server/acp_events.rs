//! The ACP event listener: turning agent events into session status,
//! unread marks, and stored session ids.

use crate::server::push::{publish_boot_seed, publish_status_change, StatusChange};
use crate::session::Instance;
use crate::session::Status;
use anyhow::Context as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, RwLock};

use super::state::{instance_lock_in, AppState};
#[cfg(test)]
pub(crate) use crate::acp::startup_claim::retry_test_gate;
use crate::acp::startup_claim::StartupErrorClaim;
pub(crate) use crate::acp::startup_claim::{RetryAttempt, RetryOrigin, RetryStarting};
use crate::acp::state::Event;
use crate::server::{acp_ws, api};

#[cfg(test)]
struct AssignmentPause {
    session_id: String,
    seq: Option<u64>,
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
    let (arrived, arrival) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (applied, application) = tokio::sync::oneshot::channel();
    let mut pending = ASSIGNMENT_PAUSE.lock().unwrap();
    assert!(pending.is_none(), "another assignment gate is installed");
    *pending = Some(AssignmentPause {
        session_id: session_id.to_owned(),
        seq,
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
            let _ = applied.send(());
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
                && matches!(
                    frame.event.as_ref(),
                    crate::acp::Event::AcpSessionAssigned { .. }
                )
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
    let _ = pause.arrived.send(());
    let _ = pause.release.await;
    ack
}

#[cfg(test)]
static KEPT_CHANGE_PAUSE: std::sync::Mutex<Option<AssignmentPause>> = std::sync::Mutex::new(None);

/// Pauses the next kept-change or turn-end write for `session_id` after its profile is captured.
#[cfg(test)]
pub(crate) fn kept_change_gate_for_test(session_id: &str) -> AssignmentListenerGate {
    let (arrived, arrival) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (applied, application) = tokio::sync::oneshot::channel();
    *KEPT_CHANGE_PAUSE.lock().unwrap() = Some(AssignmentPause {
        session_id: session_id.to_owned(),
        seq: None,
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

/// Parks the next blocking kept-change or queued-assignment write for a session before it opens
/// its store.
#[cfg(test)]
pub(crate) struct KeptWriteGate {
    pub(crate) entered: tokio::sync::oneshot::Receiver<()>,
    pub(crate) resume: std::sync::mpsc::Sender<()>,
    /// Whether the write landed; closed without a value by a write that does not report one.
    pub(crate) done: tokio::sync::oneshot::Receiver<bool>,
}

#[cfg(test)]
struct KeptWritePause {
    session_id: String,
    entered: tokio::sync::oneshot::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
    done: tokio::sync::oneshot::Sender<bool>,
}

#[cfg(test)]
static KEPT_WRITE_PAUSE: std::sync::Mutex<Option<KeptWritePause>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn kept_write_gate_for_test(session_id: &str) -> KeptWriteGate {
    let (entered, entry) = tokio::sync::oneshot::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    let (done, finished) = tokio::sync::oneshot::channel();
    *KEPT_WRITE_PAUSE.lock().unwrap() = Some(KeptWritePause {
        session_id: session_id.to_owned(),
        entered,
        resume: resumed,
        done,
    });
    KeptWriteGate {
        entered: entry,
        resume,
        done: finished,
    }
}

#[cfg(test)]
fn pause_kept_write_for_test(id: &str) -> Option<tokio::sync::oneshot::Sender<bool>> {
    let pause = {
        let mut pending = KEPT_WRITE_PAUSE.lock().unwrap();
        pending.take_if(|pause| pause.session_id == id)
    }?;
    let _ = pause.entered.send(());
    let _ = pause
        .resume
        .recv_timeout(std::time::Duration::from_secs(10));
    Some(pause.done)
}

#[cfg(test)]
async fn pause_kept_change_for_test(id: &str) -> AssignmentApplicationAck {
    let pause = {
        let mut pending = KEPT_CHANGE_PAUSE.lock().unwrap();
        if pending.as_ref().is_some_and(|pause| pause.session_id == id) {
            pending.take()
        } else {
            None
        }
    };
    let Some(pause) = pause else {
        return AssignmentApplicationAck(None);
    };
    let ack = AssignmentApplicationAck(Some(pause.applied));
    let _ = pause.arrived.send(());
    let _ = pause.release.await;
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
            read = state.session_service.try_fold_control_state(session_id) => read,
            _ = state.runtime.work.shutdown.cancelled() => return false,
        };
        if let Some(fold) = read {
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
    // Any identity change may be among the skipped frames. Before the first await, so a launch
    // of any row reads the event log however long the recovery of another one takes.
    state.unstored_session_changes.note_lag(skipped);
    tracing::warn!(
        target: "acp.event_listener",
        skipped,
        "broadcast lagged; status and acp_session_id may briefly desync"
    );
    for id in deferred_sessions_past_boot(state).await {
        seed_boot_status(state, &id).await;
    }
    let recovered = recover_structured_unread_after_lag(
        &state.profile_namespace,
        &state.instances,
        &state.session_service,
        &state.instance_locks,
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
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let sent = state.acp_events_tx.subscribe();
    let rx = state.acp_events_tx.subscribe();
    state
        .unstored_session_changes
        .watch(sent, state.acp_events_capacity);
    listen_to_acp_events(state, rx)
}

async fn listen_to_acp_events(
    state: Arc<AppState>,
    mut rx: tokio::sync::broadcast::Receiver<super::AcpBroadcastFrame>,
) {
    loop {
        state.unstored_session_changes.note_handled();
        let received = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => return,
            frame = rx.recv() => frame,
        };
        let frame = match received {
            Ok(f) => {
                state.unstored_session_changes.note_received(&f);
                f
            }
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

        // Retract resolved approvals on every device.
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
        // a reattached worker) carries none and is rebuilt from the log. A
        // startup error whose write failed is substituted by the sink and
        // never reaches the log, so the frame itself says Error.
        let status_policy = status_policy(frame.event.as_ref());
        let status_update = match (status_policy, frame.event.as_ref()) {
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
        let acp_change = match derive_acp_session_change(frame.event.as_ref()) {
            Some(AcpSessionChange::Assigned(id)) => {
                if boot_seed_head(&state.boot_seeds, &frame.session_id)
                    .is_some_and(|head| frame.seq > head)
                {
                    seed_boot_status(&state, &frame.session_id).await;
                }
                persist_assigned_observation(&state, &frame, id, false).await;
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
        if boot_seed_head(&state.boot_seeds, &frame.session_id).is_some_and(|head| frame.seq > head)
        {
            seed_boot_status(&state, &frame.session_id).await;
        }
        // A profile rename must not move the row between capturing its profile and keeping the
        // change for it.
        let _namespace = match &acp_change {
            Some(_) => Some(state.profile_namespace.read().await),
            None => None,
        };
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
        // worker's queued identity frame lands after the stop has committed. It
        // keeps its id for a later resume but must not wake the stopped row.
        let live_worker = match (frame.worker_generation, &acp_change) {
            (Some(generation), Some(_)) => {
                state
                    .acp_supervisor
                    .is_current_worker_generation(&frame.session_id, generation)
                    .await
            }
            _ => true,
        };

        let mut canonical_changed = false;
        // Acquire `instances` once for both branches. Releases before
        // the (potentially blocking) sessions.json save.
        let (profile_to_save, unread, idle_stamp) = {
            let mut instances = state.instances.write().await;
            let Some(inst) = instances.iter_mut().find(|i| i.id == frame.session_id) else {
                continue;
            };
            if !inst.is_structured() {
                continue;
            }
            // Check while holding the instance lock: teardown removes the worker
            // before clearing this field, so either this write happens first and
            // is cleared, or the stale generation is rejected.
            //
            // This awaits the supervisor's `workers` mutex with the `instances`
            // write lock held. That ordering is only safe while `Supervisor`
            // never reaches for `instances`; give it a path that does and this
            // becomes a lock cycle.
            if let Some((capable, generation)) = load_session_capability {
                if state
                    .acp_supervisor
                    .is_current_worker_generation(&frame.session_id, generation)
                    .await
                    && inst.acp_load_session_capable != Some(capable)
                {
                    inst.acp_load_session_capable = Some(capable);
                    canonical_changed = true;
                }
            }

            // Snapshotting around the call is exactly "the transition
            // `apply_status_intent` actually applied": it assigns `status` in
            // one place and every rejected or no-op path (the trashed /
            // Deleting / Creating guard, the Stopped guard, the ineligible
            // HealError guard, `status == target`) leaves it untouched. We hold
            // the write lock across both reads, so nothing else can move it in
            // between. A future refactor that makes `apply_status_intent`
            // assign `status` more than once has to revisit this.
            let old_status = inst.status;
            let idle_before = inst.last_idle_at;
            let retired = state.acp_supervisor.retired_through(&inst.id);
            let rolled_back_failure = live_worker
                && status_update.is_some_and(|(_, projected)| {
                    take_rolled_back_retry(
                        &state.retry_starting,
                        &inst.id,
                        frame.seq,
                        projected,
                        retired,
                    )
                });
            if rolled_back_failure {
                report_failure_after_rollback(inst, &state.status_tx);
            } else if let Some((policy, projected)) = status_update.filter(|_| {
                live_worker
                    && !retired_before_retry(&state.retry_starting, inst, frame.seq, retired)
            }) {
                let projected = state.access_requests.hold(&inst.id, projected);
                apply_status_intent(inst, policy, projected, &state.status_tx);
                settle_retry_starting(&state.retry_starting, inst, old_status);
            }
            canonical_changed |= old_status != inst.status;
            let unread = should_mark_acp_unread(inst, old_status, crate::session::unread_enabled());
            let prior = inst.acp_session_id.clone();
            // An admission that ran ahead of this listener recorded it from the event log.
            let unrecorded = inst.acp_change_seq < Some(frame.seq);
            let profile_to_save = apply_acp_session_change(
                inst,
                &frame.session_id,
                acp_change.as_ref().filter(|_| unrecorded),
                false,
                live_worker,
            );
            canonical_changed |= profile_to_save.is_some();
            let profile_to_save =
                profile_to_save.map(|profile| (profile, inst.lifecycle_generation, prior));
            let idle_stamp = inst
                .last_idle_at
                .filter(|_| inst.last_idle_at != idle_before);
            (profile_to_save, unread, idle_stamp)
        };
        if canonical_changed {
            state.note_row_mutation();
        }
        // Turn-end helpers acquire the same per-session lock.
        if unread {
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
        // in-memory value until it lands. Both write to the profile that holds the row once a
        // profile rename is out of the way.
        #[cfg(test)]
        let _turn_end = match acp_change {
            None if unread || idle_stamp.is_some() => {
                Some(pause_kept_change_for_test(&frame.session_id).await)
            }
            _ => None,
        };
        if unread {
            let _turn_end_namespace = match &_namespace {
                Some(_) => None,
                None => Some(state.profile_namespace.read().await),
            };
            if let Some(profile) = current_profile(&state.instances, &frame.session_id).await {
                let lock = state.instance_lock(&frame.session_id).await;
                persist_and_mirror_unread(
                    &state.instances,
                    &lock,
                    state.file_watch.clone(),
                    &frame.session_id,
                    profile,
                    idle_stamp,
                )
                .await;
            }
        } else if let Some(at) = idle_stamp {
            tokio::spawn(persist_idle_stamp(
                state.clone(),
                frame.session_id.clone(),
                at,
            ));
        }

        // Persist `acp_session_id` to disk if the field changed.
        // Sync FS (file copy + JSON write) goes through spawn_blocking
        // so the runtime stays responsive under large session lists.
        if let Some((profile, generation, prior)) = profile_to_save {
            #[cfg(test)]
            let _kept = pause_kept_change_for_test(&frame.session_id).await;
            let session_id_for_log = frame.session_id.clone();
            let session_id_for_save = frame.session_id.clone();
            let seq = frame.seq;
            let save_state = state.clone();
            let save_result = tokio::task::spawn_blocking(move || {
                persist_or_keep(
                    &save_state,
                    profile,
                    &session_id_for_save,
                    generation,
                    acp_change.map(|change| (seq, change)),
                    prior,
                )
            })
            .await;
            match save_result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(
                        target: "acp.event_listener",
                        session = %session_id_for_log,
                        "save after acp_session_id update, kept for retry: {e}"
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
        if canonical_changed {
            state.runtime.request_publish();
        }
    }
}

/// Commit the changes in order to the row [`holds_kept`] accepts only, through the daemon store, so a
/// stale change cannot clear a newer launch's markers and an unreadable neighbouring row is kept.
/// A failure that does not name the row's profile does not hold the write back.
/// Returns the row's conversation id after the commit, `None` when no row holds the changes.
fn persist_acp_session_change(
    state: Arc<AppState>,
    profile: &str,
    id: &str,
    generation: u64,
    changes: &[KeptChange],
    replayed: &Replayed,
) -> anyhow::Result<Option<Option<String>>> {
    use crate::session::SessionStore;
    let native =
        crate::server::session_store::NativeSessionStore::open_own_profile(state, profile)?;
    let _lifecycle = native.storage().acquire_instance_lifecycle_lock(id)?;
    let mut after = None;
    let committed = native.commit_metadata(&mut |rows, _| {
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.id == id && holds_kept(row, generation, replayed.landed, changes))
        {
            apply_kept_changes(row, changes, replayed);
            after = Some(row.acp_session_id.clone());
        }
        Ok(())
    });
    // A restart resumes from disk, and a runtime that could not adopt the row reloads it from
    // disk before it is healthy again.
    match committed {
        Err(error) if error.is::<crate::session::SessionCommitApplied>() => Ok(after),
        committed => committed.map(|()| after),
    }
}

/// An identity change with the seq of the event that reported it.
type KeptChange = (u64, AcpSessionChange);

/// Whether `row` still holds the launch `changes` were kept for. A Stop, Archive or Trash commit
/// lands them and advances the generation at once, before the journal learns of either.
fn holds_kept(
    row: &Instance,
    generation: u64,
    landed: Option<u64>,
    changes: &[KeptChange],
) -> bool {
    row.lifecycle_generation == generation
        || row
            .acp_change_seq
            .is_some_and(|last| landed == Some(last) || changes.iter().any(|(seq, _)| *seq == last))
}

/// The conversation id the landed `changes` leave on a row that held `prior`.
fn conversation_after(changes: &[KeptChange], prior: &Option<String>) -> Option<String> {
    changes
        .iter()
        .rev()
        .find_map(|(_, change)| match change {
            AcpSessionChange::Assigned(id) => Some(Some(id.clone())),
            AcpSessionChange::Reset(_) | AcpSessionChange::Cleared => Some(None),
            AcpSessionChange::Dropped => None,
        })
        .unwrap_or_else(|| prior.clone())
}

/// The leading changes a restart replayed and the conversation id they were kept against.
#[derive(Debug, Clone, Default, PartialEq)]
struct Replayed {
    count: usize,
    prior: Option<String>,
    landed: Option<u64>,
}

/// The journal can be older than the row, so a replay skips the changes up to the last one the
/// row recorded, and all of them once the row holds a conversation they did not leave there.
fn apply_kept_changes(row: &mut Instance, changes: &[KeptChange], replayed: &Replayed) {
    let landed =
        changes[..replayed.count].partition_point(|(seq, _)| row.acp_change_seq >= Some(*seq));
    let moved_on = match changes[..landed].last() {
        None => row.acp_session_id != replayed.prior,
        Some((seq, _)) if row.acp_change_seq == Some(*seq) => {
            row.acp_session_id != conversation_after(&changes[..landed], &replayed.prior)
        }
        // The row recorded a later change, which the rest still follow.
        Some(_) => false,
    };
    let id = row.id.clone();
    let from = if moved_on { replayed.count } else { landed };
    for (seq, change) in &changes[from..] {
        // The listener observed it after the row recorded a newer change from the event log.
        if row.acp_change_seq > Some(*seq) {
            continue;
        }
        // Only the fork's own launch logs an assignment for a row still waiting for one.
        let forked = row.fork_pending.is_some()
            && row.acp_session_id.is_none()
            && matches!(row.resume_intent, crate::session::ResumeIntent::Default);
        apply_acp_session_change(row, &id, Some(change), forked, forked);
        row.acp_change_seq = Some(*seq);
    }
}

/// Reset and clear changes a refused write left off disk, kept in order. A reload restores the
/// disk row, so without a retry the next resume would act on the markers they cleared. A journal
/// in the app directory keeps them across a Daemon restart.
#[derive(Default)]
pub(crate) struct UnstoredSessionChanges {
    entries: std::sync::Mutex<std::collections::HashMap<String, UnstoredSessionChange>>,
    /// What the journal holds, locked while it is written so the last write is the newest.
    journal: std::sync::Mutex<Vec<JournalEntry>>,
    /// The journal was unreadable at start, so any session may have a clear nobody can see.
    /// It holds until that file is removed.
    unreadable: std::sync::atomic::AtomicBool,
    /// The unreadable journal could not be moved aside, so nothing is written until it is gone.
    unreadable_in_place: std::sync::atomic::AtomicBool,
    feed: std::sync::Mutex<ListenerFeed>,
}

/// How far the event listener is behind the broadcast channel.
#[derive(Default)]
struct ListenerFeed {
    /// Subscribed with the listener and read only by [`Self::unread`], and how many frames the
    /// channel holds.
    sent: Option<(
        tokio::sync::broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
        usize,
    )>,
    /// Frames taken from `sent`, and the identity changes among them with their positions.
    seen: u64,
    changes: Vec<(u64, UnreadChange)>,
    /// Frames the listener took or was told it skipped.
    received: u64,
    skipped: u64,
    /// The identity change the listener is applying, which can wait for the session's lock.
    handling: Option<UnreadChange>,
}

/// An identity change in the event log that the listener has not applied yet.
#[derive(Clone)]
struct UnreadChange {
    id: String,
    seq: u64,
    assigned: bool,
    worker_generation: Option<u64>,
}

impl UnreadChange {
    fn of(frame: &crate::acp::protocol::AcpBroadcastFrame) -> Option<Self> {
        derive_acp_session_change(&frame.event).map(|change| Self {
            assigned: matches!(change, AcpSessionChange::Assigned(_)),
            id: frame.session_id.clone(),
            seq: frame.seq,
            worker_generation: frame.worker_generation,
        })
    }
}

impl ListenerFeed {
    fn unread(&mut self, id: &str) -> Vec<UnreadChange> {
        use tokio::sync::broadcast::error::TryRecvError;
        while let Some((sent, _)) = &mut self.sent {
            match sent.try_recv() {
                Ok(frame) => {
                    let change = UnreadChange::of(&frame).map(|change| (self.seen, change));
                    self.changes.extend(change);
                    self.seen += 1;
                }
                // Lost to the listener too, or already taken by it.
                Err(TryRecvError::Lagged(skipped)) => self.seen += skipped,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        let received = self.received;
        self.changes.retain(|(at, _)| *at >= received);
        let queued = self.changes.iter().map(|(_, change)| change);
        let unread = self.handling.iter().chain(queued);
        unread.filter(|change| change.id == id).cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct JournalEntry {
    id: String,
    profile: String,
    generation: u64,
    changes: Vec<KeptChange>,
    /// The assignment queued behind `changes`. Nothing observes it again after a restart, so the
    /// restart applies it as a plain change after them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assigned: Option<(u64, String)>,
    /// The row's conversation id the changes were kept against.
    #[serde(default)]
    prior: Option<String>,
    /// The seq of the last change that landed ahead of `changes` and `assigned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed: Option<u64>,
}

const JOURNAL: &str = "unsaved-session-changes.json";
const QUARANTINE: &str = "unsaved-session-changes.json.corrupt";

fn journal_path() -> anyhow::Result<std::path::PathBuf> {
    Ok(crate::session::get_app_dir()?.join(JOURNAL))
}

/// Move an unreadable journal aside, next to any earlier one rather than over it.
fn quarantine_journal(path: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let target = (0..)
        .map(|n| match n {
            0 => path.with_file_name(QUARANTINE),
            n => path.with_file_name(format!("{QUARANTINE}.{n}")),
        })
        .find(|target| !target.exists())
        .expect("an unused quarantine name");
    std::fs::rename(path, &target)?;
    Ok(target)
}

/// Whether a journal is, or may be, at its own path.
fn journal_in_place() -> bool {
    journal_path()
        .and_then(|path| Ok(path.try_exists()?))
        .unwrap_or(true)
}

fn journal_quarantined() -> bool {
    let Ok(dir) = crate::session::get_app_dir() else {
        return true;
    };
    std::fs::read_dir(dir).map_or(true, |entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(QUARANTINE))
        })
    })
}

impl UnstoredSessionChanges {
    pub(crate) fn lock(
        &self,
    ) -> std::sync::LockResult<
        std::sync::MutexGuard<'_, std::collections::HashMap<String, UnstoredSessionChange>>,
    > {
        self.entries.lock()
    }

    /// The changes the last Daemon kept. An unreadable journal, one from a newer build
    /// included, is moved aside with its bytes intact and holds resumes back until an operator
    /// removes it.
    pub(crate) fn load() -> Self {
        let read = journal_path().and_then(|path| {
            let read = match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes).map_err(anyhow::Error::from),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(error) => Err(error.into()),
            };
            read.inspect_err(|error| match quarantine_journal(&path) {
                Ok(target) => tracing::error!(target: "acp.event_listener", %error,
                    quarantine = %target.display(), "kept identity changes unreadable; resumes held back"),
                Err(moved) => tracing::error!(target: "acp.event_listener", %error, %moved,
                    "kept identity changes unreadable and kept in place; resumes held back"),
            })
        });
        let in_place = read.is_err() && journal_in_place();
        let unreadable = read.is_err() || journal_quarantined();
        let journal: Vec<JournalEntry> = read.unwrap_or_default();
        let entries = journal
            .iter()
            .map(|entry| {
                let assigned = entry
                    .assigned
                    .clone()
                    .map(|(seq, id)| (seq, AcpSessionChange::Assigned(id)));
                let changes: Vec<_> = entry.changes.iter().cloned().chain(assigned).collect();
                let change = UnstoredSessionChange {
                    profile: entry.profile.clone(),
                    generation: entry.generation,
                    replayed: changes.len(),
                    changes,
                    assignment: None,
                    writing: false,
                    prior: entry.prior.clone(),
                    landed: entry.landed,
                };
                (entry.id.clone(), change)
            })
            .collect();
        Self {
            entries: std::sync::Mutex::new(entries),
            journal: std::sync::Mutex::new(journal),
            unreadable: unreadable.into(),
            unreadable_in_place: in_place.into(),
            feed: Default::default(),
        }
    }

    /// Write the kept changes to the journal when they differ from it, so a failed write is
    /// tried again on the next call. The caller does not hold [`Self::lock`].
    pub(crate) fn store(&self) {
        if self
            .unreadable_in_place
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let mut journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
        let mut current: Vec<JournalEntry> = self
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(id, entry)| JournalEntry {
                id: id.clone(),
                profile: entry.profile.clone(),
                generation: entry.generation,
                changes: entry.changes.clone(),
                assigned: entry
                    .assignment
                    .as_ref()
                    .map(|(frame, id, _)| (frame.seq, id.clone())),
                prior: entry.prior.clone(),
                landed: entry.landed,
            })
            .collect();
        current.sort_by(|a, b| a.id.cmp(&b.id));
        if *journal == current {
            return;
        }
        let written = journal_path().and_then(|path| {
            #[cfg(test)]
            anyhow::ensure!(
                !JOURNAL_WRITES_FAIL.load(std::sync::atomic::Ordering::SeqCst),
                "journal writes fail for this test"
            );
            if current.is_empty() {
                match std::fs::remove_file(path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
                    _ => Ok(()),
                }
            } else {
                crate::session::atomic_write(&path, &serde_json::to_vec(&current)?)
            }
        });
        match written {
            Ok(()) => *journal = current,
            Err(error) => {
                tracing::warn!(target: "acp.event_listener", %error, "kept identity changes not journaled; retried");
            }
        }
    }

    fn feed(&self) -> std::sync::MutexGuard<'_, ListenerFeed> {
        self.feed.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn watch(
        &self,
        sent: tokio::sync::broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
        capacity: usize,
    ) {
        let mut feed = self.feed();
        *feed = ListenerFeed {
            sent: Some((sent, capacity)),
            skipped: feed.skipped,
            ..Default::default()
        };
    }

    fn note_received(&self, frame: &crate::acp::protocol::AcpBroadcastFrame) {
        let mut feed = self.feed();
        feed.received += 1;
        feed.handling = UnreadChange::of(frame);
    }

    fn note_handled(&self) {
        self.feed().handling = None;
    }

    /// The identity changes `row` does not record that the listener has not applied yet.
    fn unread(&self, row: &Instance) -> Vec<UnreadChange> {
        if !row.is_structured() {
            return Vec::new();
        }
        let mut unread = self.feed().unread(&row.id);
        unread.retain(|change| row.acp_change_seq < Some(change.seq));
        unread
    }

    fn note_lag(&self, skipped: u64) {
        let mut feed = self.feed();
        feed.received += skipped;
        feed.skipped += skipped;
    }

    /// Frames lost to the listener, those it has not been told about yet included; a row matched
    /// to the event log at another count is stale.
    fn lost(&self) -> u64 {
        let feed = self.feed();
        let overwritten = feed.sent.as_ref().map_or(0, |(sent, capacity)| {
            (feed.seen + sent.len() as u64).saturating_sub(feed.received + *capacity as u64)
        });
        feed.skipped + overwritten
    }

    /// Whether the Daemon must still match `row` to the event log.
    pub(crate) fn owes_log_match(&self, row: &Instance) -> bool {
        row.is_structured() && row.acp_log_matched != Some(self.lost())
    }

    /// Whether `row` may not resume yet: an unreadable journal may hold a clear for it.
    pub(crate) fn holds_back(&self, row: &Instance) -> bool {
        self.unreadable.load(std::sync::atomic::Ordering::Acquire)
            && (row.acp_session_id.is_some() || row.fork_pending.is_some())
    }
}

#[cfg(test)]
static JOURNAL_WRITES_FAIL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Keep the identity changes logged for `id` that its row does not reflect, once per row this
/// Daemon loads. The event log is written before anything acts on an event, so it holds every
/// change a crash, or a profile that could not be read, left owed. On `Err` the log was not
/// read and the row still owes the check. The caller holds the session's instance lock.
///
/// An `admission` also reads the log when the listener has not applied an identity change of the
/// row yet. It cannot wait for the listener, which waits for that lock.
async fn keep_logged_changes(
    state: &Arc<AppState>,
    id: &str,
    admission: bool,
) -> anyhow::Result<()> {
    let unstored = &state.unstored_session_changes;
    raise_seq_floor(state, id).await;
    let row = match state.instances.read().await.iter().find(|row| row.id == id) {
        Some(row)
            if unstored.owes_log_match(row) || (admission && !unstored.unread(row).is_empty()) =>
        {
            row.clone()
        }
        _ => return Ok(()),
    };
    let owner = state.clone();
    tokio::task::spawn_blocking(move || {
        // Before the read, so a lag during it leaves the row stale.
        let lost = owner.unstored_session_changes.lost();
        keep_logged_changes_of(&owner, &row)?;
        let mut rows = owner.instances.blocking_write();
        // A reload may have replaced the row since; that one is still unmatched.
        if let Some(current) = rows
            .iter_mut()
            .find(|current| current.id == row.id && current.acp_change_seq == row.acp_change_seq)
        {
            current.acp_log_matched = Some(lost);
        }
        Ok(())
    })
    .await?
}

/// Number new events of `id` past the last change its row recorded or the journal holds. The event
/// log can end before it: an import or fork launch empties the log, and the Daemon can stop
/// before the next event is stored.
async fn raise_seq_floor(state: &AppState, id: &str) {
    let saved = {
        let rows = state.instances.read().await;
        rows.iter()
            .find(|row| row.id == id)
            .and_then(|row| row.acp_change_seq)
    };
    let kept = state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .and_then(UnstoredSessionChange::newest);
    if let Some(floor) = saved.max(kept) {
        if state.acp_supervisor.latest_seq(id) < floor {
            state.acp_supervisor.observe_stored_seq(id, floor);
        }
    }
}

fn keep_logged_changes_of(state: &AppState, row: &Instance) -> anyhow::Result<()> {
    let store = &state.acp_event_store;
    let unstored = &state.unstored_session_changes;
    let saved = row.acp_change_seq;
    let unread = unstored.unread(row);
    let replaced = replaced_assignments(state, &unread);
    let kept = unstored
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&row.id)
        .and_then(|entry| {
            let held = conversation_after(&entry.changes, &entry.prior);
            let forking =
                row.fork_pending.is_some() && held.is_none() && entry.assignment.is_none();
            let live = entry.assignment.is_some() || entry.replayed < entry.changes.len();
            Some((entry.newest()?, forking, live))
        });
    // A row that recorded the journal's last change or a later one is matched to the log.
    let behind = kept.filter(|(last, _, live)| *live || saved < Some(*last));
    let changes = match (behind, saved) {
        (Some((last, forking, _)), _) => logged_changes(store, &row.id, last, forking, &replaced)?,
        (None, _) => owed_changes(store, row, &unread, &replaced)?,
    };
    {
        let mut kept = unstored.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((newest, _, live)) = behind {
            let entry = kept
                .get_mut(&row.id)
                .filter(|entry| entry.newest() == Some(newest))
                .context("the session's kept changes moved on meanwhile")?;
            if !changes.is_empty() {
                // The logged changes follow the queued assignment, so it is no longer the last.
                if let Some((frame, id, _)) = entry.assignment.take() {
                    if frame.seq == newest {
                        let assigned = AcpSessionChange::Assigned(id);
                        entry.changes.push((frame.seq, assigned));
                    }
                }
                entry.changes.extend(changes);
            }
            if !live {
                entry.replayed = entry.changes.len();
            }
        } else {
            kept.remove(&row.id);
            if !changes.is_empty() {
                tracing::info!(target: "acp.event_listener", session = %row.id,
                    "recovering logged identity changes that were not saved");
                kept.insert(
                    row.id.clone(),
                    UnstoredSessionChange {
                        profile: row.source_profile.clone(),
                        generation: row.lifecycle_generation,
                        replayed: changes.len(),
                        changes,
                        assignment: None,
                        writing: false,
                        prior: row.acp_session_id.clone(),
                        landed: saved,
                    },
                );
            }
        }
    }
    unstored.store();
    Ok(())
}

/// The identity changes logged after seq `after`, oldest first. `forking`: the row still waits
/// for its fork's first assignment there.
///
/// An undecodable event never decodes later, so its kind decides rather than an error. A clear or
/// reset needs no payload. An assignment names an id nobody can read: a waiting fork already made
/// that child, so it resets to a new conversation rather than fork twice; any other row keeps the
/// conversation it holds, which nothing cleared.
fn logged_changes(
    store: &crate::acp::event_store::EventStore,
    id: &str,
    after: u64,
    mut forking: bool,
    replaced: &[u64],
) -> anyhow::Result<Vec<KeptChange>> {
    let mut events = Vec::new();
    let mut through = i64::MAX as u64;
    while let Some(event) = store.identity_event(id, after, through)? {
        through = event.0 - 1;
        events.push(event);
    }
    let mut changes = Vec::with_capacity(events.len());
    for (seq, kind, event) in events.into_iter().rev() {
        let change = match event {
            Ok(_) if replaced.contains(&seq) => Some(AcpSessionChange::Dropped),
            Ok(event) => derive_acp_session_change(&event),
            Err(error) => {
                tracing::warn!(target: "acp.event_listener", session = %id, seq, %kind, %error,
                    "undecodable identity event in the event log; recovering by its kind");
                Some(match kind.as_str() {
                    "AcpSessionAssigned" if !forking => AcpSessionChange::Dropped,
                    "SessionCleared" => AcpSessionChange::Cleared,
                    _ => AcpSessionChange::Reset(format!("undecodable {kind} event")),
                })
            }
        };
        forking &= !matches!(change, Some(AcpSessionChange::Assigned(_)));
        changes.extend(change.map(|change| (seq, change)));
    }
    Ok(changes)
}

/// The unread assignments of a worker another one replaced, which the listener drops. The event
/// log does not say which worker reported them.
fn replaced_assignments(state: &AppState, unread: &[UnreadChange]) -> Vec<u64> {
    let lease = unread
        .first()
        .and_then(|change| state.acp_supervisor.current_lease(&change.id));
    let Some(epoch) = lease.map(|lease| lease.epoch()) else {
        return Vec::new();
    };
    unread
        .iter()
        .filter(|change| {
            change.assigned
                && change
                    .worker_generation
                    .is_some_and(|issued| issued != epoch)
        })
        .map(|change| change.seq)
        .collect()
}

/// Whether `change` ends the conversation a row holds.
fn ends_conversation(change: &AcpSessionChange) -> bool {
    !matches!(
        change,
        AcpSessionChange::Assigned(_) | AcpSessionChange::Dropped
    )
}

/// The logged changes that `row` does not reflect: those after the last one it recorded. A row
/// that holds a conversation owes what follows its last logged assignment, or, when that is not
/// in the log since `saved`, the first clear and what follows it.
fn owed_changes(
    store: &crate::acp::event_store::EventStore,
    row: &Instance,
    unread: &[UnreadChange],
    replaced: &[u64],
) -> anyhow::Result<Vec<KeptChange>> {
    let Some(saved) = row.acp_change_seq else {
        return owed_since_older_build(store, row, unread, replaced);
    };
    let Some(held) = &row.acp_session_id else {
        let forking = row.fork_pending.is_some();
        return logged_changes(store, &row.id, saved, forking, replaced);
    };
    let mut changes = logged_changes(store, &row.id, saved.saturating_sub(1), false, replaced)?;
    let owed = changes
        .iter()
        .rposition(|(_, change)| matches!(change, AcpSessionChange::Assigned(id) if id == held))
        .map(|at| at + 1)
        .or_else(|| {
            changes
                .iter()
                .position(|(seq, change)| *seq > saved && ends_conversation(change))
        })
        .unwrap_or(changes.len());
    Ok(changes.split_off(owed))
}

/// [`owed_changes`] of a row an older build saved without a seq, behind a [`Dropped`] that makes
/// the row record where they start. Every launch and adoption lands that before its worker runs,
/// so no later clear can be taken for one the older build applied.
///
/// The row's last terminal start settled what was logged before it: the terminal then chose the
/// conversation a switch back carried in, which is not logged until a worker loads it. A tool
/// swap settled what was logged up to the conversation it parked. Of the later changes a held id
/// owes the first clear or reset after its last assignment and what follows. It keeps its id when
/// another or an unreadable id was assigned after its own last assignment and then cleared or
/// reset, unless a clear directly follows its own: a swap logs nothing, and a tool that ended its
/// conversation parks none, so those may be another tool's. With no assignment of its own logged,
/// the last unreadable one counts as its own, without that exception. An empty row owes them all.
/// A waiting fork owes its whole log, which its launch emptied.
///
/// [`Dropped`]: AcpSessionChange::Dropped
fn owed_since_older_build(
    store: &crate::acp::event_store::EventStore,
    row: &Instance,
    unread: &[UnreadChange],
    replaced: &[u64],
) -> anyhow::Result<Vec<KeptChange>> {
    let forking = row.fork_pending.is_some() && row.acp_session_id.is_none();
    let settled = match row.capture_started_at {
        Some(at) if !forking => {
            store.last_seq_at(&row.id, crate::time::Timestamp::from(at).as_millis())?
        }
        _ => 0,
    };
    let mut changes = logged_changes(store, &row.id, 0, forking, replaced)?;
    let first_unread = unread.iter().map(|change| change.seq).min();
    let read = changes.partition_point(|(seq, _)| first_unread.is_none_or(|first| *seq < first));
    let start = changes[..read]
        .iter()
        .rposition(|(seq, change)| {
            *seq <= settled
                || matches!(change, AcpSessionChange::Assigned(id) if row.parks_acp_session(id))
        })
        .map_or(0, |at| at + 1);
    let owed = match &row.acp_session_id {
        None => start,
        Some(held) => {
            let since = &changes[start..read];
            let last = |wanted: &dyn Fn(&AcpSessionChange) -> bool| {
                since.iter().rposition(|(_, change)| wanted(change))
            };
            let assigned =
                last(&|change| matches!(change, AcpSessionChange::Assigned(id) if id == held));
            let from = assigned
                .or_else(|| last(&|change| matches!(change, AcpSessionChange::Dropped)))
                .map_or(0, |at| at + 1);
            let after = &since[from..];
            let ends = |(_, change): &KeptChange| ends_conversation(change);
            let cleared =
                assigned.is_some() && matches!(after.first(), Some((_, AcpSessionChange::Cleared)));
            let other_ended = after
                .iter()
                .position(|change| !ends(change))
                .is_some_and(|other| after[other..].iter().any(ends));
            match after.iter().position(ends) {
                Some(at) if cleared || !other_ended => start + from + at,
                _ => read,
            }
        }
    };
    let mut owed = changes.split_off(owed);
    let boundary = changes.last().map_or(0, |(seq, _)| *seq);
    owed.insert(0, (boundary, AcpSessionChange::Dropped));
    Ok(owed)
}

/// [`UnstoredSessionChanges::store`] off the async runtime.
pub(crate) async fn store_unstored_session_changes(state: &Arc<AppState>) {
    let owner = state.clone();
    let _ = tokio::task::spawn_blocking(move || owner.unstored_session_changes.store()).await;
}

/// Whether `id` may not resume yet: its row is not matched to the event log, or an unreadable
/// journal may hold a clear for it.
async fn held_back(state: &AppState, id: &str) -> bool {
    let unstored = &state.unstored_session_changes;
    state
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == id && (unstored.owes_log_match(row) || unstored.holds_back(row)))
}

/// Whether the event log holds a change that ends the conversation of `row`.
fn log_ends_conversation(state: &AppState, row: &Instance) -> anyhow::Result<bool> {
    let unread = state.unstored_session_changes.unread(row);
    let replaced = replaced_assignments(state, &unread);
    let owed = owed_changes(&state.acp_event_store, row, &unread, &replaced)?;
    Ok(owed
        .iter()
        .any(|(_, change)| !matches!(change, AcpSessionChange::Dropped)))
}

/// Whether an admission of `id` must read the event log first: its row is [`held_back`], or the
/// listener has yet to apply a change the row does not reflect.
async fn owes_admission_read(state: &Arc<AppState>, id: &str) -> bool {
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id && !state.unstored_session_changes.unread(row).is_empty())
        .cloned();
    if let Some(row) = row {
        let owner = state.clone();
        let ends = tokio::task::spawn_blocking(move || log_ends_conversation(&owner, &row)).await;
        if !matches!(ends, Ok(Ok(false))) {
            return true;
        }
    }
    held_back(state, id).await
}

/// Whether the row of `id` reflects every identity change there is. Only the answer after the
/// last await counts, as a lag can be noted during any of them.
pub(crate) async fn session_changes_settled(state: &Arc<AppState>, id: &str) -> bool {
    !owes_admission_read(state, id).await
        && !state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
}

/// The conversation a launch read from its row, and the identity change the row had recorded.
pub(crate) struct ReadConversation {
    acp_session_id: Option<String>,
    fork_pending: Option<String>,
    change_seq: Option<u64>,
}

impl ReadConversation {
    pub(crate) fn of(row: &Instance) -> Self {
        Self {
            acp_session_id: row.acp_session_id.clone(),
            fork_pending: row.fork_pending.clone(),
            change_seq: row.acp_change_seq,
        }
    }
}

/// Refuse to act on the conversation `read` from the row of `id` once a change ended it. A launch
/// prepares for minutes after its admission, so this runs where the conversation is used. It
/// reads the event log only for a row that is not matched or has a change the listener has not
/// applied.
pub(crate) fn ensure_conversation_current(
    state: &AppState,
    id: &str,
    read: &ReadConversation,
) -> anyhow::Result<()> {
    let row = state
        .instances
        .blocking_read()
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .ok_or(crate::session::SessionGone)?;
    let unstored = &state.unstored_session_changes;
    let kept = unstored
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(id);
    // A dropped assignment is recorded on the row without changing its conversation.
    let mut current = !kept
        && (row.acp_change_seq == read.change_seq
            || (row.acp_session_id == read.acp_session_id
                && row.fork_pending == read.fork_pending));
    if current && (unstored.owes_log_match(&row) || !unstored.unread(&row).is_empty()) {
        current = !log_ends_conversation(state, &row)?;
    }
    anyhow::ensure!(current, SessionChangesUnsaved);
    Ok(())
}

pub(crate) struct UnstoredSessionChange {
    profile: String,
    generation: u64,
    changes: Vec<KeptChange>,
    /// An assignment observed behind `changes`, observed again in full once they land and
    /// kept until its own write lands or proves superseded.
    assignment: Option<QueuedAssignment>,
    /// A write of `changes` is in flight. They stay here until it lands, so a launch after a
    /// cancelled caller still sees them.
    writing: bool,
    /// The row's conversation id that `changes` act on.
    prior: Option<String>,
    /// The seq of the last change that landed ahead of them.
    landed: Option<u64>,
    /// How many leading `changes` a restart replayed.
    replayed: usize,
}

impl UnstoredSessionChange {
    /// The seq of the newest change or assignment. An observed one can follow a newer one that
    /// came from the event log.
    fn newest(&self) -> Option<u64> {
        let queued = self.assignment.as_ref().map(|(frame, ..)| frame.seq);
        self.changes.iter().map(|(seq, _)| *seq).chain(queued).max()
    }

    /// Whether the assignment observed at `seq` is all that is left.
    fn awaits_only(&self, seq: u64) -> bool {
        self.changes.is_empty()
            && self
                .assignment
                .as_ref()
                .is_some_and(|(queued, ..)| queued.seq == seq)
    }
}

type QueuedAssignment = (crate::acp::protocol::AcpBroadcastFrame, String, bool);

/// Commit `change` after the changes still kept for the row, keeping them all on a refusal.
/// The caller holds the session's instance lock and keeps a profile rename out, through the
/// profile namespace or the profile's retirement lane. With no `change`, `(profile, generation)`
/// is the caller's snapshot of the kept entry, refused once the entry moved on.
/// `prior` is the row's conversation id before `change`.
pub(super) fn persist_or_keep(
    state: &Arc<AppState>,
    profile: String,
    id: &str,
    generation: u64,
    change: Option<KeptChange>,
    prior: Option<String>,
) -> anyhow::Result<()> {
    let result = persist_or_keep_once(state, profile, id, generation, change, prior);
    state.unstored_session_changes.store();
    result
}

fn persist_or_keep_once(
    state: &Arc<AppState>,
    profile: String,
    id: &str,
    generation: u64,
    change: Option<KeptChange>,
    prior: Option<String>,
) -> anyhow::Result<()> {
    #[cfg(test)]
    if let Some(done) = pause_kept_write_for_test(id) {
        let result = persist_or_keep(state, profile, id, generation, change, prior);
        let _ = done.send(result.is_ok());
        return result;
    }
    // Held to the end: the write can outlive its cancelled caller's guards.
    let fence = state.profile_write_fence(&profile).try_read_owned();
    let (changes, replayed, _fence) = {
        let mut kept = state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(stale) = kept
            .get(id)
            .filter(|kept| kept.profile != profile || kept.generation != generation)
        {
            // A rename rebound the entry, or a commit advanced it, after the snapshot. Only a
            // change from a newer launch replaces it.
            anyhow::ensure!(
                change.is_some() && stale.generation != generation,
                "the session's kept changes moved on since this write was scheduled"
            );
            tracing::warn!(target: "acp.event_listener", session = %id,
                kept_generation = stale.generation, generation,
                "dropping identity changes kept for another launch");
            kept.remove(id);
        }
        use std::collections::hash_map::Entry;
        let entry = match kept.entry(id.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(_) if change.is_none() => return Ok(()),
            Entry::Vacant(entry) => {
                // Never bring back an entry a rename or delete of `profile` already moved on.
                anyhow::ensure!(
                    fence.is_ok() && profile_exists(&profile),
                    "the session's profile was renamed or deleted"
                );
                entry.insert(UnstoredSessionChange {
                    profile: profile.clone(),
                    generation,
                    changes: Vec::new(),
                    assignment: None,
                    writing: false,
                    prior,
                    landed: None,
                    replayed: 0,
                })
            }
        };
        if let Some(change) = change {
            entry.changes.push(change);
            // It follows the queued assignment, so it supersedes it.
            entry.assignment = None;
        }
        let Ok(fence) = fence else {
            anyhow::bail!("a profile rename or delete is in progress");
        };
        if entry.writing {
            anyhow::bail!("an earlier write of the session's changes has not landed yet");
        }
        entry.writing = true;
        let replayed = Replayed {
            count: entry.replayed,
            prior: entry.prior.clone(),
            landed: entry.landed,
        };
        (entry.changes.clone(), replayed, fence)
    };
    // Before the commit, which can wait on another process's lock, so a crash meanwhile keeps it.
    state.unstored_session_changes.store();
    let mut done = WriteDone {
        state,
        profile: &profile,
        id,
        generation,
        written: 0,
        after: None,
    };
    let result =
        persist_acp_session_change(state.clone(), &profile, id, generation, &changes, &replayed);
    result.map(|after| {
        done.written = changes.len();
        done.after = after;
    })
}

fn profile_exists(profile: &str) -> bool {
    crate::session::get_profile_dir_path(profile).is_ok_and(|dir| dir.is_dir())
}

/// Ends a write on drop, a panic included: clears `writing` and drops the written prefix.
struct WriteDone<'a> {
    state: &'a Arc<AppState>,
    profile: &'a str,
    id: &'a str,
    generation: u64,
    written: usize,
    /// The row's conversation id once the written changes landed.
    after: Option<Option<String>>,
}

impl Drop for WriteDone<'_> {
    fn drop(&mut self) {
        let mut kept = self
            .state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = kept.get_mut(self.id).filter(|entry| {
            entry.writing && entry.profile == self.profile && entry.generation == self.generation
        }) {
            entry.writing = false;
            if let Some((seq, _)) = entry.changes.drain(..self.written).next_back() {
                entry.landed = Some(seq);
            }
            entry.replayed = entry.replayed.saturating_sub(self.written);
            if let Some(after) = self.after.take() {
                entry.prior = after;
            }
            if entry.changes.is_empty() && entry.assignment.is_none() {
                kept.remove(self.id);
            }
        }
    }
}

/// Retry the changes kept for `id`, those only the event log holds included; true once nothing
/// is left, a queued assignment included. Every launch of a stored Session passes here first, as
/// does the adoption of a runner whose row was not matched to the log. The caller holds the
/// session's instance lock and keeps a profile rename out, through the profile namespace or the
/// profile's retirement lane.
pub(crate) async fn flush_unstored_session_changes(state: &Arc<AppState>, id: &str) -> bool {
    flush_kept_and_logged(state, id, true).await;
    session_changes_settled(state, id).await
}

async fn flush_kept_and_logged(state: &Arc<AppState>, id: &str, admission: bool) {
    if let Err(error) = keep_logged_changes(state, id, admission).await {
        tracing::warn!(target: "acp.event_listener", session = %id,
            "could not look for unsaved changes in the event log: {error:#}");
    }
    if held_back(state, id).await {
        return;
    }
    // A queued assignment left alone is retried by its own write.
    let kept = state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .filter(|kept| !kept.changes.is_empty())
        .map(|kept| (kept.profile.clone(), kept.generation));
    if let Some((profile, generation)) = kept {
        #[cfg(test)]
        let _kept = pause_kept_change_for_test(id).await;
        let (owner, wanted) = (state.clone(), id.to_owned());
        // A refused write stays kept.
        let _ = tokio::task::spawn_blocking(move || {
            persist_or_keep(&owner, profile, &wanted, generation, None, None)
        })
        .await;
    }
}

/// Retry every kept change whose row still holds the same launch; drop the others. A row not yet
/// matched to the event log is matched first.
pub(crate) async fn retry_unstored_session_changes(state: &Arc<AppState>) {
    // A journal write that failed after the last change, a landed clear's removal included.
    store_unstored_session_changes(state).await;
    let changes = &state.unstored_session_changes;
    let in_place = changes
        .unreadable_in_place
        .load(std::sync::atomic::Ordering::Acquire);
    if changes
        .unreadable
        .load(std::sync::atomic::Ordering::Acquire)
        && !tokio::task::spawn_blocking(move || {
            (in_place && journal_in_place()) || journal_quarantined()
        })
        .await
        .unwrap_or(true)
    {
        tracing::info!(target: "acp.event_listener", "unreadable kept identity changes removed; resumes allowed");
        changes
            .unreadable_in_place
            .store(false, std::sync::atomic::Ordering::Release);
        changes
            .unreadable
            .store(false, std::sync::atomic::Ordering::Release);
    }
    let mut ids: std::collections::HashSet<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| changes.owes_log_match(row))
        .map(|row| row.id.clone())
        .collect();
    ids.extend(
        state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned(),
    );
    for id in ids {
        // A busy session waits for the next tick rather than stalling this one. Its owner may
        // be moving the kept changes to the row's new generation, so a drop waits too.
        let Ok(_namespace) = state.profile_namespace.try_read() else {
            continue;
        };
        let lock = state.instance_lock(&id).await;
        let Ok(_identity) = lock.try_lock() else {
            continue;
        };
        if let Err(error) = keep_logged_changes(state, &id, false).await {
            tracing::debug!(target: "acp.event_listener", session = %id,
                "could not look for unsaved changes in the event log: {error:#}");
            continue;
        }
        // Only a healthy load proves where the row is; a degraded one may not have loaded it.
        let healthy = *state.canonical_health.read().await == crate::daemon::RuntimeHealth::Healthy;
        let held = {
            let instances = state.instances.read().await;
            let mut kept = state
                .unstored_session_changes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = kept.get_mut(&id) else {
                continue;
            };
            let row = instances.iter().find(|row| {
                row.id == id && holds_kept(row, entry.generation, entry.landed, &entry.changes)
            });
            match row {
                Some(row) if row.source_profile == entry.profile => true,
                // A restart between a profile rename and its journal write kept the old name.
                Some(row) if healthy => {
                    entry.profile.clone_from(&row.source_profile);
                    true
                }
                None if healthy => {
                    tracing::warn!(target: "acp.event_listener", session = %id,
                        profile = %entry.profile, generation = entry.generation,
                        "dropping identity changes kept for a launch the row no longer holds");
                    let entry = kept.remove(&id).expect("found above");
                    let last = entry.newest();
                    // An empty row records the drop, or a restart takes them from the event log.
                    let empty = instances.iter().find(|row| {
                        row.id == id && row.is_structured() && row.acp_session_id.is_none()
                    });
                    match empty.zip(last) {
                        Some((row, last)) if row.acp_change_seq < Some(last) => {
                            kept.insert(
                                id.clone(),
                                UnstoredSessionChange {
                                    profile: row.source_profile.clone(),
                                    generation: row.lifecycle_generation,
                                    changes: vec![(last, AcpSessionChange::Dropped)],
                                    assignment: None,
                                    writing: false,
                                    prior: None,
                                    landed: None,
                                    replayed: 0,
                                },
                            );
                            true
                        }
                        _ => false,
                    }
                }
                _ => false,
            }
        };
        store_unstored_session_changes(state).await;
        if held {
            drain_unstored_session_changes(state, &id).await;
        }
    }
}

/// A launch refused because a change kept off disk for its session still does not land.
#[derive(Debug, thiserror::Error)]
#[error(
    "This Session's latest conversation change is not saved yet, so AoE stopped here. \
     Your messages are kept. Try again in a moment. If it happens again, run `aoe logs`."
)]
pub(crate) struct SessionChangesUnsaved;

/// Land the changes kept for `id`, then the assignment queued behind them; true once nothing
/// is left. The caller holds the profile namespace read guard and the session's instance lock.
pub(crate) async fn drain_unstored_session_changes(state: &Arc<AppState>, id: &str) -> bool {
    drain_kept_and_logged(state, id).await;
    // A lag noted or a change logged meanwhile, or the assignment just saved, leaves the row to
    // match once more.
    if owes_admission_read(state, id).await {
        drain_kept_and_logged(state, id).await;
    }
    session_changes_settled(state, id).await
}

async fn drain_kept_and_logged(state: &Arc<AppState>, id: &str) {
    let flushed = flush_unstored_session_changes(state, id).await;
    #[cfg(test)]
    let _flushed = pause_kept_change_for_test(&format!("{id}#flushed")).await;
    // After the flush, so a cancelled caller still leaves its write running.
    store_unstored_session_changes(state).await;
    if !flushed && held_back(state, id).await {
        return;
    }
    // Read, not removed: the entry stays until its write lands, so a cancelled caller loses nothing.
    let queued = state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .filter(|entry| entry.changes.is_empty())
        .and_then(|entry| {
            let assignment = entry.assignment.clone()?;
            Some((entry.profile.clone(), entry.generation, assignment))
        });
    if let Some((profile, generation, (frame, assigned_id, from_replay))) = queued {
        let behind = Some((profile, generation));
        if let Some((profile, at)) =
            persist_assignment(state, &frame, assigned_id, from_replay, behind).await
        {
            persist_last_idle_at(state.file_watch.clone(), id.to_owned(), profile, at).await;
        }
    }
}

/// Changes still kept for a row, for a Stop, Archive or Trash commit that advances their
/// generation to apply to the row itself rather than drop.
pub(crate) struct KeptSessionChanges {
    profile: String,
    generation: u64,
    changes: Vec<KeptChange>,
    replayed: Replayed,
    /// The row's conversation id once they applied.
    after: Option<Option<String>>,
    applied: bool,
    /// The commit can outlive its cancelled caller's guards.
    _fence: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl KeptSessionChanges {
    /// What is kept for `id` in `profile`, refused when it is bound to another profile, as after
    /// a rename since `profile` was read. The caller holds the session's instance lock.
    pub(crate) fn of(state: &AppState, id: &str, profile: &str) -> anyhow::Result<Option<Self>> {
        let fence = state.profile_write_fence(profile).try_read_owned();
        let kept = state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = kept.get(id) else {
            return Ok(None);
        };
        let Ok(fence) = fence else {
            anyhow::bail!("a profile rename or delete is in progress");
        };
        anyhow::ensure!(
            entry.profile == profile,
            "the session's kept changes are bound to another profile"
        );
        Ok(Some(Self {
            profile: entry.profile.clone(),
            generation: entry.generation,
            changes: entry.changes.clone(),
            replayed: Replayed {
                count: entry.replayed,
                prior: entry.prior.clone(),
                landed: entry.landed,
            },
            after: None,
            applied: false,
            _fence: fence,
        }))
    }

    /// Call inside the commit, before it advances the row's generation.
    pub(crate) fn apply(&mut self, row: &mut Instance) {
        if holds_kept(row, self.generation, self.replayed.landed, &self.changes) {
            apply_kept_changes(row, &self.changes, &self.replayed);
            self.after = Some(row.acp_session_id.clone());
            self.applied = true;
        }
    }

    /// Once that commit landed, forget the changes it applied and bind what is still kept,
    /// such as the assignment queued behind them, to the row's `generation` now.
    pub(crate) fn landed(self, state: &AppState, id: &str, generation: u64) {
        if !self.applied {
            return;
        }
        let mut kept = state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = kept.remove(id) else {
            return;
        };
        if entry.profile != self.profile
            || entry.generation != self.generation
            || !entry.changes.starts_with(&self.changes)
        {
            kept.insert(id.to_owned(), entry);
            return;
        }
        let changes = entry.changes[self.changes.len()..].to_vec();
        if !changes.is_empty() || entry.assignment.is_some() {
            // A fresh entry: a write still in flight for the old one must not end it.
            kept.insert(
                id.to_owned(),
                UnstoredSessionChange {
                    profile: entry.profile,
                    generation,
                    changes,
                    assignment: entry.assignment,
                    writing: false,
                    prior: self.after.unwrap_or(entry.prior),
                    landed: self.changes.last().map(|(seq, _)| *seq).or(entry.landed),
                    replayed: entry.replayed.saturating_sub(self.changes.len()),
                },
            );
        }
        drop(kept);
        state.unstored_session_changes.store();
    }
}

/// Rebind the changes kept for `from`'s rows to `to` once the profile was renamed. The caller
/// holds the profile namespace and `from`'s write fence exclusively.
pub(crate) async fn rename_unstored_session_changes(state: &Arc<AppState>, from: &str, to: &str) {
    for entry in state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values_mut()
        .filter(|entry| entry.profile == from)
    {
        entry.profile = to.to_owned();
    }
    store_unstored_session_changes(state).await;
}

/// Drop the changes kept for the rows of the deleted `profile`, so a write scheduled before the
/// delete finds nothing to open. The caller holds the profile namespace and `profile`'s write
/// fence exclusively.
pub(crate) async fn forget_unstored_session_changes(state: &Arc<AppState>, profile: &str) {
    state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, entry| entry.profile != profile);
    store_unstored_session_changes(state).await;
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
    let Ok(Some((_, Event::AcpSessionAssigned { acp_session_id }))) =
        tokio::task::spawn_blocking(move || store.replay_through(&session_id, seq - 1, seq).pop())
            .await
    else {
        return;
    };
    let fold = state.session_service.fold_control_state(id).await;
    let projected = fold.sidebar_status();
    if fold.last_seq < seq
        || (projected != Status::Idle && !fold.prompt_failed())
        || state
            .session_service
            .reports_status_after(id, seq, fold.last_seq)
            .await
    {
        return;
    }
    let frame = crate::acp::protocol::AcpBroadcastFrame {
        session_id: id.to_owned(),
        seq,
        event: Arc::new(Event::AcpSessionAssigned {
            acp_session_id: acp_session_id.clone(),
        }),
        worker_generation: Some(lease.epoch()),
        sidebar_status: Some(projected),
        recorded_at: None,
    };
    persist_assigned_observation(state, &frame, acp_session_id, true).await;
}

fn assignment_follows_startup_error(
    store: &crate::acp::event_store::EventStore,
    id: &str,
    mut before: u64,
) -> bool {
    use crate::acp::state::Event;

    let mut stopped = false;
    loop {
        let page = store.replay_page_before(id, before, Some(128));
        for (_, event) in page.events.iter().rev() {
            match event {
                // Stops leave integration loss latched until assignment.
                Event::IntegrationLost { .. } => return true,
                Event::AgentStartupError { .. } | Event::IncompatibleAgent { .. } => {
                    return !stopped
                }
                Event::Stopped { reason, .. }
                    if matches!(
                        reason.as_str(),
                        "prompt_failed" | "prompt_rejected" | "session_reset_failed"
                    ) =>
                {
                    return false;
                }
                Event::Stopped { .. } => stopped = true,
                Event::AcpSessionAssigned { .. }
                | Event::RateLimitAutoResumed { .. }
                | Event::PromptRuntimeError { .. }
                | Event::UserPromptSent { .. }
                | Event::UserDiffCommentsPrompt { .. } => return false,
                _ => {}
            }
        }
        let Some(oldest) = page
            .last_scanned_seq
            .filter(|seq| page.has_more && *seq < before)
        else {
            return false;
        };
        before = oldest;
    }
}

async fn persist_assigned_observation(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    assigned_id: String,
    from_replay: bool,
) {
    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&frame.session_id).await;
    let identity = lock.lock().await;
    persist_assigned_locked(state, frame, assigned_id, from_replay, namespace, identity).await;
}

async fn persist_assigned_locked(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    assigned_id: String,
    from_replay: bool,
    namespace: tokio::sync::RwLockReadGuard<'_, ()>,
    identity: tokio::sync::MutexGuard<'_, ()>,
) {
    let idle = persist_assigned_held(state, frame, assigned_id, from_replay).await;
    drop(identity);
    let _namespace = namespace;
    if let Some((profile, at)) = idle {
        persist_last_idle_at(
            state.file_watch.clone(),
            frame.session_id.clone(),
            profile,
            at,
        )
        .await;
    }
}

/// [`persist_assigned_locked`] for a caller that keeps its guards; returns the idle time for
/// the caller to persist.
async fn persist_assigned_held(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    assigned_id: String,
    from_replay: bool,
) -> Option<(String, crate::time::Timestamp)> {
    // The flush below retries a failure.
    let _ = keep_logged_changes(state, &frame.session_id, false).await;
    let behind = state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&frame.session_id)
        .map(|entry| (entry.profile.clone(), entry.generation));
    persist_assignment(state, frame, assigned_id, from_replay, behind).await
}

/// Behind a change kept for the row's `(profile, generation)`, the assignment stays queued
/// until its write lands or proves superseded, so a refusal or a cancelled caller keeps it.
async fn persist_assignment(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    assigned_id: String,
    from_replay: bool,
    behind: Option<(String, u64)>,
) -> Option<(String, crate::time::Timestamp)> {
    if frame.worker_generation.is_some_and(|issued| {
        state
            .acp_supervisor
            .current_lease(&frame.session_id)
            .is_some_and(|lease| lease.epoch() != issued)
    }) {
        settle_assignment(state, frame, from_replay).await;
        return None;
    }
    // What the row holds once they landed, as the flush then drops the entry.
    let (landed, left) = state
        .unstored_session_changes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&frame.session_id)
        .map_or((None, None), |entry| {
            let last = entry.changes.last().map(|(seq, _)| *seq);
            (
                last.or(entry.landed),
                conversation_after(&entry.changes, &entry.prior),
            )
        });
    // A kept clear must land before this assignment, or its retry would erase it.
    flush_kept_and_logged(state, &frame.session_id, false).await;
    let save = 'queue: {
        let mut kept = state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = kept.get_mut(&frame.session_id) {
            if entry
                .assignment
                .as_ref()
                .is_some_and(|(queued, _, queued_replay)| {
                    queued.seq > frame.seq
                        || (queued.seq == frame.seq && from_replay && !queued_replay)
                })
            {
                // A stale replay never replaces a newer observation, nor a replay a live one.
                return None;
            }
            if !entry.changes.is_empty() {
                // The retry observes it again in full once they land.
                entry.assignment = Some((frame.clone(), assigned_id.clone(), from_replay));
                break 'queue false;
            }
        }
        match behind {
            Some((profile, generation)) => {
                let prior = kept
                    .get(&frame.session_id)
                    .map_or(left, |entry| entry.prior.clone());
                // A change kept meanwhile drops it, as it follows this assignment.
                kept.insert(
                    frame.session_id.clone(),
                    UnstoredSessionChange {
                        profile,
                        generation,
                        changes: Vec::new(),
                        assignment: Some((frame.clone(), assigned_id.clone(), from_replay)),
                        writing: false,
                        prior,
                        landed,
                        replayed: 0,
                    },
                );
            }
            None => {
                kept.remove(&frame.session_id);
            }
        }
        true
    };
    store_unstored_session_changes(state).await;
    if !save {
        return None;
    }
    // Until the write lands only the event log is sure to hold it, so the next launch or tick
    // reads that. Before the write, which can be refused after its caller was cancelled.
    if let Some(row) = state
        .instances
        .write()
        .await
        .iter_mut()
        .find(|row| row.id == frame.session_id)
    {
        row.acp_log_matched = None;
    }
    match save_assignment(state, frame, assigned_id, from_replay).await {
        Ok(idle) => {
            settle_assignment(state, frame, from_replay).await;
            idle
        }
        Err(error) => {
            tracing::warn!(target: "acp.event_listener", session = %frame.session_id,
                "save after acp_session_id update: {error:#}");
            None
        }
    }
}

/// Forget `frame`'s assignment once its write landed or proved superseded. A dropped one is kept
/// as a change of its own until the row records it, so neither a retry nor a restart brings it
/// back. A replay that was not queued drops nothing.
async fn settle_assignment(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    from_replay: bool,
) {
    let (id, seq) = (frame.session_id.clone(), frame.seq);
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned();
    let dropped = {
        let mut kept = state
            .unstored_session_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let recorded = row
            .as_ref()
            .is_none_or(|row| row.acp_change_seq >= Some(seq));
        match kept.get(&id) {
            Some(entry) if entry.awaits_only(seq) && recorded => {
                kept.remove(&id);
                None
            }
            Some(entry) => {
                // A later change or assignment supersedes it anyway.
                let last = entry.changes.last().map(|(last, _)| *last);
                let later = last >= Some(seq)
                    || entry.assignment.as_ref().is_some_and(|(f, ..)| f.seq > seq);
                (!recorded && !later)
                    .then(|| (entry.profile.clone(), entry.generation, entry.prior.clone()))
            }
            None => row.filter(|_| !recorded && !from_replay).map(|row| {
                (
                    row.source_profile,
                    row.lifecycle_generation,
                    row.acp_session_id,
                )
            }),
        }
    };
    let Some((profile, generation, prior)) = dropped else {
        store_unstored_session_changes(state).await;
        return;
    };
    let owner = state.clone();
    let recorded = tokio::task::spawn_blocking(move || {
        let change = Some((seq, AcpSessionChange::Dropped));
        persist_or_keep(&owner, profile, &id, generation, change, prior)
    })
    .await;
    if let Err(error) = recorded.map_err(anyhow::Error::from).and_then(|done| done) {
        tracing::warn!(target: "acp.event_listener", session = %frame.session_id,
            "dropped assignment not recorded yet, kept for retry: {error:#}");
    }
}

/// Write the assignment; `Ok` once it landed or proved superseded, `Err` on a refusal.
async fn save_assignment(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    assigned_id: String,
    from_replay: bool,
) -> anyhow::Result<Option<(String, crate::time::Timestamp)>> {
    use crate::session::SessionStore;

    let (profile, generation, conversation, previous_id, cached_status) = {
        let rows = state.instances.read().await;
        let Some(row) = rows
            .iter()
            .find(|row| row.id == frame.session_id && row.is_structured())
        else {
            return Ok(None);
        };
        (
            row.source_profile.clone(),
            row.lifecycle_generation,
            row.conversation_state(),
            row.acp_session_id.clone(),
            row.status,
        )
    };
    if from_replay && cached_status != Status::Starting {
        return Ok(None);
    }
    let observed = state
        .acp_supervisor
        .native_handoff_store(&frame.session_id, &assigned_id)
        .await;
    let projected = if matches!(cached_status, Status::Error | Status::Starting) {
        match frame.sidebar_status {
            Some(projected) => Some(projected),
            None => {
                state
                    .session_service
                    .sidebar_status_at(&frame.session_id, frame.seq)
                    .await
            }
        }
    } else {
        None
    };
    let owner = state.clone();
    let id = frame.session_id.clone();
    let issuing_epoch = frame.worker_generation;
    let assignment_seq = frame.seq;
    let saved = tokio::task::spawn_blocking(
        move || -> anyhow::Result<Option<(String, crate::time::Timestamp)>> {
            #[cfg(test)]
            let _paused = pause_kept_write_for_test(&id);
            let native = crate::server::session_store::NativeSessionStore::open_own_profile(
                owner.clone(),
                &profile,
            )?;
            let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
            let admission = owner
                .acp_supervisor
                .current_lease(&id)
                .filter(|lease| {
                    issuing_epoch == Some(lease.epoch())
                        && (!from_replay
                            || lease
                                .retirement()
                                .assigned_seq
                                .load(std::sync::atomic::Ordering::Acquire)
                                == assignment_seq)
                })
                .and_then(|lease| lease.admission())
                .filter(|admission| {
                    admission.generation == generation
                        && admission.store.storage().profile() == profile
                });
            if from_replay && admission.is_none() {
                return Ok(None);
            }
            let admitted_scope = if let Some(admission) = admission {
                let admitted_store = admission.store.storage();
                admitted_store.verify_bound_profile()?;
                anyhow::ensure!(
                    admitted_store.bound_profile_identity()?
                        == native.storage().bound_profile_identity()?,
                    crate::session::LifecycleReservationError::Superseded
                );
                true
            } else {
                false
            };
            let startup_recovered = projected == Some(Status::Idle)
                && assignment_follows_startup_error(&owner.acp_event_store, &id, assignment_seq);
            let mut repair_status = None;
            let change = AcpSessionChange::Assigned(assigned_id);
            native.commit(&mut |rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == id)
                    .ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    row.lifecycle_generation == generation
                        && conversation.matches(row)
                        && row.acp_session_id == previous_id
                        && row.is_structured()
                        && row
                            .terminal_handoff
                            .as_ref()
                            .is_none_or(|intent| intent.stage
                                == crate::session::TerminalHandoffStage::RetirementPending)
                        && issuing_epoch.is_none_or(|issued| owner
                            .acp_supervisor
                            .current_lease(&id)
                            .is_none_or(|lease| lease.epoch() == issued)),
                    crate::session::LifecycleReservationError::Superseded
                );
                // Validate the fresh canonical row inside the metadata commit, not
                // through LaunchAdmission's pre-birth display-title guard.
                let correlated = admitted_scope
                    && row.ensure_startable().is_ok()
                    && row.terminal_handoff.is_none()
                    && row.launch_is_finalized();
                if correlated
                    && cached_status == Status::Stopped
                    && !row.is_idle_dormant()
                    && matches!(
                        row.status,
                        Status::Starting | Status::Running | Status::Idle | Status::Waiting
                    )
                {
                    repair_status = Some(row.status);
                } else if correlated
                    && !row.is_idle_dormant()
                    && (cached_status == Status::Starting || startup_recovered)
                {
                    repair_status = Some(if projected == Some(Status::Error) {
                        Status::Error
                    } else {
                        Status::Idle
                    });
                }
                // The row may hold a newer change from the event log, or this one and then a tool
                // swap. A worker's own launch alone completes one the row already recorded.
                let newest = row.acp_change_seq < Some(assignment_seq)
                    || (row.acp_change_seq == Some(assignment_seq)
                        && (correlated || issuing_epoch.is_none()));
                if newest {
                    apply_acp_session_change(row, &id, Some(&change), correlated, true);
                    row.acp_change_seq = Some(assignment_seq);
                }
                if correlated && newest {
                    row.attest_launch_default_store(observed.as_ref());
                    if let AcpSessionChange::Assigned(assigned) = &change {
                        row.record_observed_acp_store(assigned, observed.as_ref());
                    }
                }
                Ok(())
            })?;
            if let Some(status) = repair_status {
                let _publication = owner.publication.blocking_write();
                let mut rows = owner.instances.blocking_write();
                if let Some(row) = rows.iter_mut().find(|row| {
                    row.id == id
                        && row.source_profile == profile
                        && row.lifecycle_generation == generation
                        && row.status == cached_status
                        && !row.is_idle_dormant()
                        && issuing_epoch.is_some_and(|issued| {
                            owner
                                .acp_supervisor
                                .current_lease(&id)
                                .is_some_and(|lease| {
                                    lease.epoch() == issued
                                        && (!from_replay
                                            || lease
                                                .retirement()
                                                .assigned_seq
                                                .load(std::sync::atomic::Ordering::Acquire)
                                                == assignment_seq)
                                })
                        })
                }) {
                    if cached_status == Status::Starting {
                        let retired = owner.acp_supervisor.retired_through(&id);
                        let retry = owner
                            .retry_starting
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !retry.get(&id).is_some_and(|attempt| {
                            attempt.epoch == issuing_epoch
                                && !attempt.rolled_back
                                && assignment_seq > attempt.retired_through(retired)
                        }) {
                            return Ok(None);
                        }
                    }
                    let old = row.status;
                    let idle_before = row.last_idle_at;
                    apply_status_intent(row, StatusPolicy::Heal, status, &owner.status_tx);
                    settle_retry_starting(&owner.retry_starting, row, old);
                    if row.status != old {
                        owner
                            .mutation_epoch
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        owner.runtime.request_publish();
                    }
                    return Ok(row
                        .last_idle_at
                        .filter(|at| Some(*at) != idle_before)
                        .map(|at| (profile, at)));
                }
            }
            Ok(None)
        },
    )
    .await;
    match saved {
        Ok(Err(error))
            if error.is::<crate::session::LifecycleReservationError>()
                || error.is::<crate::session::SessionGone>() =>
        {
            Ok(None)
        }
        Ok(saved) => saved,
        Err(error) => Err(error.into()),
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

/// Seed each structured session's `Instance.status` from its event log at
/// daemon startup, before workers and the acp event listener start, so a
/// session that was mid-turn when the previous daemon died doesn't render Idle
/// until its next live event (#1103).
///
/// A busy row, whose runner may reattach, folds before this returns, so its
/// fold is warm. A quiet row whose control checkpoint is at its log head seeds
/// from it without folding; one a short tail behind folds before this returns.
/// Folds start from the whole log if the checkpoint proves unusable. The rest
/// are left in [`AppState::boot_seeds`] and seeded by the returned task, or
/// earlier by [`seed_boot_status`].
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
        let projected = match usable {
            // A busy row's runner may reattach and stream into a cold fold.
            _ if matches!(
                boot_row.status,
                Status::Running | Status::Waiting | Status::Error
            ) =>
            {
                folded_sidebar_status(&state.session_service, &id).await
            }
            Some(head) if head.last_seq == head.head_seq && head.sidebar_status.is_some() => {
                head.sidebar_status
            }
            Some(head)
                if head.last_seq < head.head_seq
                    && head.head_seq - head.last_seq <= CHECKPOINT_INTERVAL =>
            {
                folded_sidebar_status(&state.session_service, &id).await
            }
            _ => {
                deferred.push((id, boot_row));
                continue;
            }
        };
        let Some(projected) = projected else {
            continue;
        };
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
            apply_status_seed(inst, projected, &state.status_tx);
        }
    }
    // No worker runs yet, so these heads are the logs this daemon did not see.
    let store = Arc::clone(&state.acp_event_store);
    let deferred = tokio::task::spawn_blocking(move || {
        deferred
            .into_iter()
            .map(|(id, row)| {
                let head = store.highest_seq(&id);
                (id, BootSeed { row, head })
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
#[derive(Clone, Copy, Debug)]
pub(crate) struct BootSeed {
    row: BootRow,
    head: u64,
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
            .filter(|(id, head)| store.highest_seq(id) > *head)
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
    let Some(BootSeed {
        row: boot_row,
        head: boot_head,
    }) = lock_boot_seeds(&state.boot_seeds).get(id).copied()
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
    let projected = if moved {
        None
    } else {
        boot_head_status(state, id, boot_head).await
    };
    let changed = {
        // Orders the commit against every publish, so one projects it and drains its note.
        let _publication = state.publication.write().await;
        let mut instances = state.instances.write().await;
        if lock_boot_seeds(&state.boot_seeds).remove(id).is_none() {
            return;
        }
        state.acp_control_cache.unmark(id);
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
        let Some(projected) = projected else {
            return;
        };
        // Consumers may already listen; this corrects the boot row, not a live move.
        if let Some(prev) = commit_status_seed(inst, projected) {
            publish_boot_seed(&state.status_tx, inst, prev);
        }
        let changed = inst.status != boot_row.status;
        if changed {
            state
                .runtime
                .note_boot_seed(id.to_owned(), boot_row.status, inst.status);
        }
        changed
    };
    if changed {
        state.note_row_mutation();
        state.runtime.request_publish();
    }
}

/// The sidebar status at a deferred session's boot head, or `None` once its
/// seed is gone. Any hydrate of the session records it on the way past, so the
/// seed and the fold share one replay; only a fold warmed before the boot mark
/// replays to it again.
async fn boot_head_status(state: &AppState, id: &str, boot_head: u64) -> Option<Status> {
    state.session_service.fold_control_state(id).await;
    match state.acp_control_cache.marked_status(id) {
        Some(status) => Some(status),
        None => {
            boot_seed_head(&state.boot_seeds, id)?;
            state.session_service.sidebar_status_at(id, boot_head).await
        }
    }
}

/// The folded sidebar status, or `None` for a session with no events yet.
pub(crate) async fn folded_sidebar_status(
    service: &crate::server::session_service::SessionService,
    id: &str,
) -> Option<Status> {
    let fold = service.fold_control_state(id).await;
    (fold.last_seq > 0).then(|| fold.sidebar_status())
}

pub(crate) fn apply_status_seed(
    inst: &mut Instance,
    projected: Status,
    status_tx: &broadcast::Sender<StatusChange>,
) {
    if let Some(prev) = commit_status_seed(inst, projected) {
        publish_status_change(status_tx, inst, prev);
    }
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

/// The seq a fold's projection speaks for, for [`retired_before_retry`]: `last_seq`, unless a
/// Retry owns the row and no status-bearing event lies past its cutoff, when it is `None`: the
/// projection is the retired worker's alone. An unrelated event, such as a summary, advances
/// `last_seq` without the new worker reporting. `None` is not a seq because the cutoff it was
/// judged against can be an install's provisional one, which a later read no longer sees.
pub(crate) async fn status_evidence_seq(
    retry_starting: &RetryStarting,
    service: &crate::server::session_service::SessionService,
    id: &str,
    last_seq: u64,
) -> Option<u64> {
    let retired = service.acp_supervisor.retired_through(id);
    let cutoff = retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .map(|owner| owner.retired_through(retired));
    let evidence = match cutoff {
        Some(cutoff) if !service.reports_status_after(id, cutoff, last_seq).await => None,
        _ => Some(last_seq),
    };
    #[cfg(test)]
    retry_test_gate::RevertGate::wait(&format!("{id}#evidence")).await;
    evidence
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
fn report_failure_after_rollback(inst: &mut Instance, status_tx: &broadcast::Sender<StatusChange>) {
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
        return;
    }
    apply_status_intent(inst, StatusPolicy::Authoritative, Status::Error, status_tx);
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

    /// A resumed stop's `Starting`, armed before its sandbox is prepared so the row never shows
    /// the resume's `Idle` while it waits; [`Self::admit`] gives it the launch's epoch. `None`
    /// for any other origin, or a row already `Starting`: only admission proves an earlier
    /// attempt is no longer launching, so a takeover waits for [`Self::begin`]. Callers hold the
    /// session's launch exclusion.
    pub(crate) async fn prepare(
        state: &Arc<AppState>,
        id: &str,
        origin: RetryOrigin,
    ) -> Option<Self> {
        if origin != RetryOrigin::ResumedStop {
            return None;
        }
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
        // Under the owner lock, where a failed attempt allocates its startup error.
        let watermark = state.acp_supervisor.latest_seq(id);
        let took_over = inst.status == Status::Starting;
        let origin = match (inst.status, owners.get(id)) {
            (Status::Starting, _) if epoch.is_none() => return None,
            (Status::Starting, Some(earlier)) if !earlier.rolled_back => earlier.origin,
            (Status::Starting, _) => return None,
            _ => {
                apply_status_intent(
                    inst,
                    retry_policy(origin),
                    Status::Starting,
                    &state.status_tx,
                );
                if inst.status != Status::Starting {
                    return None;
                }
                state.note_row_mutation();
                state.runtime.request_publish();
                origin
            }
        };
        owners.insert(
            id.to_string(),
            RetryAttempt {
                attempt,
                watermark,
                epoch,
                origin,
                rolled_back: false,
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

    /// The launch failed with `error`: for a resumed stop, the Agent's startup error when the Agent
    /// failed to start. A refusal the handler answers itself rolls back quietly, as does a failure
    /// the supervisor already reported: it parks a rate-limited session, and publishes an
    /// incompatible Agent's own startup error.
    pub(crate) fn fail(mut self, agent: &str, error: &crate::acp::supervisor::SupervisorError) {
        use crate::acp::{acp_client::AcpError, supervisor::SupervisorError as E};
        let agent_failed = match error {
            E::Acp(AcpError::RateLimited(_) | AcpError::IncompatibleAgent(_)) => false,
            E::Acp(_) | E::InvalidAgentCommand(_) => true,
            E::UnknownSession(_)
            | E::UnknownAgent(_)
            | E::AgentRetired(_)
            | E::AgentNotAllowed(_)
            | E::AlreadyRunning(_)
            | E::RestartInProgress(_)
            | E::CapacityFull { .. }
            | E::SpawnCancelled(_)
            | E::PurgeInProgress(_)
            | E::TeardownPending(_)
            | E::Superseded(_)
            | E::Blocked(_)
            | E::SandboxRequired(_)
            | E::StopSuperseded(_)
            | E::SessionGone(_)
            | E::NativeStoreUnavailable
            | E::EventStoreUnavailable(_) => false,
        };
        if agent_failed {
            self.failure = Some(RetryFailure {
                message: format!("Failed to start structured view agent {agent:?}: {error}"),
                cause: error.startup_cause(),
                exclusion: None,
            });
        }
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
        self.state
            .runtime
            .work
            .spawn("server.acp.retry_starting_revert", async move {
                revert_retry_starting(&state, &id, attempt, epoch, origin, failure).await;
            });
    }
}

async fn revert_retry_starting(
    state: &AppState,
    id: &str,
    attempt: u64,
    epoch: Option<u64>,
    origin: RetryOrigin,
    failure: Option<RetryFailure>,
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
    let failure = failure.filter(|_| origin == RetryOrigin::ResumedStop);
    {
        let mut owners = state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A newer frame settled the row, or a later attempt owns it now.
        match owners.get_mut(id) {
            Some(owner) if owner.attempt == attempt && !owner.rolled_back => {
                owner.rolled_back = failure.is_none();
            }
            _ => return,
        }
    }
    if let Some(inst) = instances
        .iter_mut()
        .find(|i| i.id == id && i.status == Status::Starting)
    {
        if let Some(RetryFailure {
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
                owners: &state.retry_starting,
                id,
                attempt,
            };
            if let Some(persisted) = state
                .acp_supervisor
                .queue_startup_error_for(id, message, cause, claim)
            {
                persisted.wait();
            }
            return;
        }
        let restored = commit_status_intent(
            inst,
            StatusPolicy::Authoritative,
            status_before_retry(origin),
        );
        tracing::info!(
            target: "acp.retry_starting",
            session = %id,
            attempt,
            restored = restored.is_some(),
            "Retry launch failed; rolled back its Starting"
        );
        if let Some(prev) = restored {
            crate::server::push::publish_retry_rollback(&state.status_tx, inst, prev);
        }
        state.note_row_mutation();
        drop(instances);
        state.runtime.request_publish();
    }
}

/// Fold a projected status into an `Instance` under `policy`. Pure mutation;
/// callers hold the write lock. Sends a `StatusChange` on
/// `status_tx` so push notifications and the dashboard see the
/// transition like any tmux-driven one.
pub(crate) fn apply_status_intent(
    inst: &mut Instance,
    policy: StatusPolicy,
    target: Status,
    status_tx: &broadcast::Sender<StatusChange>,
) {
    if let Some(prev) = commit_status_intent(inst, policy, target) {
        publish_status_change(status_tx, inst, prev);
    }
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

/// The profile holding `id` now. Under the profile namespace read guard it cannot move.
async fn current_profile(instances: &RwLock<Vec<Instance>>, id: &str) -> Option<String> {
    let rows = instances.read().await;
    rows.iter()
        .find(|row| row.id == id)
        .map(|row| row.source_profile.clone())
}

/// Stamp `at` on the profile holding `id` once a profile rename is out of the way.
async fn persist_idle_stamp(state: Arc<AppState>, id: String, at: crate::time::Timestamp) {
    let _namespace = state.profile_namespace.read().await;
    if let Some(profile) = current_profile(&state.instances, &id).await {
        persist_last_idle_at(state.file_watch.clone(), id, profile, at).await;
    }
}

/// Write `at` into the row's `last_idle_at` on disk, never moving it back. Structured rows get no
/// passive status patch, so without this a daemon restart drops the stamp.
async fn persist_last_idle_at(
    file_watch: std::sync::Arc<crate::file_watch::FileWatchService>,
    id: String,
    profile: String,
    at: crate::time::Timestamp,
) {
    let _ = api::persist_session_update(profile, "acp idle time", file_watch, move |all| {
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
    namespace: &RwLock<()>,
    instances: &RwLock<Vec<Instance>>,
    service: &crate::server::session_service::SessionService,
    instance_locks: &RwLock<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    status_tx: &broadcast::Sender<StatusChange>,
    retry_starting: &RetryStarting,
    boot_seeds: &BootSeeds,
) -> usize {
    let file_watch = &service.file_watch;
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
        let fold = service.fold_control_state(&id).await;
        if fold.last_seq == 0 {
            continue;
        }
        let projected = fold.sidebar_status();
        let Some(newest_status_seq) =
            status_evidence_seq(retry_starting, service, &id, fold.last_seq).await
        else {
            continue;
        };
        // Same snapshot-around-apply as the live path, so "the transition that
        // was actually applied" means the same thing in both.
        let _namespace = namespace.read().await;
        let (unread_profile, idle_stamp) = {
            let mut guard = instances.write().await;
            let Some(inst) = guard.iter_mut().find(|i| i.id == id) else {
                continue;
            };
            if !inst.is_structured() {
                continue;
            }
            let old_status = inst.status;
            let idle_before = inst.last_idle_at;
            let retired = service.acp_supervisor.retired_through(&id);
            if take_rolled_back_retry(
                retry_starting,
                &inst.id,
                newest_status_seq,
                projected,
                retired,
            ) {
                report_failure_after_rollback(inst, status_tx);
            } else if !retired_before_retry(retry_starting, inst, newest_status_seq, retired) {
                apply_status_intent(inst, StatusPolicy::Authoritative, projected, status_tx);
                settle_retry_starting(retry_starting, inst, old_status);
            }
            (
                should_mark_acp_unread(inst, old_status, unread_enabled)
                    .then(|| inst.source_profile.clone()),
                inst.last_idle_at
                    .filter(|_| inst.last_idle_at != idle_before)
                    .map(|at| (at, inst.source_profile.clone())),
            )
        };
        if let Some(profile) = unread_profile {
            let lock = instance_lock_in(instance_locks, &id).await;
            let idle_at = idle_stamp.map(|(at, _)| at);
            if persist_and_mirror_unread(
                instances,
                &lock,
                file_watch.clone(),
                &id,
                profile,
                idle_at,
            )
            .await
            {
                marked += 1;
            }
        } else if let Some((at, profile)) = idle_stamp {
            persist_last_idle_at(file_watch.clone(), id, profile, at).await;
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
    match change? {
        AcpSessionChange::Assigned(new_id) => {
            let same_acp_session = inst.acp_session_id.as_deref() == Some(new_id.as_str());
            if !assignment_scoped {
                let pin_matches = matches!(&inst.resume_intent,
                    crate::session::ResumeIntent::Use(target) if target == new_id);
                let contradicts_choice = match &inst.resume_intent {
                    crate::session::ResumeIntent::Default => false,
                    crate::session::ResumeIntent::Use(target) => target != new_id,
                    crate::session::ResumeIntent::Cleared
                    | crate::session::ResumeIntent::Fork { .. } => true,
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
            // #2276.
            let cleared_import_pending = if assignment_scoped && same_acp_session {
                inst.import_pending.take().unwrap_or(false)
            } else {
                false
            };
            if same_acp_session {
                // Same id (a reattach / session/load reuses it).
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
                inst.fork_parent_session_id = None;
                inst.fork_children = None;
                inst.import_pending = None;
            }
            if !assignment_scoped
                || !matches!(inst.resume_intent, crate::session::ResumeIntent::Default)
            {
                return Some(inst.source_profile.clone());
            }
        }
        AcpSessionChange::Reset(reason) => {
            tracing::info!(
                target: "acp.event_listener",
                session = %session_id,
                %reason,
                "clearing stored ACP session id after a context reset (session/load or session/fork failure)"
            );
            inst.acp_session_id = None;
            // A failed structured fork fails its spawn and keeps the marker; a reset
            // that still finds one pending drops it with the conversation it seeded.
            if inst.fork_pending.take().is_some() {
                inst.fork_parent_session_id = None;
                inst.fork_children = None;
                inst.import_pending = None;
            }
        }
        AcpSessionChange::Dropped => return None,
        AcpSessionChange::Cleared => {
            tracing::info!(
                target: "acp.event_listener",
                session = %session_id,
                "clearing stored ACP session id after a user /clear"
            );
            // For a profile that forwards its clear alias, AoE never learns the adapter's
            // post-clear conversation id, so the only way to stop a restart from
            // resurrecting the pre-clear conversation via session/load is to drop the
            // stored id now and force a fresh session/new.
            inst.acp_session_id = None;
            inst.fork_pending = None;
            inst.fork_parent_session_id = None;
            inst.fork_children = None;
            inst.import_pending = None;
        }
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

/// What an event tells the ACP-session-id listener to do. `None` means
/// the event is irrelevant. Extracted so the JSON-shape parsing has a
/// pure-function test surface.
#[derive(Debug, PartialEq, Eq, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AcpSessionChange {
    Assigned(String),
    Reset(String),
    /// A user `/clear`: drop the stored resume id so the next worker
    /// restart starts a fresh `session/new` instead of resurrecting the
    /// pre-clear conversation via `session/load`. See #3080.
    Cleared,
    /// An assignment that was dropped. It changes nothing; only its seq is recorded.
    Dropped,
}

pub(super) fn derive_acp_session_change(event: &crate::acp::Event) -> Option<AcpSessionChange> {
    use crate::acp::Event;
    match event {
        Event::AcpSessionAssigned { acp_session_id } => {
            Some(AcpSessionChange::Assigned(acp_session_id.clone()))
        }
        Event::SessionContextReset { reason } => Some(AcpSessionChange::Reset(reason.clone())),
        Event::SessionCleared => Some(AcpSessionChange::Cleared),
        _ => None,
    }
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
    use crate::acp::protocol::AcpBroadcastFrame;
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
        inst.view = crate::session::View::Structured;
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
    /// `status_poll.rs`) locks for the tmux poller.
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
        inst.view = crate::session::View::Structured;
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

    /// Lag replay, the other finding on #3530: the ACP broadcast tells a lagged
    /// receiver only how many frames it missed, never which, so a dropped
    /// `Stopped` would lose the turn-end mark permanently (unlike status, which
    /// is level-triggered and re-derives from any later event). The events are
    /// durable, so recovery reads the log.
    ///
    /// Three rows in one pass, all with a durable `Stopped` as their latest
    /// lifecycle event, so the discriminator is the row rather than the event:
    /// only the structured row still sitting at `Running` represents a turn that
    /// ended unobserved.
    #[tokio::test]
    #[serial_test::serial]
    async fn recover_structured_unread_after_lag_marks_only_a_missed_turn_end() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::set_unread_enabled(true);

        let profile = "acp-unread-lag-replay";

        // The turn ended while the listener was lagged.
        let mut missed = Instance::new("acp-missed", "/tmp/acp");
        missed.view = crate::session::View::Structured;
        missed.source_profile = profile.to_string();
        missed.status = Status::Running;

        // Already reconciled.
        let mut already = Instance::new("acp-already-idle", "/tmp/acp");
        already.view = crate::session::View::Structured;
        already.source_profile = profile.to_string();
        already.status = Status::Idle;

        // A terminal row is not this producer's to touch at all.
        let mut terminal = Instance::new("tmux-row", "/tmp/tmux");
        terminal.source_profile = profile.to_string();
        terminal.status = Status::Running;

        let (missed_id, already_id, terminal_id) =
            (missed.id.clone(), already.id.clone(), terminal.id.clone());
        let rows = vec![missed.clone(), already.clone(), terminal.clone()];
        seed_profile_store(profile, rows.clone());

        let state = test_support::build_test_app_state(vec![]);
        for id in [&missed_id, &already_id, &terminal_id] {
            state
                .acp_event_store
                .record(
                    id,
                    1,
                    &crate::acp::Event::Stopped {
                        reason: "prompt_complete".into(),
                        initiator: None,
                    },
                )
                .expect("record stopped");
        }
        let instances = RwLock::new(rows);
        let locks = RwLock::new(std::collections::HashMap::new());
        let (status_tx, _rx) = broadcast::channel(16);

        let marked = recover_structured_unread_after_lag(
            &state.profile_namespace,
            &instances,
            &state.session_service,
            &locks,
            &status_tx,
            &state.retry_starting,
            &state.boot_seeds,
        )
        .await;

        assert_eq!(marked, 1, "only the missed turn-end is a fresh mark");

        let guard = instances.read().await;
        let row = |id: &str| guard.iter().find(|i| i.id == id).expect("row").clone();

        let missed = row(&missed_id);
        assert_eq!(
            missed.status,
            Status::Idle,
            "replay applies the missed Stopped"
        );
        assert!(missed.unread, "and marks the turn that ended unobserved");
        let missed_disk = load_profile_row(profile, &missed_id).expect("row");
        assert!(
            missed_disk.unread,
            "the replayed mark must be durable, not memory-only"
        );
        assert!(missed.last_idle_at.is_some());
        assert_eq!(
            missed_disk.last_idle_at, missed.last_idle_at,
            "the replayed idle entry is durable too"
        );

        assert!(
            !row(&already_id).unread,
            "an already-reconciled row has no transition left, so no second mark"
        );
        assert_eq!(
            row(&terminal_id).status,
            Status::Running,
            "a terminal row is left entirely to the tmux poller"
        );
        assert!(!row(&terminal_id).unread);
    }

    #[tokio::test]
    async fn a_retired_workers_assigned_id_does_not_wake_a_committed_stop() {
        for live in [false, true] {
            let _app_dir = crate::session::test_support::isolate_app_dir();
            let mut inst = Instance::new("acp-session", "/tmp/acp");
            inst.source_profile = "listener-retired-identity".into();
            inst.view = crate::session::View::Structured;
            inst.status = Status::Stopped;
            inst.idle_dormant_since = Some(crate::time::Timestamp::now());
            let id = inst.id.clone();
            let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let state = test_support::build_test_app_state(vec![inst]);
            test_support::refresh_canonical_metadata_for_test(&state).await;
            let generation = state.acp_supervisor.test_insert_worker(&id).await;
            if !live {
                state.acp_supervisor.test_remove_worker(&id).await;
            }
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let gate = pause_assignment_listener_for_test(&id, 1);
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    session_id: id.clone(),
                    seq: 1,
                    event: Arc::new(crate::acp::Event::AcpSessionAssigned {
                        acp_session_id: "assigned-acp-id".to_string(),
                    }),
                    worker_generation: Some(generation),
                    sidebar_status: Some(Status::Idle),
                    recorded_at: None,
                })
                .expect("listener is subscribed");
            let timeout = std::time::Duration::from_secs(5);
            tokio::time::timeout(timeout, gate.arrived)
                .await
                .expect("assignment reached listener")
                .expect("listener gate");
            gate.release.send(()).expect("release assignment");
            tokio::time::timeout(timeout, gate.applied)
                .await
                .expect("assignment processed")
                .expect("listener application");
            let memory = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .cloned()
                .expect("instance");
            let disk = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .expect("row");
            let expected_id = Some("assigned-acp-id");
            assert_eq!(disk.acp_session_id.as_deref(), expected_id, "live={live}");
            assert_eq!(memory.acp_session_id.as_deref(), expected_id, "live={live}");
            // Retained identity does not grant readiness or change dormancy.
            for row in [&memory, &disk] {
                assert_eq!(row.status, Status::Stopped, "live={live}");
                assert!(row.idle_dormant_since.is_some(), "live={live}");
            }
            listener.abort();
            let _ = listener.await;
        }
    }
    /// End to end over `acp_event_listener` itself, the path that actually
    /// closes #3181. The predicate table and the TUI ownership tests all pass
    /// even if the snapshot is taken *after* `apply_status_intent`, the persist
    /// is dropped, or the mirror is reordered, because none of them run the
    /// listener. This one drives a real `Event::Stopped` frame through the
    /// broadcast and asserts both halves of the write.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_marks_a_finished_turn_unread_on_disk_and_in_memory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::set_unread_enabled(true);

        let profile = "acp-listener-turn-end";
        let mut inst = Instance::new("acp-session", "/tmp/acp");
        inst.view = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        // Mid-turn, so the incoming Stopped is a real Running -> Idle edge.
        inst.status = Status::Running;
        let id = inst.id.clone();
        seed_profile_store(profile, vec![inst.clone()]);

        let state = test_support::build_test_app_state(vec![inst]);
        // Events are persisted before they are broadcast.
        let stopped = crate::acp::Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        state
            .acp_event_store
            .record(&id, 1, &stopped)
            .expect("record");
        // At startup the reconciler can publish before the listener task first runs (#6718).
        let listener = acp_event_listener(state.clone());

        // The turn ends.
        state
            .acp_events_tx
            .send(AcpBroadcastFrame {
                session_id: id.clone(),
                seq: 1,
                event: Arc::new(stopped),
                worker_generation: None,
                sidebar_status: None,
                recorded_at: None,
            })
            .expect("listener is subscribed");
        let listener = tokio::spawn(listener);

        // The listener owns the write, so poll rather than sleeping a fixed
        // interval: the persist is a real flock'd file write. Wait on the
        // *mirror*, which is the last step, so this cannot abort the listener
        // in between the disk write and the mirror and then blame the mirror.
        let mut mirrored = false;
        for _ in 0..500 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if state
                .instances
                .read()
                .await
                .iter()
                .any(|i| i.id == id && i.unread)
            {
                mirrored = true;
                break;
            }
        }
        listener.abort();
        let _ = listener.await;

        assert!(
            mirrored,
            "daemon memory must mirror the mark, so /api/sessions reports it"
        );
        assert!(
            load_profile_row(profile, &id).is_some_and(|i| i.unread),
            "and the mark must be durable, which is the #3181 fix; a memory-only \
             mark is dropped by the next reload"
        );
        let instances = state.instances.read().await;
        let row = instances.iter().find(|i| i.id == id).expect("row present");
        assert_eq!(row.status, Status::Idle, "the Stopped applied");
    }

    /// A startup error whose event-store write failed is substituted by the
    /// sink and never reaches the log or the fold; the frame alone must still
    /// move the row to Error.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_applies_a_startup_error_that_never_reached_the_log() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let mut inst = Instance::new("acp-unpersisted", "/tmp/acp");
        inst.view = crate::session::View::Structured;
        inst.status = Status::Idle;
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);

        let listener = tokio::spawn(acp_event_listener(state.clone()));
        state
            .acp_events_tx
            .send(AcpBroadcastFrame {
                session_id: id.clone(),
                seq: 7,
                event: Arc::new(crate::acp::Event::startup_error(
                    "event store write failed at seq 7",
                )),
                worker_generation: None,
                sidebar_status: None,
                recorded_at: None,
            })
            .expect("listener is subscribed");

        let row = await_row(
            &state,
            &id,
            |i| i.status == Status::Error,
            "a non-persisted startup error must turn the row Error",
        )
        .await;
        listener.abort();
        let _ = listener.await;
        assert_eq!(row.status, Status::Error);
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
            inst.view = crate::session::View::Structured;
            inst.status = Status::Error;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.hydrate_seqs([(id.clone(), 5)]);
            let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .expect("an Error row starts");
            guard.disarm();
            let mut changes = state.status_tx.subscribe();

            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let frame = |seq, event: Event, sidebar_status| AcpBroadcastFrame {
                session_id: id.clone(),
                seq,
                event: Arc::new(event),
                worker_generation: None,
                sidebar_status,
                recorded_at: None,
            };
            let retired = Event::Stopped {
                reason: "user_stopped".into(),
                initiator: None,
            };
            for frame in [
                frame(5, retired, Some(Status::Stopped)),
                frame(6, fresh, Some(want)),
            ] {
                state
                    .acp_events_tx
                    .send(frame)
                    .expect("listener is subscribed");
            }

            let change = tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
                .await
                .expect("the new worker's frame moves the row")
                .expect("status channel open");
            listener.abort();
            let _ = listener.await;
            assert_eq!(
                (change.old, change.new),
                (Status::Starting, want),
                "{want:?}"
            );
            assert!(changes.try_recv().is_err(), "{want:?}: one change only");
            assert!(state.retry_starting.lock().unwrap().is_empty(), "{want:?}");
        }
    }

    /// #5921: lag recovery after a Retry's rollback treats the new worker's Error as the
    /// attempt's failure, as the listener does: the Error row notifies it once, whether or not an
    /// incompatible agent's Error came first. A fold the retired
    /// worker wrote doesn't move the restored status. Every row runs before the assertion.
    #[tokio::test]
    #[serial_test::serial]
    async fn lag_recovery_reports_a_retry_failure_after_its_rollback() {
        use crate::acp::Event;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let incompatible = || Event::IncompatibleAgent {
            detail: crate::acp::state::StartupErrorDetail::MissingAgentInfo {
                expected_package: "pkg".into(),
                required: Some("1.0.0".into()),
                install_command: "install".into(),
                auto_install: false,
            },
        };
        let turn_end = || Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        // (the new worker's events after the retired worker's turn end at seq 1, errored pushes)
        let cases = [
            (vec![Event::startup_error("spawn failed")], 1),
            (
                vec![incompatible(), Event::startup_error("spawn failed")],
                1,
            ),
            // Only the retired worker's turn end: the restored Error stays.
            (vec![], 0),
        ];
        let mut mismatches = Vec::new();
        for (later, pushes) in cases {
            let case = format!("{} new events", later.len());
            let mut inst = stopped_structured_instance();
            inst.status = Status::Error;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state
                .acp_event_store
                .record(&id, 1, &turn_end())
                .expect("record");
            state.acp_supervisor.hydrate_seqs([(id.clone(), 1)]);
            let mut changes = state.status_tx.subscribe();
            drop(
                RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                    .await
                    .expect("the row starts"),
            );
            drained(&state).await;
            for (seq, event) in (2..).zip(later) {
                state
                    .acp_event_store
                    .record(&id, seq, &event)
                    .expect("record");
            }
            recover_structured_unread_after_lag(
                &state.profile_namespace,
                &state.instances,
                &state.session_service,
                &state.instance_locks,
                &state.status_tx,
                &state.retry_starting,
                &state.boot_seeds,
            )
            .await;
            let mut seen = Vec::new();
            while let Ok(change) = changes.try_recv() {
                seen.push(change);
            }
            let got = (
                state.instances.read().await[0].status,
                crate::server::push::errors_pushed(seen.iter().cloned()),
                state
                    .retry_starting
                    .lock()
                    .unwrap()
                    .get(&id)
                    .map(RetryAttempt::is_rolled_back),
            );
            let owner = (pushes == 0).then_some(true);
            if got != (Status::Error, pushes, owner) {
                let steps: Vec<_> = seen
                    .iter()
                    .map(|c| (c.old, c.new, c.restores_prior))
                    .collect();
                mismatches.push(format!(
                    "{case}: (status, errored pushes, owner) {got:?}, changes {steps:?}"
                ));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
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

    /// A resumed stop's Agent failing to start publishes its startup error. A refusal the
    /// response answers, or a failure the supervisor already reported, publishes nothing and puts
    /// back the `Idle` the resume saved, as a rollback.
    #[tokio::test]
    #[serial_test::serial]
    async fn only_a_resumed_stops_own_failure_is_published() {
        use crate::acp::supervisor::SupervisorError;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        for (case, error) in [
            (
                "spawn-failed",
                SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn("boom".into())),
            ),
            (
                "agent-exited",
                SupervisorError::Acp(crate::acp::acp_client::AcpError::AgentExited),
            ),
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
                SupervisorError::Acp(crate::acp::acp_client::AcpError::RateLimited(Box::new(
                    crate::acp::state::RateLimitInfo {
                        status: "limited".into(),
                        resets_at: None,
                        kind: "usage".into(),
                    },
                ))),
            ),
            // The supervisor already published its startup error, which settles the row.
            (
                "incompatible",
                SupervisorError::Acp(crate::acp::acp_client::AcpError::IncompatibleAgent(
                    Box::new(crate::acp::acp_client::IncompatibleAgentError {
                        detail: crate::acp::state::StartupErrorDetail::InvalidProxyHello {
                            reason: "no hello".into(),
                        },
                        message: "incompatible".into(),
                    }),
                )),
            ),
        ] {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Idle;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            let mut changes = state.status_tx.subscribe();
            let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::ResumedStop, NO_LAUNCH)
                .await
                .expect("a resumed stop starts");
            guard.fail("codex", &error);
            drained(&state).await;
            let mut rolled_back = false;
            while let Ok(change) = changes.try_recv() {
                rolled_back |= change.new == Status::Idle && change.restores_prior;
            }
            let published = state
                .acp_event_store
                .replay_from(&id, 0)
                .into_iter()
                .filter(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
                .count();
            let row = (
                published,
                state.instances.read().await[0].status,
                rolled_back,
            );
            let reported = matches!(
                case,
                "spawn-failed" | "agent-exited" | "invalid-agent-command"
            );
            let want = if reported {
                (1, Status::Starting, false)
            } else {
                (0, Status::Idle, true)
            };
            assert_eq!(row, want, "{case}");
        }
    }

    /// A permanent purge that lands while a failed Retry's rollback is between
    /// releasing the rows and storing its startup error leaves the purged topic empty, and a row
    /// that later comes back under the same id still publishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn a_rollback_resuming_after_a_purge_leaves_its_topic_deleted() {
        use crate::acp::supervisor::SupervisorError;
        use retry_test_gate::BlockingGate;
        use std::time::{Duration, Instant};
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let errors = |state: &Arc<AppState>, id: &str| -> usize {
            state
                .acp_event_store
                .replay_from(id, 0)
                .into_iter()
                .filter(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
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
                .fail(
                    "codex",
                    &SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn("boom".into())),
                );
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
                        let _ = held.recv_timeout(Duration::from_secs(30));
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

    // A different-id assignment that is NOT consuming a fork (fork_pending is
    // None) must leave import_pending alone: that marker belongs to the import
    // flow, which lands on the same-id path, and clearing it here would block a
    // legitimate import retry from re-seeding the transcript.
    #[test]
    fn non_fork_assignment_preserves_import_pending() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;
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

    // A SessionContextReset from a plain session/load failure (no fork pending)
    // must clear the dead id but leave import_pending untouched: that marker
    // belongs to the import flow, and clearing it here would block a legitimate
    // import retry. Mirrors the non-fork assignment guard.
    #[test]
    fn reset_without_fork_pending_preserves_import_pending() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = Some("dead-id".into());
        inst.fork_pending = None;
        inst.import_pending = Some(true);

        let profile = apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Reset("session/load failed: gone".into())),
            false,
            true,
        );

        assert_eq!(inst.acp_session_id, None, "reset clears the dead id");
        assert_eq!(
            inst.import_pending,
            Some(true),
            "a non-fork reset must not consume import_pending"
        );
        assert!(profile.is_some(), "the reset must persist");
    }

    /// A clear commits only to the row of the lifecycle generation it was observed in.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_clear_from_an_older_generation_keeps_the_fork_markers() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("fork", "/tmp");
        row.view = crate::session::View::Structured;
        row.fork_pending = Some("parent".into());
        let (id, generation) = (row.id.clone(), row.lifecycle_generation);
        let state = test_support::build_native_test_app_state(vec![row]).await;
        for (observed, kept) in [(generation.wrapping_sub(1), true), (generation, false)] {
            let (state, id) = (state.clone(), id.clone());
            tokio::task::spawn_blocking(move || {
                let cleared = [(1, AcpSessionChange::Cleared)];
                persist_acp_session_change(
                    state,
                    "default",
                    &id,
                    observed,
                    &cleared,
                    &Replayed::default(),
                )
            })
            .await
            .unwrap()
            .unwrap();
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(
                disk[0].fork_pending.is_some(),
                kept,
                "generation {observed}"
            );
        }
    }

    /// A Starting fork row on a live worker whose clear the store refused while canonical
    /// health is degraded, with the worker's epoch.
    async fn refused_clear_behind_a_worker() -> (Arc<AppState>, String, u64) {
        let mut row = Instance::new("fork", "/tmp");
        row.view = crate::session::View::Structured;
        row.status = Status::Starting;
        row.acp_session_id = Some("old".into());
        row.fork_pending = Some("parent".into());
        // The refused clear takes seq 0.
        row.acp_change_seq = None;
        let (id, generation) = (row.id.clone(), row.lifecycle_generation);
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let supervisor = &state.acp_supervisor;
        let epoch = supervisor
            .test_insert_worker_with_native_handoff(&id, "new", None)
            .await;
        let expected = state.instances.read().await[0].clone();
        let (store, ()) = crate::server::session_store::NativeSessionStore::open_for_launch(
            state.clone(),
            &expected,
            (),
        )
        .await
        .unwrap();
        supervisor.current_lease(&id).unwrap().set_admission(Some(
            crate::acp::supervisor::LaunchAdmission {
                store,
                generation,
                namespace: Some(state.profile_namespace.clone()),
            },
        ));
        let attempt = RetryAttempt {
            attempt: 1,
            watermark: 0,
            epoch: Some(epoch),
            origin: RetryOrigin::Error,
            rolled_back: false,
        };
        state
            .retry_starting
            .lock()
            .unwrap()
            .insert(id.clone(), attempt);
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::ProfileData,
            profiles: vec!["default".into()],
        };
        let (owner, wanted) = (state.clone(), id.clone());
        let refused = tokio::task::spawn_blocking(move || {
            let cleared = Some((0, AcpSessionChange::Cleared));
            persist_or_keep(
                &owner,
                "default".into(),
                &wanted,
                generation,
                cleared,
                Some("old".into()),
            )
        })
        .await
        .unwrap();
        assert!(refused.is_err());
        (state, id, epoch)
    }

    fn assigned(id: &str, seq: u64, acp: &str, epoch: u64) -> AcpBroadcastFrame {
        AcpBroadcastFrame {
            session_id: id.to_owned(),
            seq,
            event: Arc::new(crate::acp::state::Event::AcpSessionAssigned {
                acp_session_id: acp.into(),
            }),
            worker_generation: Some(epoch),
            sidebar_status: Some(Status::Idle),
            recorded_at: None,
        }
    }

    /// A clear the store refuses is kept and lands on the reconciler's retry; an assignment
    /// observed while it waited then commits in full, unless its worker was replaced.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_clear_lands_on_the_retry() {
        for superseded in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, epoch) = refused_clear_behind_a_worker().await;
            let supervisor = &state.acp_supervisor;
            let frame = assigned(&id, 1, "new", epoch);
            persist_assigned_observation(&state, &frame, "new".into(), false).await;
            assert_eq!(state.instances.read().await[0].status, Status::Starting);
            if superseded {
                supervisor.test_respawn_worker(&id).await;
            }

            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            retry_unstored_session_changes(&state).await;
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert!(disk[0].fork_pending.is_none(), "{superseded}");
            let landed = (!superseded).then_some("new");
            assert_eq!(disk[0].acp_session_id.as_deref(), landed, "{superseded}");
            let status = if superseded {
                Status::Starting
            } else {
                Status::Idle
            };
            assert_eq!(
                state.instances.read().await[0].status,
                status,
                "{superseded}"
            );
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        }
    }

    /// A queued assignment survives its own refused or cancelled write after the clear lands,
    /// a stale or same-seq replay never replaces it, and the next retry applies it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queued_assignment_outlives_its_refused_write() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, epoch) = refused_clear_behind_a_worker().await;
        let observe = |seq, acp: &'static str, from_replay| {
            let (state, frame) = (state.clone(), assigned(&id, seq, acp, epoch));
            async move { persist_assigned_observation(&state, &frame, acp.into(), from_replay).await }
        };
        let queued = || {
            let kept = state.unstored_session_changes.lock().unwrap();
            let entry = kept.get(&id)?;
            let (frame, acp, _) = entry.assignment.as_ref()?;
            Some((frame.seq, acp.clone(), entry.changes.len()))
        };
        observe(2, "new", false).await;
        observe(1, "stale", true).await;
        observe(2, "replayed", true).await;
        assert_eq!(queued(), Some((2, "new".into(), 1)));

        let degraded = state.canonical_health.read().await.clone();
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        assert!(!flush_unstored_session_changes(&state, &id).await);
        *state.canonical_health.write().await = degraded;
        assert!(!drain_unstored_session_changes(&state, &id).await);
        assert_eq!(queued(), Some((2, "new".into(), 0)));
        // A drain cancelled mid-write keeps it.
        let rows = state.instances.write().await;
        let drain = drain_unstored_session_changes(&state, &id);
        assert!(futures_util::FutureExt::now_or_never(drain).is_none());
        drop(rows);
        assert_eq!(queued(), Some((2, "new".into(), 0)));

        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
    }

    /// A reset lands on its own profile under any failure that does not name it, a degraded start
    /// included, so a restart after the repair does not resume the old conversation.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_clear_lands_past_a_broken_neighbouring_profile() {
        use crate::daemon::{ReloadFailureCode as Code, RuntimeHealth};
        for case in ["neighbour", "metadata", "enumeration", "start"] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("fork", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("old".into());
            row.fork_pending = Some("parent".into());
            let (id, generation) = (row.id.clone(), row.lifecycle_generation);
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let app = crate::session::get_app_dir().unwrap();
            let broken = match case {
                "metadata" => app.join("workspace-ordering.json"),
                _ => crate::session::get_profile_dir("broken")
                    .unwrap()
                    .join("sessions.json"),
            };
            std::fs::write(&broken, b"{").unwrap();
            let health = match case {
                "enumeration" => RuntimeHealth::Degraded {
                    code: Code::ProfileEnumeration,
                    profiles: vec![],
                },
                "start" => RuntimeHealth::Degraded {
                    code: Code::ProfileData,
                    profiles: vec![],
                },
                _ => {
                    crate::server::reload::load_all_profiles(&state.file_watch)
                        .err()
                        .unwrap()
                        .health
                }
            };
            if case == "start" {
                *state.canonical_metadata.write().await = Default::default();
            }
            *state.canonical_health.write().await = health.clone();
            let (owner, wanted) = (state.clone(), id.clone());
            let result = tokio::task::spawn_blocking(move || {
                let reset = Some((1, AcpSessionChange::Reset("compacted".into())));
                persist_or_keep(&owner, "default".into(), &wanted, generation, reset, None)
            })
            .await
            .unwrap();
            assert!(result.is_ok(), "{case}");
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
            assert_eq!(*state.canonical_health.read().await, health, "{case}");
            // Restart once repaired: the fresh load seeds the next launch.
            drop(state);
            std::fs::remove_file(&broken).unwrap();
            let loaded = crate::server::reload::load_all_profiles(
                &crate::file_watch::FileWatchService::noop(),
            )
            .unwrap();
            let row = loaded.instances.iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.acp_session_id, None, "{case}");
            assert!(row.fork_pending.is_none(), "{case}");
        }
    }

    /// A clear its own unreadable profile refuses survives a restart that could not load the row,
    /// keeping its bytes and launches out until the repair lets it land, under the profile the
    /// row holds then.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_kept_clear_outlives_a_restart_until_its_profile_is_repaired() {
        for renamed in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("fork", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("old".into());
            row.fork_pending = Some("parent".into());
            let (id, generation) = (row.id.clone(), row.lifecycle_generation);
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let path = crate::session::get_profile_dir("default")
                .unwrap()
                .join("sessions.json");
            let intact = std::fs::read(&path).unwrap();
            let mut data: Vec<serde_json::Value> = serde_json::from_slice(&intact).unwrap();
            data.push(serde_json::json!({"id": 5, "path": 5}));
            std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
            let broken = std::fs::read(&path).unwrap();
            let failure = crate::server::reload::load_all_profiles(&state.file_watch)
                .err()
                .unwrap();
            *state.canonical_health.write().await = failure.health.clone();
            let (owner, wanted) = (state.clone(), id.clone());
            let cleared = Some((1, AcpSessionChange::Cleared));
            let refused = tokio::task::spawn_blocking(move || {
                persist_or_keep(
                    &owner,
                    "default".into(),
                    &wanted,
                    generation,
                    cleared,
                    Some("old".into()),
                )
            });
            assert!(refused.await.unwrap().is_err());
            if renamed {
                rename_unstored_session_changes(&state, "default", "renamed-away").await;
            }
            drop(state);
            assert_eq!(std::fs::read(&path).unwrap(), broken);
            assert!(!path.with_file_name("sessions.corrupt.jsonl").exists());

            // The restart could not load the row; a tick then must not drop the clear.
            let state = test_support::build_test_app_state_configured(vec![], |state| {
                state.unstored_session_changes = UnstoredSessionChanges::load();
            });
            *state.canonical_health.write().await = failure.health;
            retry_unstored_session_changes(&state).await;
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            let refused = launch.await.err().expect("a launch before the clear lands");
            assert!(refused.is::<SessionChangesUnsaved>(), "{refused:#}");

            std::fs::write(&path, &intact).unwrap();
            let loaded = crate::server::reload::load_all_profiles(&state.file_watch).unwrap();
            *state.instances.write().await = loaded.instances;
            *state.canonical_metadata.write().await = loaded.metadata;
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            retry_unstored_session_changes(&state).await;
            assert!(
                state.unstored_session_changes.lock().unwrap().is_empty(),
                "{renamed}"
            );
            assert!(!journal_path().unwrap().exists());
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id, None, "{renamed}");
            assert!(disk[0].fork_pending.is_none());
        }
    }

    /// An assignment queued behind a refused clear lands after it once a restart replays both.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queued_assignment_outlives_a_restart_behind_its_clear() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, epoch) = refused_clear_behind_a_worker().await;
        let frame = assigned(&id, 1, "new", epoch);
        persist_assigned_observation(&state, &frame, "new".into(), false).await;
        drop(state);

        let rows = test_support::load_instances_from_disk_for_test("default");
        let state = test_support::build_test_app_state_configured(rows, |state| {
            state.unstored_session_changes = UnstoredSessionChanges::load();
        });
        test_support::refresh_canonical_metadata_for_test(&state).await;
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
        assert!(disk[0].fork_pending.is_none());
        assert!(!journal_path().unwrap().exists());
    }

    /// An unreadable journal, one from a newer build included, is moved aside next to an earlier
    /// one with its bytes intact, and holds back resuming a stored conversation until removed.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_unreadable_journal_holds_resumes_back_until_removed() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("resumable", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let id = row.id.clone();
        let path = journal_path().unwrap();
        let earlier = path.with_file_name(QUARANTINE);
        std::fs::write(&earlier, b"earlier").unwrap();
        let bytes = br#"[{"id":"x","profile":"default","generation":0,"changes":["newer"]}]"#;
        std::fs::write(&path, bytes).unwrap();
        let state = test_support::build_test_app_state_configured(vec![row], |state| {
            state.unstored_session_changes = UnstoredSessionChanges::load();
        });
        test_support::seed_native_rows_for_test(&state).await;
        assert!(!path.exists());
        assert_eq!(std::fs::read(&earlier).unwrap(), b"earlier");
        let moved = path.with_file_name(format!("{QUARANTINE}.1"));
        assert_eq!(std::fs::read(&moved).unwrap(), bytes);

        let launch =
            || crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
        for removed in [false, true] {
            if removed {
                std::fs::remove_file(&earlier).unwrap();
                std::fs::remove_file(&moved).unwrap();
            }
            retry_unstored_session_changes(&state).await;
            match launch().await {
                Ok(_) => assert!(removed),
                Err(error) => assert!(!removed && error.is::<SessionChangesUnsaved>(), "{error:#}"),
            }
        }
    }

    /// An unreadable journal that could not be moved aside holds resumes back until it is removed,
    /// without a Daemon restart.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_unreadable_journal_left_in_place_holds_until_removed() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("resumable", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let id = row.id.clone();
        let path = journal_path().unwrap();
        std::fs::write(&path, b"{").unwrap();
        let state = test_support::build_test_app_state_configured(vec![row], |state| {
            state.unstored_session_changes = UnstoredSessionChanges {
                unreadable: true.into(),
                unreadable_in_place: true.into(),
                ..Default::default()
            };
        });
        test_support::seed_native_rows_for_test(&state).await;
        for removed in [false, true] {
            if removed {
                std::fs::remove_file(&path).unwrap();
            }
            retry_unstored_session_changes(&state).await;
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            assert_eq!(launch.await.is_ok(), removed);
            assert_eq!(path.exists(), !removed);
        }
    }

    /// A clear that landed while its journal removal failed never replays over the conversation
    /// assigned after it, and the next tick removes the stale journal.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stale_journal_never_replays_over_a_newer_conversation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("cleared", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let (id, generation) = (row.id.clone(), row.lifecycle_generation);
        let state = test_support::build_native_test_app_state(vec![row]).await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::ProfileData,
            profiles: vec!["default".into()],
        };
        let (owner, wanted) = (state.clone(), id.clone());
        let refused = tokio::task::spawn_blocking(move || {
            let cleared = Some((1, AcpSessionChange::Cleared));
            persist_or_keep(
                &owner,
                "default".into(),
                &wanted,
                generation,
                cleared,
                Some("old".into()),
            )
        });
        assert!(refused.await.unwrap().is_err());
        JOURNAL_WRITES_FAIL.store(true, std::sync::atomic::Ordering::SeqCst);
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        retry_unstored_session_changes(&state).await;
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        let stale = std::fs::read(journal_path().unwrap()).unwrap();
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows[0].acp_session_id = Some("new".into());
                Ok(())
            })
            .unwrap();
        JOURNAL_WRITES_FAIL.store(false, std::sync::atomic::Ordering::SeqCst);
        retry_unstored_session_changes(&state).await;
        assert!(!journal_path().unwrap().exists());

        // A restart from before that tick replays the stale journal.
        std::fs::write(journal_path().unwrap(), stale).unwrap();
        drop(state);
        let rows = test_support::load_instances_from_disk_for_test("default");
        let state = test_support::build_test_app_state_configured(rows, |state| {
            state.unstored_session_changes = UnstoredSessionChanges::load();
        });
        test_support::refresh_canonical_metadata_for_test(&state).await;
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
        assert!(!journal_path().unwrap().exists());
    }

    /// A Daemon started on the stored rows and `journal`, as after a crash.
    async fn restart_on_journal(journal: &[u8]) -> Arc<AppState> {
        std::fs::write(journal_path().unwrap(), journal).unwrap();
        let rows = test_support::load_instances_from_disk_for_test("default");
        let state = test_support::build_test_app_state_configured(rows, |state| {
            state.unstored_session_changes = UnstoredSessionChanges::load();
        });
        test_support::refresh_canonical_metadata_for_test(&state).await;
        state
    }

    /// Run the user action `path`, whose own commit applies what is still kept for `id`.
    async fn land_through(path: &str, state: &Arc<AppState>, id: &str) -> axum::http::StatusCode {
        use crate::server::api::sessions as api;
        use axum::extract::{Path, State};
        use axum::response::IntoResponse;
        let (state, id) = (state.clone(), id.to_owned());
        match path {
            "stop" => {
                let target = api::StructuredStopTarget::Session {
                    turn: None,
                    highest_seq: None,
                };
                api::stop_structured_with_commit(&state, "default".into(), &id, target, None)
                    .await
                    .map_or_else(|refused| refused.status(), |()| axum::http::StatusCode::OK)
            }
            "archive" => {
                let body = crate::daemon::UpdateArchiveBody {
                    archived: true,
                    kill_pane: false,
                };
                api::update_session_archive(State(state), Path(id), Ok(axum::Json(body)))
                    .await
                    .into_response()
                    .status()
            }
            "trash" => api::trash_session(State(state), Path(id), None)
                .await
                .into_response()
                .status(),
            _ => {
                let request =
                    crate::server::pane::AuxiliaryStopRequest::PairedTerminals { index: 1 };
                let _ = crate::server::pane::stop_native_auxiliary(&state, &id, request).await;
                axum::http::StatusCode::OK
            }
        }
    }

    /// A crash after a commit landed a kept clear, but before the journal learned of it, still
    /// lands the assignment queued behind it, on a tick or on a launch before the first tick.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_crash_before_the_journal_rewrite_keeps_the_owed_assignment() {
        for (path, clear_first, launch) in [
            ("flush", false, false),
            ("flush", false, true),
            ("stop", false, false),
            ("stop", false, true),
            // The clear landed and was journaled first; only the generation is news.
            ("stop", true, false),
            ("archive", false, false),
            ("trash", false, false),
            ("auxiliary", false, false),
        ] {
            let case = format!("{path} {clear_first} {launch}");
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, epoch) = refused_clear_behind_a_worker().await;
            let frame = assigned(&id, 1, "new", epoch);
            persist_assigned_observation(&state, &frame, "new".into(), false).await;
            let degraded = state.canonical_health.read().await.clone();
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            if clear_first {
                assert!(!flush_unstored_session_changes(&state, &id).await);
                // The assignment's own write is refused, and queued again.
                *state.canonical_health.write().await = degraded;
                assert!(!drain_unstored_session_changes(&state, &id).await);
                *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            }
            let journal = std::fs::read(journal_path().unwrap()).unwrap();
            if path == "flush" {
                assert!(!flush_unstored_session_changes(&state, &id).await);
            } else {
                {
                    // The action's own commit lands what is kept, not the drain ahead of it.
                    let mut kept = state.unstored_session_changes.lock().unwrap();
                    let entry = kept.get_mut(&id).unwrap();
                    entry.writing = true;
                    entry.assignment = None;
                }
                land_through(path, &state, &id).await;
            }
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id, None, "{case}");
            assert_eq!(disk[0].lifecycle_generation > 0, path != "flush", "{case}");
            drop(state);

            let state = restart_on_journal(&journal).await;
            if launch {
                assert!(drain_unstored_session_changes(&state, &id).await, "{case}");
            } else {
                retry_unstored_session_changes(&state).await;
            }
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"), "{case}");
            assert!(!journal_path().unwrap().exists(), "{case}");
        }
    }

    /// A journal from before an assignment landed never brings it back over a later clear, nor
    /// drops a later clear kept on top of it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stale_journal_never_undoes_a_later_clear() {
        for (prior, refused) in [("\"old\"", false), ("null", false), ("\"old\"", true)] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (mut state, id, epoch) = refused_clear_behind_a_worker().await;
            let generation = state.instances.read().await[0].lifecycle_generation;
            let frame = assigned(&id, 1, "new", epoch);
            persist_assigned_observation(&state, &frame, "new".into(), false).await;
            let path = journal_path().unwrap();
            let mut journal = std::fs::read_to_string(&path)
                .unwrap()
                .replace("\"prior\":\"old\"", &format!("\"prior\":{prior}"));
            let degraded = state.canonical_health.read().await.clone();
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            retry_unstored_session_changes(&state).await;
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));

            if refused {
                state = restart_on_journal(journal.as_bytes()).await;
                *state.canonical_health.write().await = degraded;
            }
            let (owner, wanted) = (state.clone(), id.clone());
            let cleared = tokio::task::spawn_blocking(move || {
                let cleared = Some((2, AcpSessionChange::Cleared));
                let prior = Some("new".into());
                persist_or_keep(
                    &owner,
                    "default".into(),
                    &wanted,
                    generation,
                    cleared,
                    prior,
                )
            });
            assert_eq!(cleared.await.unwrap().is_err(), refused);
            if refused {
                journal = std::fs::read_to_string(&path).unwrap();
            }
            drop(state);

            let state = restart_on_journal(journal.as_bytes()).await;
            retry_unstored_session_changes(&state).await;
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id, None, "{prior} {refused}");
            assert!(!path.exists());
        }
    }

    /// A clear waiting for the row's lock is already in the journal, so a crash there keeps it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_clear_is_journaled_before_its_commit() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("cleared", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let (id, generation) = (row.id.clone(), row.lifecycle_generation);
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
        let clear = tokio::task::spawn_blocking(move || {
            let cleared = Some((1, AcpSessionChange::Cleared));
            let prior = Some("old".into());
            persist_or_keep(&state, "default".into(), &id, generation, cleared, prior)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !journal_path().unwrap().exists() {
            assert!(std::time::Instant::now() < deadline, "never journaled");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(lifecycle);
        clear.await.unwrap().unwrap();
        assert!(!journal_path().unwrap().exists());
    }

    /// An assignment dropped because its worker was replaced stays dropped after a crash, whether
    /// a journal that could not learn of it or only the event log still lists it, and does not
    /// hide the one logged after it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_dropped_assignment_does_not_return_after_a_crash() {
        for (observed, reassigned) in [
            ("queued", false),
            ("queued", true),
            // After its worker was replaced, before and after the clear lands.
            ("kept", false),
            ("kept, replacement gone", false),
            ("kept, crash", false),
            ("landed", false),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, epoch) = refused_clear_behind_a_worker().await;
            let frame = assigned(&id, 1, "new", epoch);
            let observe = || persist_assigned_observation(&state, &frame, "new".into(), false);
            if observed == "queued" {
                observe().await;
            }
            let mut journal = std::fs::read(journal_path().unwrap()).unwrap();
            state.acp_supervisor.test_respawn_worker(&id).await;
            if observed.starts_with("kept") {
                observe().await;
            }
            if observed == "kept, replacement gone" {
                state.acp_supervisor.test_remove_worker(&id).await;
                assert!(state.acp_supervisor.current_lease(&id).is_none());
            }
            if observed == "kept, crash" {
                journal = std::fs::read(journal_path().unwrap()).unwrap();
            } else {
                *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
                retry_unstored_session_changes(&state).await;
                if observed == "landed" {
                    observe().await;
                }
                assert!(state.unstored_session_changes.lock().unwrap().is_empty());
                let disk = test_support::load_instances_from_disk_for_test("default");
                assert_eq!(disk[0].acp_session_id, None, "{observed}");
            }
            drop(state);

            let state = restart_on_journal(&journal).await;
            let store = &state.acp_event_store;
            store.record(&id, 1, &frame.event).unwrap();
            if reassigned {
                store
                    .record(&id, 2, &assigned(&id, 2, "next", epoch).event)
                    .unwrap();
            }
            retry_unstored_session_changes(&state).await;
            let disk = test_support::load_instances_from_disk_for_test("default");
            let expected = reassigned.then_some("next");
            assert_eq!(disk[0].acp_session_id.as_deref(), expected, "{observed}");
            assert!(!journal_path().unwrap().exists());
        }
    }

    /// A launch after a crash that emptied the event log numbers its events past the last change
    /// the row recorded, so a later clear is not taken for one that already landed.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_restarted_event_log_numbers_past_the_saved_change() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("imported", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_change_seq = Some(50);
        let id = row.id.clone();
        let state = test_support::build_native_test_app_state(vec![row]).await;
        assert_eq!(state.acp_supervisor.latest_seq(&id), 0);
        let launch =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
        assert!(launch.await.is_ok());
        assert_eq!(state.acp_supervisor.latest_seq(&id), 50);
    }

    /// Changes that reached only the event log before a crash land after the restart.
    #[tokio::test]
    #[serial_test::serial]
    async fn logged_changes_land_after_a_crash_before_their_save() {
        use crate::acp::Event;
        const OLD: Option<&str> = Some("old");
        const NEW: Option<&str> = Some("new");
        // The log is old at 1, a clear at 2, and new at 3 when `reassigned`.
        for (held, saved, reassigned, expected) in [
            (OLD, Some(1), false, None),
            (OLD, Some(1), true, NEW),
            // The first assignment, and a fork cleared before one, were never saved.
            (None, Some(0), true, NEW),
            (None, Some(0), false, None),
            (None, Some(2), true, NEW),
            // An agent switch emptied the row without an event.
            (None, Some(1), true, NEW),
            // Assigned again after 1, saved without its seq.
            (NEW, Some(1), true, NEW),
            // The assignment at 3 was dropped.
            (None, Some(3), true, None),
            // A switch that carries a conversation in records the log's end.
            (Some("carried"), Some(2), false, Some("carried")),
            (Some("carried"), Some(2), true, Some("carried")),
            // The change at 1 was dropped, so the clear after it is still owed.
            (Some("kept"), Some(1), false, None),
            (OLD, Some(2), false, OLD),
        ] {
            let case = format!("{held:?} {saved:?} {reassigned}");
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("cleared", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = held.map(Into::into);
            row.fork_pending = (saved == Some(0) && held.is_none()).then(|| "parent".into());
            row.acp_change_seq = saved;
            row.acp_log_matched = None;
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let store = &state.acp_event_store;
            store
                .record(&id, 1, &assigned(&id, 1, "old", 1).event)
                .unwrap();
            store.record(&id, 2, &Event::SessionCleared).unwrap();
            if reassigned {
                store
                    .record(&id, 3, &assigned(&id, 3, "new", 1).event)
                    .unwrap();
            }
            retry_unstored_session_changes(&state).await;
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id.as_deref(), expected, "{case}");
            assert!(disk[0].fork_pending.is_none(), "{case}");
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        }
    }

    /// A fork's logged first assignment completes the fork after a crash before its save.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_logged_fork_assignment_completes_the_fork_after_a_crash() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("fork", "/tmp");
        row.view = crate::session::View::Structured;
        row.fork_pending = Some("parent".into());
        row.acp_log_matched = None;
        let id = row.id.clone();
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let store = &state.acp_event_store;
        store
            .record(&id, 1, &assigned(&id, 1, "child", 1).event)
            .unwrap();
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("child"));
        assert!(disk[0].fork_pending.is_none());
    }

    /// An identity event nobody can decode never blocks a launch: a clear still clears, and an
    /// assignment neither forks twice nor drops a conversation nothing cleared.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_undecodable_identity_event_recovers_by_its_kind() {
        use crate::acp::Event;
        let unread = |seq| assigned("", seq, "unread", 1).event;
        let next = || assigned("", 2, "next", 1).event;
        for (held, forking, logged, broken, expected) in [
            (
                Some("old"),
                false,
                vec![Arc::new(Event::SessionCleared)],
                1,
                None,
            ),
            (Some("old"), false, vec![unread(1)], 1, Some("old")),
            (None, true, vec![unread(1)], 1, None),
            (None, true, vec![unread(1), next()], 1, Some("next")),
            // The child was assigned in full before the undecodable event.
            (None, true, vec![next(), unread(2)], 2, Some("next")),
        ] {
            let case = format!("{held:?} {logged:?} {broken}");
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("broken log", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = held.map(Into::into);
            row.fork_pending = forking.then(|| "parent".into());
            row.acp_log_matched = None;
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let store = &state.acp_event_store;
            for (seq, event) in (1..).zip(&logged) {
                store.record(&id, seq, event).unwrap();
            }
            let broke = format!("UPDATE acp_events SET event_json = 'x' WHERE seq = {broken}");
            store.hold_writer().execute_batch(&broke).unwrap();
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            assert!(launch.await.is_ok(), "{case}");
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id.as_deref(), expected, "{case}");
            assert!(disk[0].fork_pending.is_none(), "{case}");
        }
    }

    /// What a lagged listener skipped lands after the change or assignment kept before it, and
    /// an assignment observed late does not land over it.
    #[tokio::test]
    #[serial_test::serial]
    async fn changes_skipped_by_a_lag_follow_what_was_kept_before_it() {
        for (kept, reassigned) in [
            ("assignment", false),
            ("assignment", true),
            ("dropped", true),
            ("late assignment", false),
            ("late clear", true),
        ] {
            let case = format!("{kept} {reassigned}");
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, epoch) = refused_clear_behind_a_worker().await;
            let frame = assigned(&id, 4, "new", epoch);
            let store = &state.acp_event_store;
            store.record(&id, 4, &frame.event).unwrap();
            let observe = || persist_assigned_observation(&state, &frame, "new".into(), false);
            if kept == "assignment" {
                observe().await;
            }
            if kept == "dropped" {
                // A fork that waits for its first assignment behind a dropped one.
                {
                    let mut entries = state.unstored_session_changes.lock().unwrap();
                    let entry = entries.get_mut(&id).unwrap();
                    entry.changes = vec![(4, AcpSessionChange::Dropped)];
                    entry.prior = None;
                }
                let fork = |row: &mut Instance| {
                    row.acp_session_id = None;
                    row.fork_pending = Some("parent".into());
                };
                fork(&mut state.instances.write().await[0]);
                let storage = crate::session::Storage::new_unwatched("default").unwrap();
                storage
                    .update(|rows, _| {
                        fork(&mut rows[0]);
                        Ok(())
                    })
                    .unwrap();
            } else {
                let cleared = crate::acp::Event::SessionCleared;
                store.record(&id, 6, &cleared).unwrap();
            }
            if reassigned {
                let next = assigned(&id, 7, "next", epoch);
                store.record(&id, 7, &next.event).unwrap();
            }
            recover_after_lag(&state, 1).await;
            if kept == "late assignment" {
                observe().await;
            }
            if kept == "late clear" {
                retry_unstored_session_changes(&state).await;
                let generation = state.instances.read().await[0].lifecycle_generation;
                let (owner, id) = (state.clone(), id.clone());
                let refused = tokio::task::spawn_blocking(move || {
                    let cleared = Some((6, AcpSessionChange::Cleared));
                    persist_or_keep(&owner, "default".into(), &id, generation, cleared, None)
                });
                assert!(refused.await.unwrap().is_err());
            }
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            assert!(launch.await.is_ok(), "{case}");
            let disk = test_support::load_instances_from_disk_for_test("default");
            let expected = reassigned.then_some("next");
            assert_eq!(disk[0].acp_session_id.as_deref(), expected, "{case}");
            assert!(disk[0].fork_pending.is_none(), "{case}");
        }
    }

    /// A launch reads what a lagged listener skipped while the lag recovery still waits on
    /// another Session.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_launch_during_lag_recovery_of_another_session_reads_the_log() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::set_unread_enabled(true);
        let row = |title: &str| {
            let mut row = Instance::new(title, "/tmp");
            row.view = crate::session::View::Structured;
            row
        };
        let (mut busy, mut cleared) = (row("busy"), row("cleared"));
        busy.status = Status::Running;
        cleared.acp_session_id = Some("old".into());
        let (busy_id, id) = (busy.id.clone(), cleared.id.clone());
        let state = test_support::build_native_test_app_state(vec![busy, cleared]).await;
        let stopped = crate::acp::Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        let store = &state.acp_event_store;
        store.record(&busy_id, 1, &stopped).unwrap();
        store
            .record(&id, 1, &crate::acp::Event::SessionCleared)
            .unwrap();

        // The recovery applies the missed turn end, then waits here to mark it unread.
        let held = state.instance_lock(&busy_id).await.lock_owned().await;
        let owner = state.clone();
        let recovery = tokio::spawn(async move { recover_after_lag(&owner, 1).await });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.instances.read().await[0].status != Status::Idle {
            assert!(tokio::time::Instant::now() < deadline, "never recovered");
            tokio::task::yield_now().await;
        }
        let launch =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
        assert!(launch.await.is_ok());
        assert!(!recovery.is_finished());
        assert_eq!(state.instances.read().await[1].acp_session_id, None);
        drop(held);
        recovery.await.unwrap();
    }

    /// A lag noted after an admission's flush succeeded, while it waits for the journal write,
    /// still lands the clear among the skipped frames.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_lag_during_an_admission_after_its_flush_lands_the_skipped_clear() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("cleared", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let id = row.id.clone();
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let gate = kept_change_gate_for_test(&format!("{id}#flushed"));
        let (owner, wanted) = (state.clone(), id.clone());
        let launch = tokio::spawn(async move {
            crate::server::acp_sandbox::LaunchExclusion::acquire(owner, &wanted, false).await
        });
        gate.arrived.await.unwrap();
        let cleared = crate::acp::Event::SessionCleared;
        state.acp_event_store.record(&id, 1, &cleared).unwrap();
        recover_after_lag(&state, 1).await;
        gate.release.send(()).unwrap();
        assert!(launch.await.unwrap().is_ok());
        assert_eq!(state.instances.read().await[0].acp_session_id, None);
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id, None);
    }

    /// A launch reads the clear the channel dropped before the busy listener learns of it, and a
    /// listener that is only behind makes no launch read the log.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_launch_before_the_listener_learns_of_its_lag_reads_the_log() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("cleared", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let id = row.id.clone();
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let gate = pause_assignment_listener_for_test("busy", 1);
        let listener = tokio::spawn(acp_event_listener(state.clone()));
        let send = |frame| state.acp_events_tx.send(frame).unwrap();
        send(assigned("busy", 1, "other", 1));
        gate.arrived.await.unwrap();

        let cleared = crate::acp::Event::SessionCleared;
        state.acp_event_store.record(&id, 1, &cleared).unwrap();
        for seq in 0..state.acp_events_capacity as u64 {
            send(assigned("busy", 2 + seq, "other", 1));
        }
        let unstored = &state.unstored_session_changes;
        assert!(!unstored.owes_log_match(&state.instances.read().await[0]));
        send(assigned("busy", 100, "other", 1));
        let launch =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
        assert!(launch.await.is_ok());
        assert_eq!(state.instances.read().await[0].acp_session_id, None);
        listener.abort();
    }

    /// A row an older build saved without a sequence takes its boundary from the event log, so a
    /// clear the channel then drops lands at the next admission and an older one never does.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_dropped_clear_lands_on_a_row_from_an_older_build() {
        for loaded in [true, false] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("legacy", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("old".into());
            row.acp_change_seq = None;
            row.acp_log_matched = None;
            // The terminal that carried the conversation in started after the first clear.
            row.capture_started_at = Some(std::time::UNIX_EPOCH + Duration::from_secs(1));
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let log = |seq, event: &crate::acp::Event| {
                state.acp_event_store.record(&id, seq, event).unwrap()
            };
            let store = &state.acp_event_store;
            store
                .record_at(&id, 1, &crate::acp::Event::SessionCleared, 1)
                .unwrap();
            if loaded {
                log(2, &assigned(&id, 2, "old", 1).event);
            }
            let launch =
                || crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            let on_disk = || test_support::load_instances_from_disk_for_test("default").remove(0);
            assert!(launch().await.is_ok());
            assert_eq!(on_disk().acp_session_id.as_deref(), Some("old"), "{loaded}");

            let gate = pause_assignment_listener_for_test("busy", 1);
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let send = |seq| state.acp_events_tx.send(assigned("busy", seq, "other", 1));
            send(1).unwrap();
            gate.arrived.await.unwrap();
            log(3, &crate::acp::Event::SessionCleared);
            for seq in 0..=state.acp_events_capacity as u64 {
                send(2 + seq).unwrap();
            }
            assert!(launch().await.is_ok());
            assert_eq!(on_disk().acp_session_id, None, "{loaded}");
            assert_eq!(on_disk().acp_change_seq, Some(3), "{loaded}");
            listener.abort();
        }
    }

    /// The first match of a row an older build saved without a sequence keeps the conversation it
    /// shows and lands the logged changes that older build never saved.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_row_from_an_older_build_recovers_its_unsaved_replacement() {
        use crate::acp::Event;
        let (carried, old, new) = (Some("carried"), Some("old"), Some("new"));
        // `terminal` starts the terminal, every other word but `clear` and `reset` is assigned,
        // and `parked` is what a tool swap set aside.
        for (held, log, expected) in [
            // The carried id never loaded: its reset and replacement were logged, not saved.
            (carried, "reset new", new),
            (carried, "old clear other terminal reset new", new),
            (None, "old terminal reset new", new),
            // No worker loaded the carried id yet, or a clear was saved before the switch.
            (carried, "old clear other terminal", carried),
            (old, "old clear terminal", old),
            (None, "old terminal", None),
            // An assignment alone does not end the conversation, as another agent's may be late.
            (carried, "terminal other", carried),
            // A tool swap brought the held id back, or left the new tool without one.
            (old, "old other clear parked", old),
            (old, "old reset parked", old),
            (None, "parked", None),
            (old, "old clear", None),
            (old, "old clear new", new),
            (new, "old clear new", new),
            // Another id was assigned and then ended, perhaps by a tool that so parked nothing.
            (old, "old other clear", old),
            (old, "old reset other clear", old),
            (old, "old parked other clear", old),
            (old, "old other clear reset new", old),
            (carried, "old terminal reset new clear", carried),
            // The held id's own clear lands whatever follows it.
            (old, "old clear reset new clear", None),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("legacy", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("parked".into());
            row.swap_tool("codex");
            row.acp_session_id = held.map(Into::into);
            row.acp_change_seq = None;
            row.acp_log_matched = None;
            let steps = || (1u64..).zip(log.split(' '));
            row.capture_started_at = steps()
                .find(|(_, step)| *step == "terminal")
                .map(|(at, _)| std::time::UNIX_EPOCH + Duration::from_secs(at));
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            for (seq, step) in steps().filter(|(_, step)| *step != "terminal") {
                let event = match step {
                    "clear" => Arc::new(Event::SessionCleared),
                    "reset" => Arc::new(Event::SessionContextReset { reason: "".into() }),
                    assigned_id => assigned(&id, seq, assigned_id, 1).event,
                };
                let store = &state.acp_event_store;
                store
                    .record_at(&id, seq, &event, seq as i64 * 1000)
                    .unwrap();
            }
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            assert!(launch.await.is_ok(), "{held:?} {log}");
            let disk = test_support::load_instances_from_disk_for_test("default").remove(0);
            assert_eq!(disk.acp_session_id.as_deref(), expected, "{held:?} {log}");
            assert!(disk.acp_change_seq.is_some(), "{held:?} {log}");
        }
    }

    /// An admission reads a clear the listener has not applied yet, still queued or already taken,
    /// without waiting for it. A replaced worker's queued assignment is dropped, as the listener
    /// drops it, and frames of other sessions cost no read.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_admission_ahead_of_the_listener_lands_the_unread_clear() {
        for (busy, replaced) in [(true, false), (false, false), (true, true)] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("cleared", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("old".into());
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let epoch = state.acp_supervisor.test_insert_worker(&id).await;
            let gate = busy.then(|| pause_assignment_listener_for_test("busy", 1));
            // Held as an admission holds it, so the listener waits here with the clear it took.
            let admission = state.instance_lock(&id).await.lock_owned().await;
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let send = |frame| state.acp_events_tx.send(frame).unwrap();
            if busy {
                send(assigned("busy", 1, "other", 1));
            }
            let unstored = &state.unstored_session_changes;
            let read = state.instances.read().await[0].clone();
            assert!(unstored.unread(&read).is_empty());
            let mut frame = assigned(&id, 1, "replaced", epoch + 1);
            if !replaced {
                frame.event = Arc::new(crate::acp::Event::SessionCleared);
                frame.worker_generation = Some(epoch);
            }
            state.acp_event_store.record(&id, 1, &frame.event).unwrap();
            send(frame);
            let release = match gate {
                Some(gate) => {
                    gate.arrived.await.unwrap();
                    Some(gate.release)
                }
                None => {
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                    while unstored.feed().handling.is_none() {
                        assert!(tokio::time::Instant::now() < deadline, "never taken");
                        tokio::task::yield_now().await;
                    }
                    None
                }
            };

            let (owner, wanted) = (state.clone(), id.clone());
            let used = tokio::task::spawn_blocking(move || {
                ensure_conversation_current(&owner, &wanted, &ReadConversation::of(&read))
            });
            assert_eq!(used.await.unwrap().is_ok(), replaced, "{busy}");
            assert!(drain_unstored_session_changes(&state, &id).await);
            let held = replaced.then_some("old");
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id.as_deref(), held, "{busy}");
            listener.abort();
            drop((admission, release));
        }
    }

    /// A clear among the frames a lagged listener skipped lands from the event log.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_clear_skipped_by_a_lagged_listener_lands_from_the_log() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("cleared", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        let id = row.id.clone();
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let cleared = crate::acp::Event::SessionCleared;
        state.acp_event_store.record(&id, 1, &cleared).unwrap();
        recover_after_lag(&state, 1).await;
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id, None);
    }

    /// A fork's first assignment whose save is refused lands from the event log although its row
    /// never leaves memory, also when its caller was cancelled before the refusal.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_first_assignment_completes_the_fork_from_the_log() {
        for cancelled in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("fork", "/tmp");
            row.view = crate::session::View::Structured;
            row.fork_pending = Some("parent".into());
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let frame = assigned(&id, 1, "child", 1);
            state.acp_event_store.record(&id, 1, &frame.event).unwrap();
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::ProfileData,
                profiles: vec!["default".into()],
            };
            let gate = cancelled.then(|| kept_write_gate_for_test(&id));
            let owner = state.clone();
            let save = tokio::spawn(async move {
                persist_assigned_observation(&owner, &frame, "child".into(), false).await;
            });
            let paused = match gate {
                Some(gate) => {
                    gate.entered.await.unwrap();
                    save.abort();
                    assert!(save.await.unwrap_err().is_cancelled());
                    Some(gate.resume)
                }
                None => {
                    save.await.unwrap();
                    None
                }
            };
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            assert!(launch.await.is_ok(), "{cancelled}");
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(
                disk[0].acp_session_id.as_deref(),
                Some("child"),
                "{cancelled}"
            );
            assert!(disk[0].fork_pending.is_none(), "{cancelled}");
            drop(paused);
        }
    }

    /// Changes dropped with the launch they were kept for do not return to an empty row from the
    /// event log.
    #[tokio::test]
    #[serial_test::serial]
    async fn changes_dropped_with_their_launch_do_not_return_from_the_log() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, epoch) = refused_clear_behind_a_worker().await;
        let frame = assigned(&id, 3, "new", epoch);
        persist_assigned_observation(&state, &frame, "new".into(), false).await;
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows[0].lifecycle_generation += 1;
                rows[0].acp_session_id = None;
                rows[0].acp_change_seq = Some(1);
                Ok(())
            })
            .unwrap();
        let rows = test_support::load_instances_from_disk_for_test("default");
        *state.instances.write().await = rows;
        test_support::refresh_canonical_metadata_for_test(&state).await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        retry_unstored_session_changes(&state).await;
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());

        let store = &state.acp_event_store;
        store.record(&id, 3, &frame.event).unwrap();
        state.instances.write().await[0].acp_log_matched = None;
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id, None);
    }

    /// A Daemon that dies once a kept clear landed and left the journal, with the assignment
    /// observed behind it neither queued nor saved, still resumes that assignment.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_assignment_observed_as_its_clear_retires_outlives_a_crash() {
        use crate::acp::Event;
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("cleared", "/tmp");
        row.view = crate::session::View::Structured;
        row.acp_session_id = Some("old".into());
        row.acp_change_seq = Some(1);
        let (id, generation) = (row.id.clone(), row.lifecycle_generation);
        let state = test_support::build_native_test_app_state(vec![row]).await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::ProfileData,
            profiles: vec!["default".into()],
        };
        let (owner, wanted) = (state.clone(), id.clone());
        let refused = tokio::task::spawn_blocking(move || {
            let cleared = Some((2, AcpSessionChange::Cleared));
            let prior = Some("old".into());
            persist_or_keep(
                &owner,
                "default".into(),
                &wanted,
                generation,
                cleared,
                prior,
            )
        });
        assert!(refused.await.unwrap().is_err());

        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        let frame = assigned(&id, 3, "new", 1);
        let gate = kept_write_gate_for_test(&id);
        let mut observed = Box::pin(persist_assigned_observation(
            &state,
            &frame,
            "new".into(),
            false,
        ));
        assert!(futures_util::FutureExt::now_or_never(&mut observed).is_none());
        gate.entered.await.unwrap();
        gate.resume.send(()).unwrap();
        assert!(gate.done.await.unwrap());
        // Not polled again, so it dies between the clear's write and its own queueing.
        drop(observed);
        assert!(!journal_path().unwrap().exists());
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id, None);
        assert_eq!(disk[0].acp_change_seq, Some(2));
        drop(state);

        let state = restart_on_journal(b"[]").await;
        let store = &state.acp_event_store;
        store.record(&id, 2, &Event::SessionCleared).unwrap();
        store.record(&id, 3, &frame.event).unwrap();
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
        assert!(!journal_path().unwrap().exists());
    }

    /// A clear that reached only the event log follows an assignment the journal still owed, so a
    /// restart does not bring back the conversation it cleared.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_logged_clear_follows_the_journaled_assignment() {
        for (landed, reassigned) in [(false, false), (true, false), (true, true)] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, epoch) = refused_clear_behind_a_worker().await;
            let frame = assigned(&id, 1, "new", epoch);
            persist_assigned_observation(&state, &frame, "new".into(), false).await;
            let journal = std::fs::read(journal_path().unwrap()).unwrap();
            if landed {
                *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
                assert!(!flush_unstored_session_changes(&state, &id).await);
            }
            drop(state);

            let state = restart_on_journal(&journal).await;
            let store = &state.acp_event_store;
            store.record(&id, 1, &frame.event).unwrap();
            store
                .record(&id, 2, &crate::acp::Event::SessionCleared)
                .unwrap();
            if reassigned {
                let next = assigned(&id, 3, "next", epoch);
                store.record(&id, 3, &next.event).unwrap();
            }
            retry_unstored_session_changes(&state).await;
            let disk = test_support::load_instances_from_disk_for_test("default");
            let expected = reassigned.then_some("next");
            assert_eq!(disk[0].acp_session_id.as_deref(), expected, "{landed}");
            assert!(!journal_path().unwrap().exists());
        }
    }

    /// An assignment that lands a replayed one ahead of it survives a crash before its own save.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_assignment_behind_a_replayed_one_outlives_a_crash() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, epoch) = refused_clear_behind_a_worker().await;
        let frame = assigned(&id, 1, "new", epoch);
        persist_assigned_observation(&state, &frame, "new".into(), false).await;
        drop(state);

        let journal = std::fs::read(journal_path().unwrap()).unwrap();
        let state = restart_on_journal(&journal).await;
        let next = assigned(&id, 2, "next", epoch);
        let queued = || {
            let kept = state.unstored_session_changes.lock().unwrap();
            kept.get(&id).is_some_and(|entry| entry.awaits_only(2))
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut save = Box::pin(persist_assigned_observation(
            &state,
            &next,
            "next".into(),
            false,
        ));
        // Not polled again once it is queued, so its save never starts.
        while !queued() {
            assert!(std::time::Instant::now() < deadline, "never queued");
            assert!(futures_util::FutureExt::now_or_never(&mut save).is_none());
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let journal = loop {
            assert!(std::time::Instant::now() < deadline, "never journaled");
            let journal = std::fs::read_to_string(journal_path().unwrap()).unwrap_or_default();
            if journal.contains("next") {
                break journal;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        drop(save);
        drop(state);
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));

        let state = restart_on_journal(journal.as_bytes()).await;
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("next"));
        assert!(!journal_path().unwrap().exists());
    }

    /// A journal that cannot be written neither blocks a clear nor drops a refused one.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_clear_lands_while_the_journal_cannot_be_written() {
        for refused in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("cleared", "/tmp");
            row.view = crate::session::View::Structured;
            row.acp_session_id = Some("old".into());
            let (id, generation) = (row.id.clone(), row.lifecycle_generation);
            let state = test_support::build_native_test_app_state(vec![row]).await;
            if refused {
                *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec!["default".into()],
                };
            }
            JOURNAL_WRITES_FAIL.store(true, std::sync::atomic::Ordering::SeqCst);
            let owner = state.clone();
            let cleared = tokio::task::spawn_blocking(move || {
                let cleared = Some((1, AcpSessionChange::Cleared));
                let prior = Some("old".into());
                persist_or_keep(&owner, "default".into(), &id, generation, cleared, prior)
            });
            assert_eq!(cleared.await.unwrap().is_err(), refused);
            assert!(!journal_path().unwrap().exists());
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            retry_unstored_session_changes(&state).await;
            JOURNAL_WRITES_FAIL.store(false, std::sync::atomic::Ordering::SeqCst);
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert_eq!(disk[0].acp_session_id, None, "{refused}");
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        }
    }

    /// An assignment queued behind a kept clear lands with it once only another profile fails.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queued_assignment_lands_past_a_broken_neighbouring_profile() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, epoch) = refused_clear_behind_a_worker().await;
        let frame = assigned(&id, 1, "new", epoch);
        persist_assigned_observation(&state, &frame, "new".into(), false).await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::ProfileData,
            profiles: vec!["broken".into()],
        };
        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
    }

    /// A drain cancelled while its clear is being written keeps the clear in view: a launch
    /// refuses until the write lands, then goes ahead (#7904).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_cancelled_drain_keeps_launches_out_until_its_write_lands() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, _) = refused_clear_behind_a_worker().await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
        let kept = |writing: bool| {
            let kept = state.unstored_session_changes.lock().unwrap();
            kept.get(&id).is_some_and(|entry| entry.writing == writing)
        };
        let drain = drain_unstored_session_changes(&state, &id);
        assert!(futures_util::FutureExt::now_or_never(drain).is_none());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !kept(true) {
            assert!(
                std::time::Instant::now() < deadline,
                "the write never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let launch =
            || crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
        let refused = launch()
            .await
            .err()
            .expect("a launch while the clear is written");
        assert!(refused.is::<SessionChangesUnsaved>(), "{refused:#}");

        drop(lifecycle);
        while kept(true) {
            assert!(
                std::time::Instant::now() < deadline,
                "the write never landed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!kept(false));
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert!(disk[0].fork_pending.is_none());
        assert!(launch().await.is_ok());
    }

    /// A kept clear lands before a step advances the generation it is bound to, through the
    /// step's own commit when its write still does not land, so the restart starts fresh.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_kept_clear_lands_before_the_generation_advances() {
        for (path, stuck) in [
            ("stop", false),
            ("archive", false),
            ("stop", true),
            ("archive", true),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, _) = refused_clear_behind_a_worker().await;
            let before = state.instances.read().await[0].lifecycle_generation;
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            if stuck {
                // An earlier write that never lands refuses the drain's own write.
                let mut kept = state.unstored_session_changes.lock().unwrap();
                kept.get_mut(&id).unwrap().writing = true;
            }
            let status = land_through(path, &state, &id).await;
            assert!(status.is_success(), "{path} {stuck}: {status}");
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
            // The restart's own drain.
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &id, false);
            assert!(launch.await.is_ok(), "{path} {stuck}");
            let disk = test_support::load_instances_from_disk_for_test("default");
            assert!(disk[0].lifecycle_generation > before, "{path} {stuck}");
            assert_eq!(disk[0].acp_session_id, None, "{path} {stuck}");
            assert!(disk[0].fork_pending.is_none(), "{path} {stuck}");
        }
    }

    /// An auxiliary stop lands a kept clear through its own commit and keeps the assignment
    /// its live worker queued behind it, which the next retry writes.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_auxiliary_stop_keeps_the_assignment_behind_a_kept_clear() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, epoch) = refused_clear_behind_a_worker().await;
        let frame = assigned(&id, 1, "new", epoch);
        persist_assigned_observation(&state, &frame, "new".into(), false).await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        // An earlier write that never lands refuses the stop's drain.
        state
            .unstored_session_changes
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .writing = true;

        let request = crate::server::pane::AuxiliaryStopRequest::PairedTerminals { index: 1 };
        let _ = crate::server::pane::stop_native_auxiliary(&state, &id, request).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert!(disk[0].fork_pending.is_none());
        {
            let kept = state.unstored_session_changes.lock().unwrap();
            let entry = kept.get(&id).expect("the assignment stays queued");
            assert!(entry.changes.is_empty());
            assert_eq!(entry.generation, disk[0].lifecycle_generation);
            assert!(entry.assignment.is_some());
        }

        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
    }

    /// A profile move lands a kept clear before the row leaves the profile it is bound to,
    /// and refuses while it does not land, so the moved row never keeps the cleared id.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_profile_move_lands_the_kept_clear_first() {
        use axum::response::IntoResponse;
        for stuck in [true, false] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id, _) = refused_clear_behind_a_worker().await;
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            crate::session::Storage::new("target", state.file_watch.clone()).unwrap();
            test_support::refresh_canonical_metadata_for_test(&state).await;
            if stuck {
                let mut kept = state.unstored_session_changes.lock().unwrap();
                kept.get_mut(&id).unwrap().writing = true;
            }
            let body = crate::daemon::RenameSessionBody {
                title: None,
                group: None,
                profile: Some("target".into()),
                rename_branch: false,
                cli: None,
            };
            let status = crate::server::api::sessions::rename_session(
                axum::extract::State(state.clone()),
                axum::extract::Path(id.clone()),
                Default::default(),
                Ok(axum::Json(body)),
            )
            .await
            .into_response()
            .status();
            let kept = !state.unstored_session_changes.lock().unwrap().is_empty();
            assert_eq!(status.is_success(), !stuck, "{stuck}: {status}");
            assert_eq!(kept, stuck, "{stuck}");
            let profile = if stuck { "default" } else { "target" };
            let disk = test_support::load_instances_from_disk_for_test(profile);
            let row = disk.iter().find(|row| row.id == id).expect("the row");
            let stored = if stuck { Some("old") } else { None };
            assert_eq!(row.acp_session_id.as_deref(), stored, "{stuck}");
        }
    }

    /// A clear whose profile the listener captured lands under the new name of a profile renamed
    /// before it is kept, so a restart does not resume the cleared conversation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn a_clear_lands_under_a_profile_renamed_after_its_capture() {
        use axum::response::IntoResponse;
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("fork", "/tmp");
        row.view = crate::session::View::Structured;
        row.source_profile = "work".into();
        row.acp_session_id = Some("old".into());
        let id = row.id.clone();
        let state = test_support::build_native_test_app_state(vec![row]).await;
        let listener = tokio::spawn(acp_event_listener(state.clone()));
        let gate = kept_change_gate_for_test(&id);
        let frame = AcpBroadcastFrame {
            session_id: id.clone(),
            seq: 1,
            event: Arc::new(crate::acp::Event::SessionCleared),
            worker_generation: None,
            sidebar_status: Some(Status::Idle),
            recorded_at: None,
        };
        state
            .acp_events_tx
            .send(frame)
            .expect("listener is subscribed");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let arrived = tokio::time::timeout_at(deadline, gate.arrived).await;
        arrived.expect("the clear reached its save").unwrap();
        assert!(
            state.profile_namespace.try_write().is_err(),
            "a rename can move the captured profile"
        );

        let body = crate::daemon::RenameProfileBody {
            new_name: "renamed".into(),
        };
        let (rename_state, path) = (state.clone(), axum::extract::Path("work".to_owned()));
        let rename = tokio::spawn(async move {
            let state = axum::extract::State(rename_state);
            crate::server::api::rename_profile(state, path, Ok(axum::Json(body)))
                .await
                .into_response()
        });
        while state.profile_namespace.try_read().is_ok() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the rename never queued"
            );
            tokio::task::yield_now().await;
        }
        gate.release.send(()).unwrap();
        let applied = tokio::time::timeout_at(deadline, gate.applied).await;
        applied.expect("the clear was kept").unwrap();
        let renamed = tokio::time::timeout_at(deadline, rename).await;
        assert!(renamed
            .expect("the rename ended")
            .unwrap()
            .status()
            .is_success());
        listener.abort();

        retry_unstored_session_changes(&state).await;
        let disk = test_support::load_instances_from_disk_for_test("renamed");
        let row = disk.iter().find(|row| row.id == id).expect("the row");
        assert_eq!(row.acp_session_id, None);
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
    }

    /// A turn end's unread mark and idle stamp land under the new name of a profile renamed after
    /// the listener applied the turn end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn a_turn_end_lands_under_a_profile_renamed_after_it() {
        use axum::response::IntoResponse;
        for unread in [true, false] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::session::set_unread_enabled(unread);
            let mut row = Instance::new("turn", "/tmp");
            row.view = crate::session::View::Structured;
            row.source_profile = "work".into();
            row.status = Status::Running;
            let id = row.id.clone();
            let state = test_support::build_native_test_app_state(vec![row]).await;
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let gate = kept_change_gate_for_test(&id);
            let stopped = crate::acp::Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            };
            let frame = AcpBroadcastFrame {
                session_id: id.clone(),
                seq: 1,
                event: Arc::new(stopped),
                worker_generation: None,
                sidebar_status: Some(Status::Idle),
                recorded_at: None,
            };
            state
                .acp_events_tx
                .send(frame)
                .expect("listener is subscribed");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            let arrived = tokio::time::timeout_at(deadline, gate.arrived).await;
            arrived.expect("the turn end reached its write").unwrap();

            let body = crate::daemon::RenameProfileBody {
                new_name: "renamed".into(),
            };
            let path = axum::extract::Path("work".to_owned());
            let state_arg = axum::extract::State(state.clone());
            let renamed = crate::server::api::rename_profile(state_arg, path, Ok(axum::Json(body)));
            assert!(renamed.await.into_response().status().is_success());
            gate.release.send(()).unwrap();
            loop {
                let disk = test_support::load_instances_from_disk_for_test("renamed");
                if disk[0].last_idle_at.is_some() && disk[0].unread == unread {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{unread}: never landed"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            listener.abort();
        }
        crate::session::set_unread_enabled(true);
    }

    /// A clear kept for a profile that is then renamed lands on the retry under the new name; one
    /// kept for a deleted profile is dropped without recreating it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn a_kept_clear_follows_its_profile_through_a_rename_or_delete() {
        use axum::response::IntoResponse;
        for delete in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id) = test_support::refused_fork_clear_in_for_test("work").await;
            let path = axum::extract::Path("work".to_owned());
            let state_arg = axum::extract::State(state.clone());
            let status = if delete {
                crate::session::create_profile("other").unwrap();
                let query = crate::daemon::DeleteProfileQuery {
                    replacement_default: None,
                };
                let query = Ok(axum::extract::Query(query));
                let deleted = crate::server::api::delete_profile(state_arg, path, query);
                deleted.await.into_response().status()
            } else {
                let body = crate::daemon::RenameProfileBody {
                    new_name: "renamed".into(),
                };
                let renamed =
                    crate::server::api::rename_profile(state_arg, path, Ok(axum::Json(body)));
                renamed.await.into_response().status()
            };
            assert!(status.is_success(), "{delete}: {status}");
            retry_unstored_session_changes(&state).await;
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
            let work = crate::session::get_app_dir().unwrap().join("profiles/work");
            assert!(!work.exists(), "{delete}");
            if !delete {
                let disk = test_support::load_instances_from_disk_for_test("renamed");
                let row = disk.iter().find(|row| row.id == id).expect("the row");
                assert_eq!(row.acp_session_id, None);
                assert!(row.fork_pending.is_none());
            }
        }
    }

    /// A project attachment cancelled after scheduling its drain's write, then a rename or delete
    /// of the profile: the orphaned write neither drops the rebound clear nor opens the deleted
    /// profile, and the retry lands the clear under the new name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn an_orphaned_drain_write_keeps_a_clear_rebound_by_a_rename() {
        use axum::response::IntoResponse;
        for delete in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id) = test_support::refused_fork_clear_in_for_test("work").await;
            let gate = kept_write_gate_for_test(&id);
            let (caller_state, caller_id) = (state.clone(), id.clone());
            let caller = tokio::spawn(async move {
                let _namespace = caller_state.profile_namespace.read().await;
                let repo = std::path::Path::new("/tmp");
                let refuse = crate::session::attach_project::ExistingBranch::Refuse;
                let attach = crate::server::attach_project::attach_project(
                    &caller_state,
                    &caller_id,
                    repo,
                    refuse,
                    true,
                );
                drop(attach.await);
            });
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            let entered = tokio::time::timeout_at(deadline, gate.entered).await;
            entered.expect("the drain scheduled its write").unwrap();
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());

            let path = axum::extract::Path("work".to_owned());
            let state_arg = axum::extract::State(state.clone());
            let status = if delete {
                crate::session::create_profile("other").unwrap();
                let query = crate::daemon::DeleteProfileQuery {
                    replacement_default: None,
                };
                let query = Ok(axum::extract::Query(query));
                let deleted = crate::server::api::delete_profile(state_arg, path, query);
                deleted.await.into_response().status()
            } else {
                let body = crate::daemon::RenameProfileBody {
                    new_name: "renamed".into(),
                };
                let renamed =
                    crate::server::api::rename_profile(state_arg, path, Ok(axum::Json(body)));
                renamed.await.into_response().status()
            };
            assert!(status.is_success(), "{delete}: {status}");
            gate.resume.send(()).unwrap();
            let done = tokio::time::timeout_at(deadline, gate.done).await;
            let landed = done.expect("the orphaned write returned").unwrap();
            // A rebound clear is refused; a deleted profile's clear is gone with nothing to write.
            assert_eq!(landed, delete);
            let health = state.canonical_health.read().await.clone();
            assert_eq!(health, crate::daemon::RuntimeHealth::Healthy, "{delete}");
            if !delete {
                {
                    let kept = state.unstored_session_changes.lock().unwrap();
                    let entry = kept.get(&id).expect("the rebound clear stays kept");
                    assert_eq!(entry.profile, "renamed");
                    assert!(!entry.changes.is_empty() && !entry.writing);
                }
                let disk = test_support::load_instances_from_disk_for_test("renamed");
                assert_eq!(disk[0].acp_session_id.as_deref(), Some("old"));
            }

            retry_unstored_session_changes(&state).await;
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
            let work = crate::session::get_app_dir().unwrap().join("profiles/work");
            assert!(!work.exists(), "{delete}");
            if !delete {
                let disk = test_support::load_instances_from_disk_for_test("renamed");
                let row = disk.iter().find(|row| row.id == id).expect("the row");
                assert_eq!(row.acp_session_id, None);
                assert!(row.fork_pending.is_none());
            }
        }
    }

    /// A profile rename waits for a drain's write that outlived its cancelled caller, so the
    /// clear lands before the profile moves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn a_profile_rename_waits_for_an_orphaned_drain_write() {
        use axum::response::IntoResponse;
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id) = test_support::refused_fork_clear_in_for_test("work").await;
        let storage = crate::session::Storage::new_unwatched("work").unwrap();
        let lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
        let (caller_state, caller_id) = (state.clone(), id.clone());
        let caller = tokio::spawn(async move {
            let _namespace = caller_state.profile_namespace.read().await;
            let lock = caller_state.instance_lock(&caller_id).await;
            let _guard = lock.lock().await;
            drain_unstored_session_changes(&caller_state, &caller_id).await;
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let writing = || {
            let kept = state.unstored_session_changes.lock().unwrap();
            kept.get(&id).is_some_and(|entry| entry.writing)
        };
        while !writing() {
            assert!(
                std::time::Instant::now() < deadline,
                "the write never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        let body = crate::daemon::RenameProfileBody {
            new_name: "renamed".into(),
        };
        let path = axum::extract::Path("work".to_owned());
        let state_arg = axum::extract::State(state.clone());
        let rename = tokio::spawn(async move {
            let renamed = crate::server::api::rename_profile(state_arg, path, Ok(axum::Json(body)));
            renamed.await.into_response().status()
        });
        // Parked on the fence the write holds.
        let fence = state.profile_write_fence("work");
        while fence.try_read().is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the rename never waited"
            );
            tokio::task::yield_now().await;
        }
        drop(lifecycle);
        assert!(rename.await.unwrap().is_success());
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        let disk = test_support::load_instances_from_disk_for_test("renamed");
        let row = disk.iter().find(|row| row.id == id).expect("the row");
        assert_eq!(row.acp_session_id, None);
    }

    /// A drain's assignment write that outlives its cancelled caller opens a profile renamed or
    /// deleted since: a plain refusal that leaves health alone, and the retry lands the
    /// assignment under the new name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn an_orphaned_assignment_write_to_a_vanished_profile_keeps_health() {
        use axum::response::IntoResponse;
        for delete in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (state, id) = test_support::refused_fork_clear_in_for_test("work").await;
            retry_unstored_session_changes(&state).await;
            let generation = state.instances.read().await[0].lifecycle_generation;
            let mut frame = assigned(&id, 1, "new", 0);
            frame.worker_generation = None;
            state.unstored_session_changes.lock().unwrap().insert(
                id.clone(),
                UnstoredSessionChange {
                    profile: "work".into(),
                    generation,
                    changes: Vec::new(),
                    assignment: Some((frame, "new".into(), false)),
                    writing: false,
                    prior: None,
                    landed: None,
                    replayed: 0,
                },
            );
            let gate = kept_write_gate_for_test(&id);
            let (caller_state, caller_id) = (state.clone(), id.clone());
            let caller = tokio::spawn(async move {
                let _namespace = caller_state.profile_namespace.read().await;
                let lock = caller_state.instance_lock(&caller_id).await;
                let _guard = lock.lock().await;
                drain_unstored_session_changes(&caller_state, &caller_id).await;
            });
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            let entered = tokio::time::timeout_at(deadline, gate.entered).await;
            entered.expect("the drain scheduled its write").unwrap();
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());

            let path = axum::extract::Path("work".to_owned());
            let state_arg = axum::extract::State(state.clone());
            let status = if delete {
                crate::session::create_profile("other").unwrap();
                let query = crate::daemon::DeleteProfileQuery {
                    replacement_default: None,
                };
                let query = Ok(axum::extract::Query(query));
                let deleted = crate::server::api::delete_profile(state_arg, path, query);
                deleted.await.into_response().status()
            } else {
                let body = crate::daemon::RenameProfileBody {
                    new_name: "renamed".into(),
                };
                let renamed =
                    crate::server::api::rename_profile(state_arg, path, Ok(axum::Json(body)));
                renamed.await.into_response().status()
            };
            assert!(status.is_success(), "{delete}: {status}");
            gate.resume.send(()).unwrap();
            let done = tokio::time::timeout_at(deadline, gate.done).await;
            assert!(done.expect("the orphaned write returned").is_err());
            let health = state.canonical_health.read().await.clone();
            assert_eq!(health, crate::daemon::RuntimeHealth::Healthy, "{delete}");

            retry_unstored_session_changes(&state).await;
            assert!(state.unstored_session_changes.lock().unwrap().is_empty());
            let work = crate::session::get_app_dir().unwrap().join("profiles/work");
            assert!(!work.exists(), "{delete}");
            if !delete {
                let disk = test_support::load_instances_from_disk_for_test("renamed");
                assert_eq!(disk[0].acp_session_id.as_deref(), Some("new"));
            }
        }
    }

    /// A Stop refuses a kept change bound to another profile than the row's, and goes ahead once
    /// the reconciler's retry drops it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_refuses_a_kept_change_bound_to_another_profile() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id, _) = refused_clear_behind_a_worker().await;
        *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
        let elsewhere = |entry: &mut UnstoredSessionChange| entry.profile = "elsewhere".into();
        elsewhere(
            state
                .unstored_session_changes
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap(),
        );
        let stop = || {
            let target = crate::server::api::sessions::StructuredStopTarget::Session {
                turn: None,
                highest_seq: None,
            };
            crate::server::api::sessions::stop_structured_with_commit(
                &state,
                "default".into(),
                &id,
                target,
                None,
            )
        };
        assert!(KeptSessionChanges::of(&state, &id, "default").is_err());
        assert!(stop().await.is_err());
        assert_eq!(
            *state.canonical_health.read().await,
            crate::daemon::RuntimeHealth::Healthy
        );

        retry_unstored_session_changes(&state).await;
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        assert!(stop().await.is_ok());
    }

    /// A change captured for a profile before its rename neither replaces the rebound entry nor,
    /// once the profile is gone, brings back an entry for it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_late_change_never_replaces_or_resurrects_a_moved_entry() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, id) = test_support::refused_fork_clear_in_for_test("work").await;
        let generation = state.instances.read().await[0].lifecycle_generation;
        let rebound = |entry: &mut UnstoredSessionChange| entry.profile = "renamed".into();
        rebound(
            state
                .unstored_session_changes
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap(),
        );
        let work = crate::session::get_app_dir().unwrap().join("profiles/work");
        let late = || {
            let (owner, wanted) = (state.clone(), id.clone());
            tokio::task::spawn_blocking(move || {
                let cleared = Some((1, AcpSessionChange::Cleared));
                persist_or_keep(&owner, "work".into(), &wanted, generation, cleared, None)
            })
        };
        assert!(late().await.unwrap().is_err());
        let kept = |profile: &str| {
            let kept = state.unstored_session_changes.lock().unwrap();
            kept.get(&id).is_some_and(|entry| entry.profile == profile)
        };
        assert!(kept("renamed"));

        state.unstored_session_changes.lock().unwrap().clear();
        std::fs::remove_dir_all(&work).unwrap();
        assert!(late().await.unwrap().is_err());
        assert!(state.unstored_session_changes.lock().unwrap().is_empty());
        assert!(!work.exists());
    }

    // Applying Cleared must null the stored id and force a clean restart by
    // dropping the paired fork/import markers too: a /clear issued before a
    // pending fork/import resolves must still restart as session/new, not
    // re-session/fork the parent. See #3080.
    #[test]
    fn cleared_nulls_stored_id_and_pending_markers() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = Some("pre-clear-id".into());
        inst.fork_pending = Some("parent-acp-id".into());
        inst.import_pending = Some(true);

        let profile = apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Cleared),
            false,
            true,
        );

        assert_eq!(inst.acp_session_id, None, "clear drops the stored id");
        assert_eq!(
            inst.fork_pending, None,
            "clear drops fork_pending so restart does not re-fork the parent"
        );
        assert_eq!(
            inst.import_pending, None,
            "clear drops import_pending so restart is a clean session/new"
        );
        assert!(profile.is_some(), "the clear must persist");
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
            inst.view = crate::session::View::Structured;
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

    // Regression for the event-ordering the listener sees: an id assigned at
    // connect followed by a later /clear must end with no stored id. See #3080.
    #[test]
    fn assign_then_clear_leaves_no_stored_id() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;

        apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Assigned("old-id".into())),
            false,
            true,
        );
        assert_eq!(inst.acp_session_id, Some("old-id".into()));

        apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Cleared),
            false,
            true,
        );
        assert_eq!(
            inst.acp_session_id, None,
            "a /clear after an assignment must not leave the old id on disk"
        );

        // A terminal conversation is not this listener's to mutate.
        let mut inst = Instance::new("terminal", "/tmp/terminal");
        inst.view = crate::session::View::Terminal;
        inst.resume_intent = crate::session::ResumeIntent::Use("native-id".into());
        let expected = inst.conversation_state();

        assert_eq!(
            apply_acp_session_change(
                &mut inst,
                "terminal",
                Some(&AcpSessionChange::Assigned("acp-id".into())),
                false,
                true,
            ),
            None
        );
        assert!(expected.matches(&inst));
        assert_eq!(inst.acp_session_id, None);
    }

    // --- #2248: a structured session must heal out of a stale Stopped ---

    fn stopped_structured_instance() -> Instance {
        let mut inst = Instance::new("s", "/tmp/s");
        inst.view = crate::session::View::Structured;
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
        store.record(&id, 1, &stopped).expect("record");
        let service = &state.session_service;

        store.test_set_unavailable(true);
        assert_eq!(service.sidebar_status_at(&id, 1).await, None);
        store.test_set_unavailable(false);

        assert!(service.sidebar_status_at(&id, 1).await.is_some());
        store.record(&id, 2, &stopped).expect("record");
        store.test_fail_through_reads();
        assert_eq!(service.sidebar_status_at(&id, 2).await, None);
    }

    /// Daemon restart: an in-flight turn unblocks a persisted Stopped, a
    /// deliberate stop stays Stopped.
    #[tokio::test]
    async fn seed_acp_statuses_follows_the_folded_status() {
        use crate::acp::Event;
        let cases = [
            (
                Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    prompt_id: None,
                    text: "go".into(),
                    attachments: Vec::new(),
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
                Status::Running,
            ),
            (
                Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
                Status::Stopped,
            ),
        ];
        for (event, want) in cases {
            let inst = stopped_structured_instance();
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state
                .acp_event_store
                .record(&id, 1, &event)
                .expect("record");
            seed_acp_statuses(state.clone()).await.await.unwrap();
            assert_eq!(state.instances.read().await[0].status, want, "{event:?}");
        }

        // A session with no events has nothing to project and keeps its row.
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
        use crate::acp::state::test_support::prompt;
        let mut rows_read = Vec::new();
        for events_per_session in [10u64, 100] {
            let instances = (0..3).map(|_| stopped_structured_instance()).collect();
            let state = test_support::build_test_app_state(instances);
            let store = &state.acp_event_store;
            for inst in state.instances.read().await.iter() {
                let mut fold = crate::acp::state::AcpState::default();
                for seq in 1..=events_per_session {
                    store.record(&inst.id, seq, &prompt("go")).unwrap();
                    let _ = fold.apply_event(seq, prompt("go"));
                }
                let json = fold.to_checkpoint().unwrap();
                let status = fold.sidebar_status();
                assert_eq!(
                    store.write_checkpoint(&inst.id, events_per_session, status, &json),
                    crate::acp::event_store::CheckpointWrite::Written
                );
            }
            let before = store.rows_read();
            seed_acp_statuses(state.clone()).await.await.unwrap();
            rows_read.push(store.rows_read() - before);
            for inst in state.instances.read().await.iter() {
                assert_eq!(inst.status, Status::Running, "a stale Stopped is lifted");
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
            (None, false, Status::Running),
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
        state.acp_event_store.record(&id, 1, &go).unwrap();
        (state, id)
    }

    #[tokio::test]
    async fn a_boot_head_projection_replays_the_log_only_while_the_seed_is_pending() {
        let go = crate::acp::state::test_support::prompt("go");
        for seed_pending in [true, false] {
            let (state, id) = deferred_seed_fixture(Status::Stopped);
            state.acp_event_store.record(&id, 2, &go).unwrap();
            state.session_service.fold_control_state(&id).await;
            if seed_pending {
                let row = BootRow::of(&state.instances.read().await[0]);
                lock_boot_seeds(&state.boot_seeds).insert(id.clone(), BootSeed { row, head: 1 });
                state.acp_control_cache.mark(&id, 1);
            }
            assert_eq!(state.acp_control_cache.marked_status(&id), None);
            let before = state.acp_event_store.rows_read();
            let status = boot_head_status(&state, &id, 1).await;
            let read = state.acp_event_store.rows_read() - before;
            assert_eq!(
                (status, read > 0),
                (seed_pending.then_some(Status::Running), seed_pending),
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
        let _app_dir = crate::session::test_support::isolate_app_dir();
        for reverted_first in [false, true] {
            take_recorded_launches();
            let (state, _) = deferred_seed_fixture(Status::Idle);
            state.canonical_metadata.write().await.status_hooks.insert(
                "acp-deferred-seed".into(),
                StatusHookConfig {
                    enabled: true,
                    on_change: Some("notify".into()),
                    ..Default::default()
                },
            );
            state.runtime.publish(&state).await.unwrap();
            seed_acp_statuses(state.clone()).await.await.unwrap();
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
        }
    }

    /// Whether the row's own agent binding carries the attested route.
    fn attested_marker(row: &Instance) -> bool {
        row.agent_session_binding
            .as_ref()
            .and_then(|binding| binding.execution.as_ref())
            .is_some_and(|execution| execution.exported_default_store == Some(true))
    }

    /// #4127: a first `session/load` reattaching a legacy session re-assigns the
    /// very id the row already carries, so `apply_acp_session_change` takes its
    /// same-id arm and returns without persisting anything. The route the
    /// launch applied must still be attested there (on disk and in memory) or
    /// the legacy binding keeps deriving it from the configuration as it
    /// stands, which is the guess #4127 forbids.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_attests_the_observed_store_on_a_reused_acp_session() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Delivery {
            Live,
            StartupRecovery,
            IntegrationRecovery,
            FailedPromptRecovery,
            LaggedFailedPromptRecovery,
            Lagged,
            Reconciled,
        }
        use Delivery::*;
        for (tagged, cached_status, stale, pinned, renamed, delivery) in [
            (true, Status::Error, false, false, false, Live),
            (true, Status::Stopped, false, false, false, Live),
            (true, Status::Starting, false, false, false, Live),
            (true, Status::Starting, true, false, false, Live),
            (false, Status::Error, false, false, false, Live),
            (true, Status::Error, true, false, false, Live),
            (true, Status::Error, false, true, false, Live),
            (true, Status::Error, false, true, true, Live),
            (true, Status::Error, false, false, false, StartupRecovery),
            (
                true,
                Status::Error,
                false,
                false,
                false,
                IntegrationRecovery,
            ),
            (
                true,
                Status::Error,
                false,
                false,
                false,
                FailedPromptRecovery,
            ),
            (
                true,
                Status::Starting,
                false,
                false,
                false,
                FailedPromptRecovery,
            ),
            (
                true,
                Status::Starting,
                false,
                false,
                false,
                LaggedFailedPromptRecovery,
            ),
            (true, Status::Starting, false, false, false, Lagged),
            (true, Status::Starting, true, false, false, Lagged),
            (true, Status::Starting, false, false, false, Reconciled),
        ] {
            let case = (tagged, cached_status, stale, pinned, renamed, delivery);
            let replayed = matches!(delivery, Lagged | LaggedFailedPromptRecovery | Reconciled);
            let failed_prompt =
                matches!(delivery, FailedPromptRecovery | LaggedFailedPromptRecovery);
            let temp = tempfile::tempdir().expect("tempdir");
            let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
            let store = temp.path().join(".claude");
            std::fs::create_dir_all(&store).expect("store");

            let profile = "acp-listener-attested-store";
            let sid = "11111111-1111-4111-8111-111111111111";
            let binding = |marker: Option<bool>| crate::session::ConversationBinding {
                session_id: sid.into(),
                execution: Some(crate::session::ExecutionBinding {
                    agent: "claude".into(),
                    stores: vec![store.clone()],
                    configuration: Vec::new(),
                    cwd: temp.path().to_path_buf(),
                    cwd_filesystem: "host".into(),
                    filesystem: "host".into(),
                    exported_default_store: marker,
                }),
                provenance: crate::session::ConversationProvenance::Observed,
                transcript_path: None,
            };
            let mut inst = Instance::new("acp-session", "/tmp/acp");
            inst.view = crate::session::View::Structured;
            inst.source_profile = profile.to_string();
            inst.status = Status::Idle;
            inst.agent_session_id = Some(sid.into());
            inst.acp_session_id = Some(
                if pinned {
                    "previous-protocol-id"
                } else {
                    "attested-acp-id"
                }
                .into(),
            );
            // Legacy: no routing marker at all.
            inst.agent_session_binding = Some(binding(None));
            if pinned {
                inst.resume_intent = crate::session::ResumeIntent::Use(sid.into());
                let mut pin = binding(None);
                pin.provenance = crate::session::ConversationProvenance::Asserted;
                inst.resume_binding = Some(pin);
                inst.fork_pending = Some("original-parent".into());
                inst.import_pending = Some(true);
            }
            let id = inst.id.clone();
            seed_profile_store(profile, vec![inst.clone()]);
            inst.status = cached_status;
            let connection_recovery = matches!(delivery, StartupRecovery | IntegrationRecovery);
            if !connection_recovery {
                inst.last_error.set("earlier operation diagnostic");
            }
            let state = test_support::build_test_app_state(vec![inst]);
            test_support::refresh_canonical_metadata_for_test(&state).await;

            // What the drain published before the frame: the assigned id, and the
            // store route this launch actually applied.
            let observed = binding(Some(true)).execution.unwrap();
            let epoch = state
                .acp_supervisor
                .test_insert_worker_with_native_handoff(&id, "attested-acp-id", Some(observed))
                .await;
            let expected = state.instances.read().await[0].clone();
            let (native, ()) = crate::server::session_store::NativeSessionStore::open_for_launch(
                state.clone(),
                &expected,
                (),
            )
            .await
            .unwrap();
            state
                .acp_supervisor
                .current_lease(&id)
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: native,
                    generation: expected.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                }));
            if stale {
                let replacement = state.acp_supervisor.test_respawn_worker(&id).await;
                assert_ne!(replacement, epoch);
            }
            use crate::acp::state::test_support::{prompt, stopped};
            use crate::acp::state::{Event, IntegrationLostReason};
            let startup_error = || Event::startup_error("runner lost connection");
            let prior = match delivery {
                StartupRecovery => vec![startup_error()],
                IntegrationRecovery => vec![
                    Event::IntegrationLost {
                        reason: IntegrationLostReason::ProxyExited,
                    },
                    stopped("runner_control_lost"),
                ],
                FailedPromptRecovery | LaggedFailedPromptRecovery => vec![
                    prompt("first"),
                    Event::PromptRuntimeError {
                        message: "first failed".into(),
                        evidence: None,
                    },
                    stopped("prompt_failed"),
                    startup_error(),
                ],
                _ => Vec::new(),
            };
            let seq = prior.len() as u64 + 1;
            if cached_status == Status::Starting {
                state.retry_starting.lock().unwrap().insert(
                    id.clone(),
                    RetryAttempt {
                        attempt: 1,
                        watermark: seq - 1,
                        epoch: Some(epoch),
                        origin: RetryOrigin::Error,
                        rolled_back: false,
                    },
                );
            }
            for (index, event) in prior.into_iter().enumerate() {
                state
                    .acp_event_store
                    .record(&id, index as u64 + 1, &event)
                    .unwrap();
            }
            let event = crate::acp::Event::AcpSessionAssigned {
                acp_session_id: if stale {
                    "stale-producer-id"
                } else {
                    "attested-acp-id"
                }
                .into(),
            };
            if replayed || seq > 1 {
                state.acp_event_store.record(&id, seq, &event).unwrap();
            }
            if replayed {
                if !stale {
                    state
                        .acp_supervisor
                        .current_lease(&id)
                        .unwrap()
                        .retirement()
                        .assigned_seq
                        .store(seq, std::sync::atomic::Ordering::Release);
                }
                if matches!(delivery, Lagged | LaggedFailedPromptRecovery) {
                    recover_after_lag(&state, 1).await;
                } else {
                    crate::server::acp_reconciler::seed_in_flight_status(&state, &id).await;
                }
            }

            let listener = if !replayed {
                let gate = pause_assignment_listener_for_test(&id, seq);
                let listener = tokio::spawn(acp_event_listener(state.clone()));
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        session_id: id.clone(),
                        seq,
                        event: Arc::new(event),
                        worker_generation: tagged.then_some(epoch),
                        sidebar_status: None,
                        recorded_at: None,
                    })
                    .expect("listener is subscribed");
                let timeout = std::time::Duration::from_secs(5);
                tokio::time::timeout(timeout, gate.arrived)
                    .await
                    .unwrap()
                    .unwrap();
                if renamed {
                    let generation = state.instances.read().await[0].lifecycle_generation;
                    let response = axum::response::IntoResponse::into_response(
                        crate::server::api::sessions::rename_session(
                            axum::extract::State(state.clone()),
                            axum::extract::Path(id.clone()),
                            Default::default(),
                            Ok(axum::Json(
                                serde_json::from_value(
                                    serde_json::json!({"title": "renamed after native admission"}),
                                )
                                .unwrap(),
                            )),
                        )
                        .await,
                    );
                    assert_eq!(
                        response.status(),
                        axum::http::StatusCode::OK,
                        "{case:?}: rename"
                    );
                    let renamed = load_profile_row(profile, &id).unwrap();
                    assert_eq!(renamed.title, "renamed after native admission", "{case:?}");
                    assert_eq!(
                        renamed.lifecycle_generation, generation,
                        "{case:?}: display rename is not a new runtime"
                    );
                    assert_eq!(
                        state.acp_supervisor.current_lease(&id).unwrap().epoch(),
                        epoch,
                        "{case:?}: display rename preserves the runtime lease"
                    );
                }
                gate.release.send(()).unwrap();
                tokio::time::timeout(timeout, gate.applied)
                    .await
                    .unwrap()
                    .unwrap();
                Some(listener)
            } else {
                None
            };
            let row = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .clone();
            if let Some(listener) = listener {
                listener.abort();
                let _ = listener.await;
            }

            assert_eq!(
                row.acp_session_id.as_deref(),
                Some("attested-acp-id"),
                "{case:?}"
            );
            assert_eq!(
                row.status,
                if failed_prompt {
                    Status::Error
                } else if tagged
                    && !stale
                    && (matches!(cached_status, Status::Stopped | Status::Starting)
                        || connection_recovery)
                {
                    Status::Idle
                } else {
                    cached_status
                },
                "{case:?}: assignment is not operation success"
            );
            assert_eq!(
                state.retry_starting.lock().unwrap().contains_key(&id),
                cached_status == Status::Starting && stale
            );
            assert_eq!(
                row.last_error.as_deref(),
                (!connection_recovery).then_some("earlier operation diagnostic"),
                "{case:?}"
            );
            let durable = load_profile_row(profile, &id).expect("row");
            if cached_status == Status::Starting && !stale && !failed_prompt {
                assert!(
                    row.last_idle_at.is_some(),
                    "{case:?}: a ready Retry updates Last activity"
                );
                assert_eq!(
                    durable.last_idle_at, row.last_idle_at,
                    "{case:?}: Last activity survives reload"
                );
            }
            assert_eq!(
                attested_marker(&durable),
                tagged && !stale,
                "{case:?}: only a scoped current observation may attest the store"
            );
            if pinned {
                for candidate in [&row, &durable] {
                    assert_eq!(
                        candidate.resume_intent,
                        crate::session::ResumeIntent::Use(sid.into()),
                        "{case:?}"
                    );
                    let pin = candidate.resume_binding.as_ref().unwrap();
                    assert_eq!(pin.session_id, sid, "{case:?}");
                    assert_eq!(
                        pin.provenance,
                        crate::session::ConversationProvenance::Asserted,
                        "{case:?}"
                    );
                    assert_eq!(
                        pin.execution.as_ref().unwrap().stores,
                        vec![store.clone()],
                        "{case:?}"
                    );
                    assert!(
                        candidate.fork_pending.is_none(),
                        "{case:?}: scoped completion owns its fork"
                    );
                    assert!(
                        candidate.import_pending.is_none(),
                        "{case:?}: scoped completion owns its import"
                    );
                }
            }
            state.acp_supervisor.test_remove_worker(&id).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn delayed_assignment_preserves_newer_choice_and_uncompleted_flow() {
        use crate::session::{
            ConversationBinding, ConversationProvenance, ExecutionBinding, ResumeIntent,
        };

        for case in [
            "use_other",
            "use_same",
            "cleared",
            "fork",
            "import_new",
            "import_same",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
            let profile = "acp-assignment-choice";
            let store = temp.path().join("selected-store");
            std::fs::create_dir_all(&store).unwrap();
            let execution = ExecutionBinding {
                agent: "claude".into(),
                stores: vec![store],
                configuration: Vec::new(),
                cwd: temp.path().to_path_buf(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            };
            let mut inst =
                Instance::new("assignment-choice", temp.path().to_string_lossy().as_ref());
            inst.view = crate::session::View::Structured;
            inst.source_profile = profile.into();
            inst.status = Status::Idle;
            inst.agent_session_id = Some("11111111-1111-4111-8111-111111111111".into());
            inst.acp_session_id = Some("old-protocol".into());
            inst.agent_session_binding = Some(ConversationBinding {
                session_id: "11111111-1111-4111-8111-111111111111".into(),
                execution: Some(execution.clone()),
                provenance: ConversationProvenance::Observed,
                transcript_path: None,
            });
            let id = inst.id.clone();
            seed_profile_store(profile, vec![inst.clone()]);
            let mut cached = inst.clone();
            cached.status = Status::Error;
            cached.last_error.set("operation A failed");
            let state = test_support::build_test_app_state(vec![cached]);
            test_support::refresh_canonical_metadata_for_test(&state).await;
            let assigned = if case == "import_same" {
                "old-protocol"
            } else {
                "22222222-2222-4222-8222-222222222222"
            };
            let mut observed = execution.clone();
            observed.exported_default_store = Some(true);
            let epoch = state
                .acp_supervisor
                .test_insert_worker_with_native_handoff(&id, assigned, Some(observed))
                .await;
            let original = state.instances.read().await[0].clone();
            let (native, ()) = crate::server::session_store::NativeSessionStore::open_for_launch(
                state.clone(),
                &original,
                (),
            )
            .await
            .unwrap();
            state
                .acp_supervisor
                .current_lease(&id)
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: native,
                    generation: original.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                }));
            let gate = pause_assignment_listener_for_test(&id, 1);
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let event = crate::acp::Event::AcpSessionAssigned {
                acp_session_id: assigned.into(),
            };
            state.acp_event_store.record(&id, 1, &event).unwrap();
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    session_id: id.clone(),
                    seq: 1,
                    event: Arc::new(event),
                    worker_generation: Some(epoch),
                    sidebar_status: None,
                    recorded_at: None,
                })
                .unwrap();
            let timeout = std::time::Duration::from_secs(5);
            tokio::time::timeout(timeout, gate.arrived)
                .await
                .unwrap()
                .unwrap();

            // The old frame is queued before a new native choice commits. Keeping the
            // original epoch in the same-ID cases deliberately is not context authority.
            if !matches!(case, "use_same" | "import_same") {
                state.acp_supervisor.test_remove_worker(&id).await;
            }
            let mut chosen = inst;
            chosen.lifecycle_generation += 1;
            match case {
                "use_other" | "use_same" => {
                    let target = if case == "use_same" {
                        assigned
                    } else {
                        "33333333-3333-4333-8333-333333333333"
                    };
                    chosen.resume_intent = ResumeIntent::Use(target.into());
                    chosen.resume_binding = Some(ConversationBinding {
                        session_id: target.into(),
                        execution: Some(execution.clone()),
                        provenance: ConversationProvenance::Asserted,
                        transcript_path: None,
                    });
                    chosen.import_pending = Some(true);
                }
                "cleared" => chosen.resume_intent = ResumeIntent::Cleared,
                "fork" => {
                    chosen.resume_intent = ResumeIntent::Fork {
                        from: "44444444-4444-4444-8444-444444444444".into(),
                    };
                    chosen.fork_pending = Some("44444444-4444-4444-8444-444444444444".into());
                    chosen.import_pending = Some(true);
                }
                "import_new" | "import_same" => chosen.import_pending = Some(true),
                _ => unreachable!(),
            }
            let storage = crate::session::Storage::new_unwatched(profile).unwrap();
            {
                let _lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
                storage
                    .update(|rows, _| {
                        *rows.iter_mut().find(|row| row.id == id).unwrap() = chosen.clone();
                        Ok(())
                    })
                    .unwrap();
            }
            let mut cached = chosen.clone();
            cached.status = Status::Error;
            cached.last_error.set("operation A failed");
            *state
                .instances
                .write()
                .await
                .iter_mut()
                .find(|row| row.id == id)
                .unwrap() = cached;
            gate.release.send(()).unwrap();
            tokio::time::timeout(timeout, gate.applied)
                .await
                .unwrap()
                .unwrap();
            listener.abort();
            let _ = listener.await;

            let cached = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .clone();
            let durable = load_profile_row(profile, &id).unwrap();
            let expected_id = if case == "use_same" {
                assigned
            } else {
                "old-protocol"
            };
            for candidate in [&cached, &durable] {
                assert_eq!(
                    candidate.acp_session_id.as_deref(),
                    Some(expected_id),
                    "{case}"
                );
                assert!(
                    chosen.conversation_state().matches(candidate),
                    "{case}: choice/store changed"
                );
                assert_eq!(candidate.fork_pending, chosen.fork_pending, "{case}");
                assert_eq!(candidate.import_pending, chosen.import_pending, "{case}");
                assert_eq!(
                    candidate.lifecycle_generation, chosen.lifecycle_generation,
                    "{case}"
                );
            }
            assert_eq!(
                cached.status,
                Status::Error,
                "{case}: identity is not operation success"
            );
            assert_eq!(
                cached.last_error.as_deref(),
                Some("operation A failed"),
                "{case}"
            );
            assert_eq!(
                durable.status,
                Status::Idle,
                "{case}: observation is status-neutral"
            );
            assert!(
                matches!(state.acp_event_store.handoff_context_event(&id, 0, 1).unwrap(),
                Some((1, crate::acp::Event::AcpSessionAssigned { acp_session_id }))
                    if acp_session_id == assigned),
                "{case}: retain historical event"
            );
            state.acp_supervisor.test_remove_worker(&id).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn real_attach_commits_pending_fork_and_same_sid_import_without_reseeding_history() {
        // `prelogged`: a crash left the child in the fork's log before its session committed.
        for (case, fork, prelogged) in [
            ("forked child", true, false),
            ("forked child already logged", true, true),
            ("same-SID import", false, false),
        ] {
            real_attach_completes_pending_context(case, fork, prelogged).await;
        }
    }

    async fn real_attach_completes_pending_context(case: &str, fork: bool, prelogged: bool) {
        use crate::acp::supervisor::test_support::HeldAttachRunner;
        let temp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "real-attach-assignment";
        let mut inst = Instance::new("attached-native-context", temp.path().to_str().unwrap());
        inst.source_profile = profile.into();
        inst.view = crate::session::View::Structured;
        inst.tool = "test-agent".into();
        inst.status = Status::Idle;
        inst.lifecycle_generation = 37;
        let id = inst.id.clone();
        let mut runner = HeldAttachRunner::ready(&id, temp.path(), 71, Some(profile));
        let child = runner.record.stored_acp_session_id.clone().unwrap();
        inst.agent_session_id = Some(child.clone());
        inst.acp_session_id = (!fork).then(|| child.clone());
        inst.fork_pending = fork.then(|| "original-parent-context".into());
        inst.import_pending = Some(true);
        inst.fork_parent_session_id = fork.then(|| "parent-row".to_string());
        // The roster the fork's launch captured; its parent later gains `c2`.
        let parent_child = |id: &str| -> crate::acp::state::SubagentRecord {
            serde_json::from_value(serde_json::json!({"session_id": id, "parent_session_id": "original-parent-context", "state": "idle"})).unwrap()
        };
        inst.fork_children = fork.then(|| vec![parent_child("c1")]);
        seed_profile_store(profile, vec![inst.clone()]);

        let store = Arc::new(
            crate::acp::event_store::EventStore::open(&temp.path().join("attach-history.db"), 100)
                .unwrap(),
        );
        for (seq, event) in [
            (
                1,
                crate::acp::Event::UserPromptSent {
                    text: "original explicit request".into(),
                    attachments: vec![],
                    prompt_id: None,
                    merged_prompt_ids: Vec::new(),
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            ),
            (
                2,
                crate::acp::Event::AgentMessageChunk {
                    text: "history before daemon restart".into(),
                    message_id: None,
                },
            ),
            (
                3,
                crate::acp::Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
            ),
        ] {
            store.record(&id, seq, &event).unwrap();
        }
        if prelogged {
            let mut logged = parent_child("c1");
            logged.parent_session_id = child.clone();
            let event = crate::acp::Event::SubagentUpdated {
                subagent: logged,
                at: crate::time::Timestamp::now(),
            };
            store.record(&id, 4, &event).unwrap();
        }
        let assigned = crate::acp::Event::AcpSessionAssigned {
            acp_session_id: "original-parent-context".into(),
        };
        store.record("parent-row", 1, &assigned).unwrap();
        for (seq, id) in [(2, "c1"), (3, "c2")] {
            let event = crate::acp::Event::SubagentUpdated {
                subagent: parent_child(id),
                at: crate::time::Timestamp::now(),
            };
            store.record("parent-row", seq, &event).unwrap();
        }
        let build = |row| {
            test_support::build_test_app_state_impl_with_event_store(
                vec![row],
                vec![],
                vec![],
                None,
                Some(store.clone()),
                |_| {},
                |supervisor| supervisor,
            )
        };
        let mut state = build(inst);
        let timeout = std::time::Duration::from_secs(5);
        for round in 0..2 {
            test_support::refresh_canonical_metadata_for_test(&state).await;
            state.acp_supervisor.hydrate_seqs(store.all_session_seqs());
            let gate = assignment_listener_gate_for_test(&id, None);
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            let fork_parent = {
                let rows = state.instances.read().await;
                let row = rows.iter().find(|row| row.id == id).unwrap();
                row.fork_pending.clone().zip(row.fork_children.clone())
            };
            tokio::time::timeout(
                timeout,
                state.acp_supervisor.attach_forked(
                    id.clone(),
                    temp.path().to_path_buf(),
                    vec![],
                    false,
                    None,
                    fork_parent.clone(),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            // This receipt comes from the real control peer after SessionReady,
            // not from the registry's initial SID hint or a manually installed lease.
            assert_eq!(
                tokio::time::timeout(timeout, runner.resumed_session())
                    .await
                    .unwrap(),
                child
            );
            tokio::time::timeout(timeout, gate.arrived)
                .await
                .unwrap()
                .unwrap();
            gate.release.send(()).unwrap();
            tokio::time::timeout(timeout, gate.applied)
                .await
                .unwrap()
                .unwrap();
            let cached = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .clone();
            let durable = load_profile_row(profile, &id).unwrap();
            for row in [&cached, &durable] {
                assert_eq!(
                    row.acp_session_id.as_deref(),
                    Some(child.as_str()),
                    "{case}, round {round}"
                );
                assert!(
                    row.fork_pending.is_none() && row.fork_children.is_none(),
                    "{case}, round {round}: do not fork the parent again"
                );
                assert!(
                    row.import_pending.is_none(),
                    "{case}, round {round}: do not seed history again"
                );
            }
            let history = store.replay_from(&id, 0);
            assert_eq!(
                history
                    .iter()
                    .filter(|(_, event)| matches!(event, crate::acp::Event::UserPromptSent { .. }))
                    .count(),
                1,
                "{case}, round {round}: retain the original explicit request"
            );
            let copied: Vec<_> = history
                .iter()
                .filter_map(|(_, event)| match event {
                    crate::acp::Event::SubagentUpdated { subagent, .. } => Some((
                        subagent.session_id.as_str(),
                        subagent.parent_session_id.as_str(),
                    )),
                    _ => None,
                })
                .collect();
            let expected: &[(&str, &str)] = if fork { &[("c1", child.as_str())] } else { &[] };
            assert_eq!(
                copied, expected,
                "{case}, round {round}: the launch's roster copied once"
            );
            assert_eq!(history.iter().filter(|(_, event)| matches!(event,
                crate::acp::Event::AgentMessageChunk { text, .. } if text == "history before daemon restart"
            )).count(), 1, "{case}, round {round}: retain history without replay duplicates");
            assert_eq!(
                state.acp_supervisor.running_identity(&id),
                Some(runner.identity),
                "{case}, round {round}: retain the native runner"
            );
            listener.abort();
            let _ = listener.await;
            tokio::time::timeout(timeout, state.acp_supervisor.detach_all())
                .await
                .unwrap();
            assert!(crate::process::worker_registry::is_record_live(
                &runner.record
            ));
            if round == 0 {
                // A new daemon observes the committed child with the original history
                // and reattaches through Initialize -> ResumeSession -> SessionReady again.
                state = build(durable);
            }
        }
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
        let frame = AcpBroadcastFrame {
            session_id: "sess1".into(),
            seq: 1,
            event: Arc::new(crate::acp::Event::ApprovalRequested {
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
            worker_generation: None,
            sidebar_status: None,
            recorded_at: None,
        };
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
        state
            .acp_event_store
            .record(id, seq, event)
            .expect("record");
        state.acp_control_cache.apply_if_cached(id, seq, event);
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
        row.view = crate::session::View::Structured;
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
            .record(&id, 1, &approval_requested("a"))
            .expect("record");
        state
            .acp_event_store
            .record(&id, 2, &approval_requested("b"))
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
            .record(&id, 1, &approval_requested("a"))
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
