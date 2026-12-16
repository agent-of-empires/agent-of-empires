//! The ACP event listener: turning agent events into session status,
//! unread marks, and stored session ids.

use crate::server::push::{publish_boot_seed, publish_status_change, StatusChange};
use crate::session::Instance;
use crate::session::Status;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, RwLock};

use super::state::{instance_lock_in, AppState};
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

/// Applies live status, unread and session-id observations.
/// One line per lifecycle frame. Approval lines carry the call id, never the
/// title: for Bash-style tools the title is the full command.
/// `Failed` carries the one-shot's last output line, which the one-shot already logged at debug;
/// the warning names only the outcome so child text never reaches the default level.
fn log_smart_rename_outcome(
    session: &str,
    result: &Result<(), crate::session::smart_rename::SmartRenameError>,
) {
    use crate::session::smart_rename::SmartRenameError;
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

pub(super) async fn acp_event_listener(state: Arc<AppState>) {
    let mut rx = state.acp_events_tx.subscribe();
    loop {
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
            let approval_title = approval.tool_call.name.clone();
            let destructive = approval.destructive;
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
                    acp_ws::trigger_approval_push(
                        &state_for_push,
                        &session_id,
                        &approval_title,
                        destructive,
                        &nonce.0,
                        seq,
                    )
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
            let question = elicitation.message.clone();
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
                    acp_ws::trigger_question_push(
                        &state_for_push,
                        &session_id,
                        &question,
                        &nonce.0,
                        seq,
                    )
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
            crate::session::smart_rename::should_trigger_smart_rename(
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
                        let result = crate::session::smart_rename::try_smart_rename(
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
            crate::session::conversation_summary::should_trigger_summary(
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
                    crate::session::conversation_summary::try_conversation_summary(
                        state_for_summary,
                        session_id,
                        crate::session::conversation_summary::SummaryTrigger::Auto,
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
        let (profile_to_save, unread_profile, idle_stamp) = {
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
            canonical_changed |= profile_to_save.is_some();
            let idle_stamp = inst
                .last_idle_at
                .filter(|_| inst.last_idle_at != idle_before)
                .map(|at| (at, inst.source_profile.clone()));
            (profile_to_save, unread_profile, idle_stamp)
        };
        if canonical_changed {
            state.note_row_mutation();
        }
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
        if let Some(profile) = unread_profile {
            let lock = state.instance_lock(&frame.session_id).await;
            persist_and_mirror_unread(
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
        if canonical_changed {
            state.runtime.request_publish();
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
    use crate::session::SessionStore;

    let _namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&frame.session_id).await;
    let _identity = lock.lock().await;
    if frame.worker_generation.is_some_and(|issued| {
        state
            .acp_supervisor
            .current_lease(&frame.session_id)
            .is_some_and(|lease| lease.epoch() != issued)
    }) {
        return;
    }
    let (profile, generation, conversation, previous_id, cached_status) = {
        let rows = state.instances.read().await;
        let Some(row) = rows.iter().find(|row| row.id == frame.session_id) else {
            return;
        };
        if !row.is_structured() {
            return;
        }
        (
            row.source_profile.clone(),
            row.lifecycle_generation,
            row.conversation_state(),
            row.acp_session_id.clone(),
            row.status,
        )
    };
    if from_replay && cached_status != Status::Starting {
        return;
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
            let native = crate::server::session_store::NativeSessionStore::open(
                owner.clone(),
                &profile,
                None,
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
                apply_acp_session_change(row, &id, Some(&change), correlated, true);
                if correlated {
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
    drop(_identity);
    drop(_namespace);
    match saved {
        Ok(Ok(Some((profile, at)))) => {
            persist_last_idle_at(
                state.file_watch.clone(),
                frame.session_id.clone(),
                profile,
                at,
            )
            .await;
        }
        Ok(Ok(None)) => {}
        Ok(Err(error)) => tracing::warn!(target: "acp.event_listener",
            session = %frame.session_id, "save after acp_session_id update: {error}"),
        Err(error) => tracing::warn!(target: "acp.event_listener",
            session = %frame.session_id, "spawn_blocking join error during acp_session_id save: {error}"),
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

/// The sidebar status at a deferred session's boot head. Any hydrate of the
/// session records it on the way past, so the seed and the fold share one
/// replay; only a fold warmed before the boot mark replays to it again.
async fn boot_head_status(state: &AppState, id: &str, boot_head: u64) -> Option<Status> {
    state.session_service.fold_control_state(id).await;
    match state.acp_control_cache.marked_status(id) {
        Some(status) => Some(status),
        None => state.session_service.sidebar_status_at(id, boot_head).await,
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

/// The Retry attempt that owns a row's `Starting`, by session id; a frame that settles the row
/// removes its entry. Never held across an await. Order: `instances`, then the supervisor's
/// `workers`, then this map; a session's seq counter may be held when this map is taken
/// ([`StartupErrorClaim`]), so nothing takes a counter while holding it. `retired_through` is
/// read before this map is locked.
pub(crate) type RetryStarting = std::sync::Mutex<std::collections::HashMap<String, RetryAttempt>>;

/// A failed attempt's right to publish its startup error, re-checked when its seq is allocated.
/// Watermarks are read under the owner lock, so the error is either allocated below a later
/// attempt's watermark or not at all.
pub(crate) struct StartupErrorClaim<'a> {
    owners: &'a RetryStarting,
    id: &'a str,
    attempt: u64,
}

impl StartupErrorClaim<'_> {
    /// The owner lock, while this attempt still owns an unsettled row.
    pub(crate) fn owned(
        &self,
    ) -> Option<std::sync::MutexGuard<'_, std::collections::HashMap<String, RetryAttempt>>> {
        #[cfg(test)]
        retry_test_gate::BlockingGate::wait(&format!("{}#claim", self.id));
        let owners = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        if !owners
            .get(self.id)
            .is_some_and(|owner| owner.attempt == self.attempt && !owner.rolled_back)
        {
            return None;
        }
        Some(owners)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetryAttempt {
    attempt: u64,
    /// The latest event seq when the attempt began: frames at or below it are a retired worker's.
    watermark: u64,
    /// The launch's epoch, once admitted: once its worker is installed, the attempt can no
    /// longer roll back. `None` while a resumed stop's sandbox is still being prepared.
    epoch: Option<u64>,
    /// The status the first attempt started from; a takeover keeps it.
    origin: RetryOrigin,
    /// The attempt's launch failed and its rollback restored the Error. Kept until the new worker
    /// reports past its cutoff, since its startup error can arrive after the rollback.
    rolled_back: bool,
}

#[cfg(test)]
impl RetryAttempt {
    pub(crate) fn is_rolled_back(&self) -> bool {
        self.rolled_back
    }

    /// Marks `id`'s attempt rolled back, keeping its epoch and watermark.
    pub(crate) fn mark_rolled_back_for_test(retry_starting: &RetryStarting, id: &str) {
        retry_starting
            .lock()
            .unwrap()
            .get_mut(id)
            .expect("a Retry owns the row")
            .rolled_back = true;
    }

    pub(crate) fn rolled_back_for_test() -> Self {
        Self {
            attempt: 0,
            watermark: 0,
            epoch: None,
            origin: RetryOrigin::Error,
            rolled_back: true,
        }
    }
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

impl RetryAttempt {
    /// The seq through which frames are a retired worker's: the watermark, or past what this
    /// attempt's install published for the worker it replaced (cancelled requests, detached
    /// background work). `retired` is the supervisor's `retired_through` for the session.
    fn retired_through(&self, retired: Option<(u64, u64)>) -> u64 {
        match retired {
            Some((epoch, seq)) if Some(epoch) == self.epoch => self.watermark.max(seq),
            _ => self.watermark,
        }
    }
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

/// The status a Retry starts from, which decides what a failed launch leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryOrigin {
    Error,
    /// A `Stopped` row that `resume_structured_stop` saved `Idle`.
    ResumedStop,
}

impl RetryOrigin {
    fn policy(self) -> StatusPolicy {
        match self {
            Self::Error => StatusPolicy::Launch,
            Self::ResumedStop => StatusPolicy::ResumedLaunch,
        }
    }

    fn prior(self) -> Status {
        match self {
            Self::Error => Status::Error,
            Self::ResumedStop => Status::Idle,
        }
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
                apply_status_intent(inst, origin.policy(), Status::Starting, &state.status_tx);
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
    pub(crate) fn fail_preparation(mut self, agent: &str, error: &anyhow::Error) {
        if error.is::<crate::session::LifecycleReservationError>()
            || error.is::<crate::session::SessionGone>()
            || error.is::<crate::session::StartBlocked>()
            || error.is::<crate::session::SandboxLoginRequired>()
            || error.is::<crate::session::NativeStoreUnavailable>()
        {
            return;
        }
        self.failure = Some(RetryFailure {
            message: format!(
                "Failed to prepare the sandbox for structured view agent {agent:?}: {error:#}"
            ),
            cause: crate::session::SandboxLoginUnsupported::cause_of(error),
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
            | E::AgentNotAllowed(_)
            | E::AlreadyRunning(_)
            | E::RestartInProgress(_)
            | E::CapacityFull { .. }
            | E::SpawnCancelled(_)
            | E::PurgeInProgress(_)
            | E::TeardownPending(_)
            | E::Superseded(_)
            | E::Blocked(_)
            | E::StopSuperseded(_)
            | E::SessionGone(_)
            | E::NativeStoreUnavailable
            | E::EventStoreUnavailable(_) => false,
        };
        if agent_failed {
            self.failure = Some(RetryFailure {
                message: format!("Failed to start structured view agent {agent:?}: {error}"),
                cause: None,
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
        if let Some(RetryFailure { message, cause }) = failure {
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
        let restored = commit_status_intent(inst, StatusPolicy::Authoritative, origin.prior());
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
                inst.import_pending = None;
            }
        }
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
#[derive(Debug, PartialEq, Eq, Clone)]
pub(super) enum AcpSessionChange {
    Assigned(String),
    Reset(String),
    /// A user `/clear`: drop the stored resume id so the next worker
    /// restart starts a fresh `session/new` instead of resurrecting the
    /// pre-clear conversation via `session/load`. See #3080.
    Cleared,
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
pub(crate) mod retry_test_gate {
    use tokio::sync::oneshot;

    type Fault = fn() -> anyhow::Error;
    static PREPARATION_FAULTS: std::sync::Mutex<Vec<(String, Fault)>> =
        std::sync::Mutex::new(Vec::new());

    /// Test-only: `id`'s next sandbox preparation fails with `fault()`.
    pub(crate) fn fail_next_preparation(id: &str, fault: Fault) {
        PREPARATION_FAULTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id.to_owned(), fault));
    }

    pub(crate) fn take_preparation_fault(id: &str) -> Option<anyhow::Error> {
        let mut faults = PREPARATION_FAULTS.lock().unwrap_or_else(|e| e.into_inner());
        let at = faults.iter().position(|(fault, _)| fault == id)?;
        Some(faults.remove(at).1())
    }

    type Gate = (Option<oneshot::Sender<()>>, Option<oneshot::Receiver<()>>);
    static GATES: std::sync::Mutex<Vec<(String, Gate)>> = std::sync::Mutex::new(Vec::new());

    /// Test-only: parks a Retry for `id` until released: its rollback, before it takes
    /// `instances`; with `id#mode`, a spawn applying its mode to an installed worker; or with
    /// `id#launched`, a spawn past both; with `id#retire`, an install between publishing for the
    /// retired worker and its final cutoff; with `id#evidence`, a status read between its scan
    /// and its apply; with `id#prepare`, a Retry before its sandbox is prepared. Dropping the
    /// gate releases a parked Retry.
    pub(crate) struct RevertGate {
        id: String,
        release: Option<oneshot::Sender<()>>,
    }

    impl RevertGate {
        /// The gate, and a receiver that fires when a rollback parks at it.
        pub(crate) fn arm(id: &str) -> (Self, oneshot::Receiver<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            GATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((id.to_owned(), (Some(entered_tx), Some(release_rx))));
            let gate = Self {
                id: id.to_owned(),
                release: Some(release_tx),
            };
            (gate, entered_rx)
        }

        pub(crate) fn release(mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }

        pub(crate) async fn wait(id: &str) {
            let gate = {
                let mut gates = GATES.lock().unwrap_or_else(|e| e.into_inner());
                gates
                    .iter_mut()
                    .find(|(gated, _)| gated == id)
                    .map(|(_, (entered, release))| (entered.take(), release.take()))
            };
            if let Some((entered, Some(release))) = gate {
                if let Some(entered) = entered {
                    let _ = entered.send(());
                }
                // A dropped gate closes the channel, which releases the rollback too.
                let _ = release.await;
            }
        }
    }

    impl Drop for RevertGate {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            GATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(gated, _)| gated != &self.id);
        }
    }

    type BlockingSlot = (
        Option<oneshot::Sender<()>>,
        Option<std::sync::mpsc::Receiver<()>>,
    );
    static BLOCKING_GATES: std::sync::Mutex<Vec<(String, BlockingSlot)>> =
        std::sync::Mutex::new(Vec::new());

    /// Test-only: parks a startup error's allocation, which runs off the async workers, until
    /// released: with `id#counter`, before it takes the session's seq counter; with `id#claim`,
    /// holding the counter, before it re-checks ownership; with `id#allocate`, past the claim,
    /// before it allocates. A parked thread gives up after 30 s, and dropping the gate
    /// releases it.
    pub(crate) struct BlockingGate {
        id: String,
        release: Option<std::sync::mpsc::SyncSender<()>>,
    }

    impl BlockingGate {
        /// The gate, and a receiver that fires when an allocation parks at it.
        pub(crate) fn arm(id: &str) -> (Self, oneshot::Receiver<()>) {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
            BLOCKING_GATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((id.to_owned(), (Some(entered_tx), Some(release_rx))));
            let gate = Self {
                id: id.to_owned(),
                release: Some(release_tx),
            };
            (gate, entered_rx)
        }

        pub(crate) fn release(mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }

        pub(crate) fn wait(id: &str) {
            let gate = {
                let mut gates = BLOCKING_GATES.lock().unwrap_or_else(|e| e.into_inner());
                gates
                    .iter_mut()
                    .find(|(gated, _)| gated == id)
                    .map(|(_, (entered, release))| (entered.take(), release.take()))
            };
            if let Some((entered, Some(release))) = gate {
                if let Some(entered) = entered {
                    let _ = entered.send(());
                }
                // A dropped gate disconnects the channel, which releases the thread too.
                let _ = release.recv_timeout(std::time::Duration::from_secs(30));
            }
        }
    }

    impl Drop for BlockingGate {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            BLOCKING_GATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(gated, _)| gated != &self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::protocol::AcpBroadcastFrame;
    use crate::server::test_support;

    /// An epoch no worker is installed under, for a Retry whose launch these tests never install.
    const NO_LAUNCH: u64 = 0;

    /// #3741: the tally follows the decision that reached the agent, and
    /// a cancellation is not a user decision, so it counts as nothing.
    /// The endpoint cannot do this itself: an answered option list posts
    /// an allow-shaped decision whatever the option turns out to mean.
    #[test]
    fn approval_tally_counts_the_effective_decision_and_skips_cancellations() {
        use crate::acp::approvals::ApprovalDecision;
        use std::sync::atomic::Ordering::Relaxed;

        let state = test_support::build_test_app_state(vec![]);
        let counts = || {
            let c = &state.telemetry_structured;
            (
                c.approvals_allow.load(Relaxed),
                c.approvals_allow_always.load(Relaxed),
                c.approvals_deny.load(Relaxed),
            )
        };
        assert_eq!(counts(), (0, 0, 0));

        record_approval_decision(&state, ApprovalDecision::Allow);
        record_approval_decision(&state, ApprovalDecision::AllowAlways);
        record_approval_decision(&state, ApprovalDecision::Deny);
        record_approval_decision(&state, ApprovalDecision::Deny);
        assert_eq!(counts(), (1, 1, 2));

        record_approval_decision(&state, ApprovalDecision::Cancelled);
        assert_eq!(counts(), (1, 1, 2), "a cancellation is not a decision");
    }

    /// #3181: the automatic mark's predicate for a structured row, driven off
    /// the live ACP turn-end event. One table rather than a test per case, per
    /// the repo's compile-cost rule.
    #[test]
    fn should_mark_acp_unread_only_on_a_structured_running_to_idle_turn_end() {
        // (name, structured, old_status, new_status, unread_enabled, already_unread, expected)
        let cases = [
            (
                "turn finished",
                true,
                Status::Running,
                Status::Idle,
                true,
                false,
                true,
            ),
            // The turn stopped while still blocked on the user, who is by
            // construction present for it; an answered approval comes back
            // through Running first, so this is not the answered-then-completed
            // path.
            (
                "still blocked on the user",
                true,
                Status::Waiting,
                Status::Idle,
                true,
                false,
                false,
            ),
            (
                "crashed, not finished",
                true,
                Status::Running,
                Status::Error,
                true,
                false,
                false,
            ),
            (
                "turn starting",
                true,
                Status::Idle,
                Status::Running,
                true,
                false,
                false,
            ),
            (
                "no transition applied",
                true,
                Status::Running,
                Status::Running,
                true,
                false,
                false,
            ),
            (
                "feature off",
                true,
                Status::Running,
                Status::Idle,
                false,
                false,
                false,
            ),
            // Re-marking would churn the flock once per turn, and would undo a
            // read the user has not been given a new turn to earn.
            (
                "already unread",
                true,
                Status::Running,
                Status::Idle,
                true,
                true,
                false,
            ),
            // Terminal rows stay with the tmux poll loop's
            // `decide_passive_transition`.
            (
                "terminal row, owned elsewhere",
                false,
                Status::Running,
                Status::Idle,
                true,
                false,
                false,
            ),
        ];
        for (name, structured, old, new, enabled, already_unread, expected) in cases {
            let mut inst = Instance::new(name, "/tmp/test");
            if structured {
                inst.view = crate::session::View::Structured;
            }
            // The helper reads the row *after* `apply_status_intent` ran.
            inst.status = new;
            inst.unread = already_unread;
            assert_eq!(
                should_mark_acp_unread(&inst, old, enabled),
                expected,
                "{name}"
            );
        }
    }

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

    /// The commit-check half of `persist_and_mirror_unread`: memory is mirrored
    /// only when the write actually mutated the owning row.
    ///
    /// The second call is the profile-move case a reviewer raised on #3530.
    /// `persist_session_update` reports `Ok` for a write whose closure matched
    /// nothing, so mirroring on `is_ok()` alone would mark memory off a
    /// successful no-op against a profile the row no longer lives in, and the
    /// next disk reload would silently drop the notification.
    #[tokio::test]
    #[serial_test::serial]
    async fn persist_and_mirror_unread_mirrors_only_a_committed_mutation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());

        let owning = "acp-unread-owner";
        let mut inst = Instance::new("acp-session", "/tmp/acp");
        inst.view = crate::session::View::Structured;
        inst.source_profile = owning.to_string();
        let id = inst.id.clone();
        seed_profile_store(owning, vec![inst.clone()]);
        // The profile the row is *not* in.
        seed_profile_store("acp-unread-stale", Vec::new());

        let instances = RwLock::new(vec![inst]);
        let lock = tokio::sync::Mutex::new(());

        // Stale profile: write succeeds, matches no row, so nothing is mirrored.
        let landed = persist_and_mirror_unread(
            &instances,
            &lock,
            crate::file_watch::FileWatchService::noop(),
            &id,
            "acp-unread-stale".to_string(),
            None,
        )
        .await;
        assert!(!landed, "a no-op write must not report the mark as landed");
        assert!(
            !instances.read().await[0].unread,
            "memory must not be marked off a write that matched no row"
        );
        assert!(
            !load_profile_row(owning, &id).expect("row").unread,
            "the owning profile's row must be untouched by a stale-profile write"
        );

        // Owning profile: the mark lands on disk first, then in memory.
        let landed = persist_and_mirror_unread(
            &instances,
            &lock,
            crate::file_watch::FileWatchService::noop(),
            &id,
            owning.to_string(),
            None,
        )
        .await;
        assert!(landed);
        assert!(
            load_profile_row(owning, &id).expect("row").unread,
            "the mark must be durable"
        );
        assert!(
            instances.read().await[0].unread,
            "memory must mirror the committed mark"
        );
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
            &instances,
            &state.session_service,
            &locks,
            crate::file_watch::FileWatchService::noop(),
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

    /// #4001: lag recovery projects the whole fold, so a background sub-agent
    /// still running or a newer turn already open keeps the row `Running` even
    /// when the latest lifecycle event is a `Stopped`; resolving Idle there
    /// would mark an unfinished turn unread.
    #[tokio::test]
    #[serial_test::serial]
    async fn recover_structured_unread_after_lag_keeps_running_for_work_past_the_stopped() {
        use crate::acp::Event;
        let prompt = || Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "go".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let stopped = || Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        let cases: [(&str, Vec<Event>); 2] = [
            (
                "live background agent",
                vec![
                    prompt(),
                    Event::BackgroundAgentLaunched {
                        agent_id: "bg-1".into(),
                        tool_call_id: "tc-1".into(),
                        description: "map backend".into(),
                        prompt: "do it".into(),
                        model: "claude-opus-4-8".into(),
                        output_file: "/tmp/bg-1.output".into(),
                        started_at: crate::time::Timestamp::now(),
                        workflow: None,
                    },
                    stopped(),
                ],
            ),
            (
                "newer turn past the stopped",
                vec![
                    prompt(),
                    stopped(),
                    Event::UserDiffCommentsPrompt {
                        intro: "intro".into(),
                        outro: "outro".into(),
                        is_multi_repo: false,
                        comments: Vec::new(),
                        assembled_markdown: "diff".into(),
                    },
                ],
            ),
        ];
        for (name, log) in cases {
            let temp = tempfile::tempdir().expect("tempdir");
            let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::session::set_unread_enabled(true);

            let profile = "acp-unread-lag-live-work";
            let mut live = Instance::new("acp-live", "/tmp/acp");
            live.view = crate::session::View::Structured;
            live.source_profile = profile.to_string();
            live.status = Status::Running;
            let live_id = live.id.clone();
            let rows = vec![live];
            seed_profile_store(profile, rows.clone());

            let state = test_support::build_test_app_state(vec![]);
            for (seq, event) in (1..).zip(&log) {
                state
                    .acp_event_store
                    .record(&live_id, seq, event)
                    .expect("record");
            }

            let instances = RwLock::new(rows);
            let locks = RwLock::new(std::collections::HashMap::new());
            let (status_tx, _rx) = broadcast::channel(16);

            let marked = recover_structured_unread_after_lag(
                &instances,
                &state.session_service,
                &locks,
                crate::file_watch::FileWatchService::noop(),
                &status_tx,
                &state.retry_starting,
                &state.boot_seeds,
            )
            .await;

            assert_eq!(marked, 0, "{name}: live work is not a turn end");
            let guard = instances.read().await;
            let inst = &guard[0];
            assert_eq!(
                inst.status,
                Status::Running,
                "{name}: the Stopped must not resolve Idle under live work"
            );
            assert!(
                !inst.unread,
                "{name}: an unfinished turn must not be marked unread"
            );
        }
    }

    #[tokio::test]
    async fn acp_event_listener_tracks_load_session_capability_updates() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("acp-session", "/tmp/acp");
        inst.source_profile = "listener-capability".into();
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = Some("same-acp-id".to_string());
        let id = inst.id.clone();
        crate::session::Storage::new_unwatched(&inst.source_profile)
            .unwrap()
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let state = test_support::build_test_app_state(vec![inst]);
        test_support::refresh_canonical_metadata_for_test(&state).await;
        let first_generation = state.acp_supervisor.test_insert_worker(&id).await;
        let listener = tokio::spawn(acp_event_listener(state.clone()));

        for _ in 0..500 {
            if state.acp_events_tx.receiver_count() > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(state.acp_events_tx.receiver_count() > 0);

        let send_capability = |seq, capable, worker_generation| {
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    session_id: id.clone(),
                    seq,
                    event: Arc::new(crate::acp::Event::PromptCapabilities {
                        image: false,
                        audio: false,
                        embedded_context: false,
                        load_session: Some(capable),
                        steering: false,
                    }),
                    worker_generation: Some(worker_generation),
                    sidebar_status: None,
                })
                .expect("listener is subscribed");
        };

        send_capability(1, true, first_generation);
        for _ in 0..500 {
            if state
                .instances
                .read()
                .await
                .iter()
                .find(|inst| inst.id == id)
                .is_some_and(|inst| inst.acp_load_session_capable == Some(true))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(
            state
                .instances
                .read()
                .await
                .iter()
                .find(|inst| inst.id == id)
                .is_some_and(|inst| inst.acp_load_session_capable == Some(true)),
            "the active worker capability was not applied"
        );

        state.acp_supervisor.test_remove_worker(&id).await;
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|inst| inst.id == id)
            .expect("instance")
            .acp_load_session_capable = None;
        let second_generation = state.acp_supervisor.test_insert_worker(&id).await;
        assert_ne!(first_generation, second_generation);

        send_capability(2, false, first_generation);
        state
            .acp_events_tx
            .send(AcpBroadcastFrame {
                session_id: id.clone(),
                seq: 3,
                event: Arc::new(crate::acp::Event::AcpSessionAssigned {
                    acp_session_id: "replacement-acp-id".to_string(),
                }),
                worker_generation: None,
                sidebar_status: None,
            })
            .expect("listener is subscribed");
        for _ in 0..500 {
            if state
                .instances
                .read()
                .await
                .iter()
                .find(|inst| inst.id == id)
                .is_some_and(|inst| inst.acp_session_id.as_deref() == Some("replacement-acp-id"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let instance = state
            .instances
            .read()
            .await
            .iter()
            .find(|inst| inst.id == id)
            .cloned()
            .expect("instance");
        assert_eq!(
            instance.acp_session_id.as_deref(),
            Some("replacement-acp-id"),
            "the sentinel event behind the stale frame was not applied"
        );
        assert_eq!(
            instance.acp_load_session_capable, None,
            "a queued event from the replaced worker must be ignored"
        );

        send_capability(4, false, second_generation);
        for _ in 0..500 {
            if state
                .instances
                .read()
                .await
                .iter()
                .find(|inst| inst.id == id)
                .is_some_and(|inst| inst.acp_load_session_capable == Some(false))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(
            state
                .instances
                .read()
                .await
                .iter()
                .find(|inst| inst.id == id)
                .is_some_and(|inst| inst.acp_load_session_capable == Some(false)),
            "the replacement worker capability was not applied"
        );

        listener.abort();
        let _ = listener.await;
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
            for _ in 0..500 {
                if state.acp_events_tx.receiver_count() > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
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
        let listener = tokio::spawn(acp_event_listener(state.clone()));

        // A broadcast only reaches receivers that subscribed before the send,
        // and the spawned listener subscribes as its first act. Wait for that
        // rather than racing it; nothing else in this test subscribes, so the
        // count reaching 1 is precisely "the listener is listening".
        for _ in 0..500 {
            if state.acp_events_tx.receiver_count() > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(
            state.acp_events_tx.receiver_count() > 0,
            "listener never subscribed"
        );

        // The turn ends.
        state
            .acp_events_tx
            .send(AcpBroadcastFrame {
                session_id: id.clone(),
                seq: 1,
                event: Arc::new(stopped),
                worker_generation: None,
                sidebar_status: None,
            })
            .expect("listener is subscribed");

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

    /// The fold runs ahead of the listener, so a burst already folded to its
    /// end must still replay each frame's own transition: Waiting -> Running on
    /// the answer, then Running -> Idle on the stop, which is the edge the
    /// unread mark needs.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_keeps_the_running_to_idle_edge_across_a_folded_burst() {
        use crate::acp::approvals::ApprovalDecision;
        use crate::acp::permissions::build_approval;
        use crate::acp::state::ToolCall;
        use crate::acp::Event;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::set_unread_enabled(true);

        let profile = "acp-listener-burst";
        let mut inst = Instance::new("acp-burst", "/tmp/acp");
        inst.view = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        inst.status = Status::Waiting;
        let id = inst.id.clone();
        seed_profile_store(profile, vec![inst.clone()]);
        let state = test_support::build_test_app_state(vec![inst]);

        let approval = build_approval(
            ToolCall {
                prompt: None,
                id: "t".into(),
                name: "shell".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
            Vec::new(),
        );
        let answered = Event::ApprovalResolved {
            nonce: approval.nonce.clone(),
            decision: ApprovalDecision::Allow,
        };
        let stopped = Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        let log = [
            crate::acp::state::test_support::prompt("go"),
            Event::ApprovalRequested { approval },
            answered.clone(),
            stopped.clone(),
        ];
        for (seq, event) in (1..).zip(&log) {
            state
                .acp_event_store
                .record(&id, seq, event)
                .expect("record");
        }

        let listener = tokio::spawn(acp_event_listener(state.clone()));
        await_subscribed(&state).await;
        // Both frames are queued behind a log that already holds the stop.
        for (seq, event) in [(3, answered), (4, stopped)] {
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    session_id: id.clone(),
                    seq,
                    event: Arc::new(event),
                    worker_generation: None,
                    sidebar_status: None,
                })
                .expect("listener is subscribed");
        }

        let row = await_row(
            &state,
            &id,
            |i| i.unread,
            "the burst's turn end must mark the row unread",
        )
        .await;
        listener.abort();
        let _ = listener.await;
        assert_eq!(row.status, Status::Idle);
        assert!(load_profile_row(profile, &id).is_some_and(|i| i.unread));
    }

    /// A frame far behind the fold keeps its own transition: ApprovalResolved
    /// at N is consumed after the content frames and the stop are already
    /// folded, and must not read a later level. The status rides on the frame,
    /// so it holds even when a finite retention cap has pruned the answer out
    /// of the journal.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_keeps_the_edge_for_a_frame_far_behind_the_fold() {
        use crate::acp::approvals::ApprovalDecision;
        use crate::acp::permissions::build_approval;
        use crate::acp::state::test_support::prompt;
        use crate::acp::state::ToolCall;
        use crate::acp::Event;
        for (retained, content_frames) in [(2000usize, 255usize), (2000, 600), (42, 600)] {
            let temp = tempfile::tempdir().expect("tempdir");
            let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::session::set_unread_enabled(true);

            let profile = "acp-listener-window";
            let mut inst = Instance::new("acp-window", "/tmp/acp");
            inst.view = crate::session::View::Structured;
            inst.source_profile = profile.to_string();
            inst.status = Status::Waiting;
            let id = inst.id.clone();
            seed_profile_store(profile, vec![inst.clone()]);
            let store = Arc::new(
                crate::acp::event_store::EventStore::open(&temp.path().join("acp.db"), retained)
                    .expect("event store"),
            );
            let state = test_support::build_test_app_state_impl_with_event_store(
                vec![inst],
                Vec::new(),
                Vec::new(),
                None,
                Some(store),
                |_| {},
                std::convert::identity,
            );

            let tool_call = ToolCall {
                prompt: None,
                id: "t".into(),
                name: "shell".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            };
            let approval = build_approval(tool_call, Vec::new());
            let answered = Event::ApprovalResolved {
                nonce: approval.nonce.clone(),
                decision: ApprovalDecision::Allow,
            };
            let stopped = Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            };
            // Hydrate, then fold the whole window ahead of the listener: the answer
            // at seq 3, `content_frames` content frames, then the stop.
            let mut log = vec![prompt("go"), Event::ApprovalRequested { approval }];
            log.push(answered.clone());
            log.extend((0..content_frames).map(|i| Event::ToolCallContent {
                tool_call_id: "t".into(),
                content: format!("out {i}"),
            }));
            log.push(stopped.clone());
            for (seq, event) in (1..).zip(&log[..2]) {
                state
                    .acp_event_store
                    .record(&id, seq, event)
                    .expect("record");
            }
            state.session_service.fold_control_state(&id).await;
            // What the sink does: record, fold, and keep the status after each seq.
            let mut folded = Vec::new();
            for (seq, event) in (3..).zip(&log[2..]) {
                state
                    .acp_event_store
                    .record(&id, seq, event)
                    .expect("record");
                folded.push(state.acp_control_cache.apply_if_cached(&id, seq, event));
            }
            let last = log.len() as u64;
            let answered_status = folded[0];
            let stopped_status = *folded.last().expect("folded");
            assert_eq!(answered_status, Some(Status::Running));
            assert_eq!(stopped_status, Some(Status::Idle));

            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            for (seq, event, sidebar_status) in [
                (3, answered, answered_status),
                (last, stopped, stopped_status),
            ] {
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        session_id: id.clone(),
                        seq,
                        event: Arc::new(event),
                        worker_generation: None,
                        sidebar_status,
                    })
                    .expect("listener is subscribed");
            }

            let row = await_row(
                &state,
                &id,
                |i| i.unread,
                "the stop behind the fold must mark the row unread",
            )
            .await;
            listener.abort();
            let _ = listener.await;
            assert_eq!(
                row.status,
                Status::Idle,
                "{content_frames} frames, retention {retained}"
            );
            assert!(load_profile_row(profile, &id).is_some_and(|i| i.unread));
        }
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
        await_subscribed(&state).await;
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
            await_subscribed(&state).await;
            let frame = |seq, event: Event, sidebar_status| AcpBroadcastFrame {
                session_id: id.clone(),
                seq,
                event: Arc::new(event),
                worker_generation: None,
                sidebar_status,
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

    /// #5671: lag recovery applies a fold projection, not a frame, so it checks the newest
    /// status-bearing seq against the Retry watermark: a fold the retired worker wrote, or one
    /// past it only by an unrelated event, leaves `Starting`; a newer status moves it.
    #[tokio::test]
    #[serial_test::serial]
    async fn recover_structured_unread_after_lag_holds_a_retry_starting() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let summary = || crate::acp::Event::ConversationSummary {
            text: "recap".into(),
            summarized_until_seq: 1,
        };
        let stopped = || crate::acp::Event::Stopped {
            reason: "user_stopped".into(),
            initiator: None,
        };
        // (watermark, events after the retired worker's Stopped at seq 1, how many of them the
        // control cache folded before the rest reached the store, status after recovery)
        let cases = [
            (1, vec![], None, Status::Starting),
            (0, vec![], None, Status::Idle),
            (1, vec![summary()], None, Status::Starting),
            (1, vec![summary(), stopped()], None, Status::Idle),
            // The new worker's status landed after the fold's snapshot: not what it projects.
            (1, vec![summary(), stopped()], Some(1), Status::Starting),
            // More events than one scan page, none of them a status.
            (
                1,
                std::iter::repeat_with(summary).take(300).collect(),
                None,
                Status::Starting,
            ),
            // A status past the first scan page.
            (
                1,
                std::iter::repeat_with(summary)
                    .take(300)
                    .chain([stopped()])
                    .collect(),
                None,
                Status::Idle,
            ),
        ];
        for (watermark, later, cached, want) in cases {
            let mut inst = Instance::new("acp-5671-lag", "/tmp/acp");
            inst.view = crate::session::View::Structured;
            inst.status = Status::Error;
            let id = inst.id.clone();
            // The shared test store keeps 100 events a session, fewer than a scan page.
            let store =
                crate::acp::event_store::EventStore::temporary_for_test(1000).expect("event store");
            let state = test_support::build_test_app_state_impl_with_event_store(
                vec![inst],
                Vec::new(),
                Vec::new(),
                None,
                Some(Arc::new(store)),
                |_| {},
                |supervisor| supervisor,
            );
            state
                .acp_event_store
                .record(&id, 1, &stopped())
                .expect("record");
            state.acp_supervisor.hydrate_seqs([(id.clone(), watermark)]);
            RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .expect("an Error row starts")
                .disarm();
            let kinds = format!("{} events, cache folded {cached:?}", later.len());
            for (n, (seq, event)) in (2..).zip(later).enumerate() {
                if cached == Some(n) {
                    state.session_service.fold_control_state(&id).await;
                }
                state
                    .acp_event_store
                    .record(&id, seq, &event)
                    .expect("record");
            }

            recover_structured_unread_after_lag(
                &state.instances,
                &state.session_service,
                &state.instance_locks,
                crate::file_watch::FileWatchService::noop(),
                &state.status_tx,
                &state.retry_starting,
                &state.boot_seeds,
            )
            .await;

            assert_eq!(
                state.instances.read().await[0].status,
                want,
                "watermark {watermark}, then {kinds}"
            );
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
                &state.instances,
                &state.session_service,
                &state.instance_locks,
                crate::file_watch::FileWatchService::noop(),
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

    async fn published_status(state: &Arc<AppState>, id: &str) -> Option<Status> {
        let snapshot = state.runtime.publish(state).await.expect("publishes");
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| Status::from_api_str(&row.status))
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

    /// #5921: a Retry's `Starting` and its rollback each wake the publisher, so the published
    /// snapshot follows at once rather than on the next publish tick.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retry_publishes_starting_and_its_rollback() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let mut inst = stopped_structured_instance();
        inst.status = Status::Error;
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);
        state.runtime.take_publish_request().await;

        let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
            .await
            .expect("an Error row starts");
        assert!(state.runtime.take_publish_request().await, "Starting");
        assert_eq!(published_status(&state, &id).await, Some(Status::Starting));

        drop(guard);
        drained(&state).await;
        assert!(state.runtime.take_publish_request().await, "the rollback");
        assert_eq!(published_status(&state, &id).await, Some(Status::Error));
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

    /// A failed Retry from a resumed stop queues and stores its startup error outside
    /// `instances`, so a slow write, or a write queue full behind it, does not hold up every
    /// reader of the rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn a_resumed_stops_startup_error_is_stored_outside_the_rows_lock() {
        use crate::acp::supervisor::SupervisorError;
        use std::time::{Duration, Instant};
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        for (case, fill_queue) in [("writer-held", false), ("queue-full", true)] {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Idle;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            let (entered_tx, entered) = std::sync::mpsc::sync_channel::<()>(1);
            let (release, held) = std::sync::mpsc::sync_channel::<()>(1);
            state.acp_supervisor.test_run_on_writer(move || {
                entered_tx.send(()).expect("test waits");
                let _ = held.recv_timeout(Duration::from_secs(30));
            });
            entered
                .recv_timeout(Duration::from_secs(10))
                .expect("the writer is held");
            let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::ResumedStop, NO_LAUNCH)
                .await
                .expect("a resumed stop starts");
            if fill_queue {
                state.acp_supervisor.test_fill_write_queue();
            }
            let before = state.acp_supervisor.latest_seq(&id);
            guard.fail(
                "codex",
                &SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn("boom".into())),
            );
            // Allocated: the rollback now queues the error, or waits for its store.
            let deadline = Instant::now() + Duration::from_secs(10);
            while state.acp_supervisor.latest_seq(&id) == before {
                assert!(
                    Instant::now() < deadline,
                    "{case}: the rollback allocates its startup error"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            drop(
                tokio::time::timeout(Duration::from_secs(5), state.instances.read())
                    .await
                    .unwrap_or_else(|_| {
                        panic!("{case}: the rows stay readable while the store is held")
                    }),
            );
            release.send(()).expect("the writer is held");
            drained(&state).await;
            let published = state
                .acp_event_store
                .replay_from(&id, 0)
                .into_iter()
                .filter(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
                .count();
            assert_eq!(published, 1, "{case}");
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

    /// A failed Retry's rollback releases `instances` before it waits on the session's
    /// seq counter, and allocates its startup error under the owner lock only while it still
    /// owns an unsettled row. So a later Retry's watermark, read under that lock, is at or above
    /// the error, or the error is never published.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    #[serial_test::serial]
    async fn a_rolled_back_retry_waits_for_the_counter_outside_the_rows_lock() {
        use crate::acp::supervisor::SupervisorError;
        use retry_test_gate::BlockingGate;
        use std::time::{Duration, Instant};
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let spawn_error =
            || SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn("boom".into()));
        let errors = |state: &Arc<AppState>, id: &str| -> Vec<u64> {
            state
                .acp_event_store
                .replay_from(id, 0)
                .into_iter()
                .filter(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
                .map(|(seq, _)| seq)
                .collect()
        };
        async fn parks(entered: tokio::sync::oneshot::Receiver<()>, what: &str) {
            tokio::time::timeout(Duration::from_secs(10), entered)
                .await
                .unwrap_or_else(|_| panic!("{what}"))
                .expect("gate open");
        }
        for case in [
            "two-retries-full-queue",
            "later-retry-before-allocation",
            "later-retry-during-allocation",
            "settled-before-allocation",
            "stopped-before-allocation",
        ] {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Idle;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.hydrate_seqs([(id.clone(), 5)]);
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            let mut changes = state.status_tx.subscribe();
            let begin = |origin| RetryStartingGuard::begin(&state, &id, origin, NO_LAUNCH);
            let row = || async { state.instances.read().await[0].status };
            let later = match case {
                "two-retries-full-queue" => {
                    let (entered_tx, entered) = std::sync::mpsc::sync_channel::<()>(1);
                    let (release, held) = std::sync::mpsc::sync_channel::<()>(1);
                    state.acp_supervisor.test_run_on_writer(move || {
                        entered_tx.send(()).expect("test waits");
                        let _ = held.recv_timeout(Duration::from_secs(30));
                    });
                    entered
                        .recv_timeout(Duration::from_secs(10))
                        .expect("the writer is held");
                    state.acp_supervisor.test_fill_write_queue();
                    let a = begin(RetryOrigin::ResumedStop)
                        .await
                        .expect("a resumed stop starts");
                    a.fail("codex", &spawn_error());
                    // A allocates, then waits for a slot holding the counter.
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while state.acp_supervisor.latest_seq(&id) == 5 {
                        assert!(Instant::now() < deadline, "{case}: A allocates its error");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    assert!(
                        state.acp_supervisor.test_seq_counter_held(&id),
                        "{case}: A holds the counter"
                    );
                    let (gate, entered) = BlockingGate::arm(&format!("{id}#counter"));
                    let b = begin(RetryOrigin::Error)
                        .await
                        .unwrap_or_else(|| panic!("{case}: B takes over"));
                    b.fail("codex", &spawn_error());
                    parks(entered, "B's rollback reaches the counter").await;
                    drop(
                        tokio::time::timeout(Duration::from_secs(5), state.instances.read())
                            .await
                            .unwrap_or_else(|_| {
                                panic!(
                                    "{case}: the rows stay readable while B waits on the counter"
                                )
                            }),
                    );
                    assert!(
                        state.acp_supervisor.test_seq_counter_held(&id),
                        "{case}: A still holds the counter"
                    );
                    assert_eq!(state.acp_supervisor.latest_seq(&id), 6, "{case}");
                    gate.release();
                    release.send(()).expect("the writer is held");
                    drained(&state).await;
                    None
                }
                "later-retry-before-allocation" | "settled-before-allocation" => {
                    let (gate, entered) = BlockingGate::arm(&format!("{id}#claim"));
                    begin(RetryOrigin::ResumedStop)
                        .await
                        .expect("a resumed stop starts")
                        .fail("codex", &spawn_error());
                    parks(entered, "B's rollback holds the counter").await;
                    let later = if case == "later-retry-before-allocation" {
                        Some(
                            begin(RetryOrigin::Error)
                                .await
                                .unwrap_or_else(|| panic!("{case}: C takes over")),
                        )
                    } else {
                        // Assignment alone does not report a status. A completed turn settles the retry.
                        state
                            .acp_events_tx
                            .send(AcpBroadcastFrame {
                                session_id: id.clone(),
                                seq: 100,
                                event: Arc::new(crate::acp::Event::Stopped {
                                    reason: "prompt_complete".into(),
                                    initiator: None,
                                }),
                                worker_generation: None,
                                sidebar_status: Some(Status::Idle),
                            })
                            .expect("listener is subscribed");
                        loop {
                            let change =
                                tokio::time::timeout(Duration::from_secs(10), changes.recv())
                                    .await
                                    .expect("the frame settles the row")
                                    .expect("status channel open");
                            if change.new == Status::Idle {
                                break;
                            }
                        }
                        // The listener sends the change before it forgets the owner, both under the
                        // rows' write lock, so a read lock waits for the forget.
                        let rows = state.instances.read().await;
                        assert!(
                            !state.retry_starting.lock().unwrap().contains_key(&id),
                            "{case}: the settle forgets the owner"
                        );
                        drop(rows);
                        None
                    };
                    gate.release();
                    drained(&state).await;
                    later
                }
                "stopped-before-allocation" => {
                    let (gate, entered) = BlockingGate::arm(&format!("{id}#claim"));
                    begin(RetryOrigin::ResumedStop)
                        .await
                        .expect("a resumed stop starts")
                        .fail("codex", &spawn_error());
                    parks(entered, "B's failed attempt waits to publish its error").await;
                    // A user Stop commits Stopped as the store does, through adoption, while the
                    // failed attempt still holds its claim.
                    let mut rows = state.instances.read().await.clone();
                    rows[0].status = Status::Stopped;
                    let profile = rows[0].source_profile.clone();
                    state.canonical_metadata.write().await.profiles =
                        vec![crate::daemon::ProfileSnapshot {
                            name: profile.clone(),
                            description: None,
                            groups: Vec::new(),
                            projects: Vec::new(),
                        }];
                    {
                        let reload = state.session_service.disk_reload_guard().await;
                        let publication = state.publication.write().await;
                        crate::server::reload::adopt_committed_profiles(
                            &state,
                            [(profile.as_str(), rows, Vec::new())],
                            |committed| {
                                (committed == id.as_str())
                                    .then_some(crate::server::reload::StatusCommit::Lifecycle)
                            },
                            &reload,
                            &publication,
                        )
                        .await
                        .expect("the stop commits");
                    }
                    gate.release();
                    drained(&state).await;
                    None
                }
                "later-retry-during-allocation" => {
                    let (gate, entered) = BlockingGate::arm(&format!("{id}#allocate"));
                    begin(RetryOrigin::ResumedStop)
                        .await
                        .expect("a resumed stop starts")
                        .fail("codex", &spawn_error());
                    parks(entered, "B's rollback holds the owner lock").await;
                    let c = tokio::spawn({
                        let (state, id) = (state.clone(), id.clone());
                        async move {
                            RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                                .await
                        }
                    });
                    // C holds `instances` and waits for the owner lock, or has begun if B let it go.
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while state.instances.try_read().is_ok() && !c.is_finished() {
                        assert!(Instant::now() < deadline, "{case}: C begins");
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    gate.release();
                    let later = tokio::time::timeout(Duration::from_secs(10), c)
                        .await
                        .expect("C begins")
                        .expect("C's task")
                        .unwrap_or_else(|| panic!("{case}: C takes over"));
                    drained(&state).await;
                    Some(later)
                }
                _ => unreachable!(),
            };
            // Every error frame reaches the listener before the sentinel's.
            let mut sentinel = stopped_structured_instance();
            sentinel.status = Status::Idle;
            let sentinel_id = sentinel.id.clone();
            state.instances.write().await.push(sentinel);
            state
                .acp_supervisor
                .publish_startup_error(&sentinel_id, "sentinel".into());
            loop {
                let change = tokio::time::timeout(Duration::from_secs(10), changes.recv())
                    .await
                    .expect("the sentinel's error lands")
                    .expect("status channel open");
                if change.instance_id == sentinel_id {
                    break;
                }
            }
            let got = (errors(&state, &id), row().await);
            let want = match case {
                "two-retries-full-queue" => (vec![6, 7], Status::Error),
                "later-retry-before-allocation" => (vec![], Status::Starting),
                "later-retry-during-allocation" => (vec![6], Status::Starting),
                // A Stop that won before the error was allocated cancels the launch: no error.
                "stopped-before-allocation" => (vec![], Status::Stopped),
                _ => (vec![], Status::Idle),
            };
            if case == "later-retry-during-allocation" {
                let rows = state.instances.read().await;
                assert!(
                    retired_before_retry(&state.retry_starting, &rows[0], 6, None),
                    "{case}: C's watermark is at or above B's error"
                );
            }
            assert_eq!(got, want, "{case}");
            if let Some(later) = later {
                later.disarm();
            }
            listener.abort();
            let _ = listener.await;
        }
    }

    /// Only a resumed stop arms before its preparation, and never over a `Starting` an earlier
    /// attempt may still be launching: only the launch admission proves that one gone.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_preparing_retry_arms_only_a_resumed_stop_it_owns() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        for (case, status, origin, earlier, arms) in [
            (
                "resumed-stop",
                Status::Idle,
                RetryOrigin::ResumedStop,
                false,
                true,
            ),
            (
                "error-origin",
                Status::Error,
                RetryOrigin::Error,
                false,
                false,
            ),
            (
                "starting-row-no-prepare",
                Status::Idle,
                RetryOrigin::ResumedStop,
                true,
                false,
            ),
        ] {
            let mut inst = stopped_structured_instance();
            inst.status = status;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            let _earlier = if earlier {
                Some(
                    RetryStartingGuard::begin(&state, &id, origin, NO_LAUNCH)
                        .await
                        .expect("an earlier attempt starts"),
                )
            } else {
                None
            };
            let prepared = RetryStartingGuard::prepare(&state, &id, origin).await;
            assert_eq!(prepared.is_some(), arms, "{case}");
            if let Some(prepared) = prepared {
                prepared.disarm();
            }
        }
    }

    /// A Retry that takes over a failed resumed stop's `Starting` keeps that origin, though its
    /// handler read the `Starting` row as an `Error` one.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_takeover_keeps_the_resumed_stops_origin() {
        use crate::acp::supervisor::SupervisorError;
        use retry_test_gate::RevertGate;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let spawn_error =
            || SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn("boom".into()));
        for (case, fails, want) in [
            ("takeover-cancelled", false, (0, Status::Idle)),
            ("takeover-failed", true, (1, Status::Starting)),
        ] {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Idle;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            let (gate, parked) = RevertGate::arm(&id);
            let earlier =
                RetryStartingGuard::begin(&state, &id, RetryOrigin::ResumedStop, NO_LAUNCH)
                    .await
                    .expect("a resumed stop starts");
            earlier.fail("codex", &spawn_error());
            tokio::time::timeout(std::time::Duration::from_secs(10), parked)
                .await
                .expect("the earlier rollback parks")
                .expect("gate open");
            let later = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .unwrap_or_else(|| panic!("{case}: the later attempt takes over"));
            gate.release();
            if fails {
                later.fail("codex", &spawn_error());
            } else {
                drop(later);
            }
            drained(&state).await;
            let published = state
                .acp_event_store
                .replay_from(&id, 0)
                .into_iter()
                .filter(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
                .count();
            assert_eq!(
                (published, state.instances.read().await[0].status),
                want,
                "{case}"
            );
        }
    }

    /// #5921: a Retry admitted while an earlier attempt's rollback is still to run owns the row.
    /// The earlier rollback, whether its guard drops after the new attempt began or it was
    /// already parked when it did, leaves the row `Starting` until the new launch settles.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_later_retry_owns_the_row() {
        use crate::acp::Event;
        use retry_test_gate::RevertGate;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        // (the later attempt begins before the earlier guard drops, the new worker's frame
        // settles it rather than its own failure)
        for (begins_first, launched) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let case = format!("begins_first={begins_first} launched={launched}");
            let mut inst = stopped_structured_instance();
            inst.status = Status::Error;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.hydrate_seqs([(id.clone(), 5)]);
            let mut changes = state.status_tx.subscribe();
            let (gate, parked) = RevertGate::arm(&id);
            let earlier = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .expect("an Error row starts");
            let later = if begins_first {
                let later =
                    RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH).await;
                drop(earlier);
                later
            } else {
                drop(earlier);
                tokio::time::timeout(std::time::Duration::from_secs(10), parked)
                    .await
                    .expect("the earlier rollback parks")
                    .expect("gate open");
                RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH).await
            };
            let later = later.unwrap_or_else(|| panic!("{case}: the later attempt owns the row"));
            gate.release();
            drained(&state).await;
            assert_eq!(
                state.instances.read().await[0].status,
                Status::Starting,
                "{case}"
            );
            assert_eq!(
                published_status(&state, &id).await,
                Some(Status::Starting),
                "{case}"
            );
            let started = changes.try_recv().map(|c| (c.old, c.new));
            assert_eq!(
                started.ok(),
                Some((Status::Error, Status::Starting)),
                "{case}"
            );
            assert!(changes.try_recv().is_err(), "{case}: no other change yet");

            let settled = if launched {
                later.disarm();
                let listener = tokio::spawn(acp_event_listener(state.clone()));
                await_subscribed(&state).await;
                let turn_end = Event::Stopped {
                    reason: "end_turn".into(),
                    initiator: None,
                };
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        session_id: id.clone(),
                        seq: 6,
                        event: Arc::new(turn_end),
                        worker_generation: None,
                        sidebar_status: Some(Status::Idle),
                    })
                    .expect("listener is subscribed");
                let change =
                    tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
                        .await
                        .expect("the new worker's frame moves the row")
                        .expect("status channel open");
                listener.abort();
                let _ = listener.await;
                (change.old, change.new)
            } else {
                // Back to what the row was before either attempt.
                drop(later);
                drained(&state).await;
                let change = changes.try_recv().expect("the rollback's change");
                (change.old, change.new)
            };
            let want = if launched {
                Status::Idle
            } else {
                Status::Error
            };
            assert_eq!(settled, (Status::Starting, want), "{case}");
            assert_eq!(state.instances.read().await[0].status, want, "{case}");
            assert!(changes.try_recv().is_err(), "{case}: one settling change");
            // A failed launch leaves its rolled-back owner for the new worker's startup error.
            let owners = state.retry_starting.lock().unwrap();
            assert_eq!(
                owners.get(&id).map(RetryAttempt::is_rolled_back),
                (!launched).then_some(true),
                "{case}"
            );
        }
    }

    /// #5921: a Retry whose new worker fails to start pushes that failure exactly once, whether
    /// its startup error or its rollback lands first, and even
    /// when the startup error reaches the listener twice. Every cell runs before the one
    /// assertion, so each shows on its own.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_retry_startup_error_notifies_whichever_order() {
        use crate::acp::Event;
        use retry_test_gate::RevertGate;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        // The status the fold projects for each frame, as a warm cache attaches it.
        let frame = |id: &str, seq, event: Event| AcpBroadcastFrame {
            session_id: id.to_string(),
            seq,
            sidebar_status: Some(match event {
                Event::IncompatibleAgent { .. } => Status::Error,
                _ => Status::Idle,
            }),
            event: Arc::new(event),
            worker_generation: None,
        };
        // A heal the listener applies in turn, so once its change arrives every earlier frame
        // has been handled.
        let heal = || Event::RateLimitAutoResumed {
            resets_at: crate::time::Timestamp::now(),
            manual: true,
        };
        let mut mismatches = Vec::new();
        // An incompatible agent publishes its own Error before the startup error.
        let incompatible = || Event::IncompatibleAgent {
            detail: crate::acp::state::StartupErrorDetail::MissingAgentInfo {
                expected_package: "pkg".into(),
                install_command: "install".into(),
                auto_install: false,
            },
        };
        for (rollback_first, prelude) in [(true, false), (false, false), (true, true)] {
            let case = format!("rollback_first={rollback_first} prelude={prelude}");
            let mut inst = stopped_structured_instance();
            inst.status = Status::Error;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.hydrate_seqs([(id.clone(), 5)]);
            let mut changes = state.status_tx.subscribe();
            let (gate, parked) = RevertGate::arm(&id);
            let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .expect("the row starts");
            drop(guard);
            let send = |seq, event| {
                state
                    .acp_events_tx
                    .send(frame(&id, seq, event))
                    .expect("listener is subscribed");
            };
            let listener = if rollback_first {
                gate.release();
                drained(&state).await;
                let listener = tokio::spawn(acp_event_listener(state.clone()));
                await_subscribed(&state).await;
                if prelude {
                    send(6, incompatible());
                } else {
                    send(6, Event::startup_error("spawn failed"));
                }
                send(7, Event::startup_error("spawn failed"));
                listener
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(10), parked)
                    .await
                    .expect("the rollback parks")
                    .expect("gate open");
                let listener = tokio::spawn(acp_event_listener(state.clone()));
                await_subscribed(&state).await;
                send(6, Event::startup_error("spawn failed"));
                await_row(
                    &state,
                    &id,
                    |inst| inst.status == Status::Error,
                    "the startup error lands first",
                )
                .await;
                gate.release();
                drained(&state).await;
                send(7, Event::startup_error("spawn failed"));
                listener
            };
            send(8, heal());
            let mut seen = Vec::new();
            loop {
                let change =
                    tokio::time::timeout(std::time::Duration::from_secs(10), changes.recv())
                        .await
                        .expect("the heal's change arrives")
                        .expect("status channel open");
                if change.new == Status::Idle {
                    break;
                }
                seen.push(change);
            }
            listener.abort();
            let _ = listener.await;
            let got = (
                seen.last().map(|change| change.new),
                crate::server::push::errors_pushed(seen.iter().cloned()),
                state.retry_starting.lock().unwrap().contains_key(&id),
            );
            if got != (Some(Status::Error), 1, false) {
                let steps: Vec<_> = seen
                    .iter()
                    .map(|c| (c.old, c.new, c.restores_prior))
                    .collect();
                mismatches.push(format!(
                    "{case}: (last status, errored pushes, owner left) {got:?}, changes {steps:?}"
                ));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    /// #5671: a guard dropped after its runtime is gone (Daemon shutdown) must not panic.
    #[test]
    fn retry_starting_guard_drops_quietly_outside_a_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (state, guard) = runtime.block_on(async {
            let mut inst = stopped_structured_instance();
            inst.status = Status::Error;
            let id = inst.id.clone();
            let state = test_support::build_test_app_state(vec![inst]);
            let guard = RetryStartingGuard::begin(&state, &id, RetryOrigin::Error, NO_LAUNCH)
                .await
                .expect("starts");
            (state, guard)
        });
        drop(runtime);
        drop(guard);
        assert_eq!(state.retry_starting.lock().unwrap().len(), 1);
    }

    /// #4001: after a daemon restart the control cache is cold. A reattached
    /// worker's first live frame is either its sub-agent's completion with the
    /// main turn still open, or the main turn's `Stopped` with the sub-agent
    /// still running. Projecting a cold fold would resolve Idle and mark the
    /// still-open work unread, so the listener hydrates the whole log first
    /// and the row stays Running.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_rebuilds_a_frame_published_to_a_cold_cache() {
        use crate::acp::Event;
        let completed = Event::BackgroundAgentCompleted {
            agent_id: "bg-1".into(),
            status: crate::acp::state::BackgroundAgentStatus::Completed,
            tools: Vec::new(),
            result: Some("done".into()),
            warning: None,
            ended_at: crate::time::Timestamp::now(),
        };
        let stopped = Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        let cases: [(&str, Event); 2] = [
            ("mid-turn completion", completed),
            ("stopped with an outstanding agent", stopped),
        ];
        for (name, live_frame) in cases {
            let temp = tempfile::tempdir().expect("tempdir");
            let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::session::set_unread_enabled(true);

            let profile = "acp-listener-cold";
            let mut inst = Instance::new("acp-cold", "/tmp/acp");
            inst.view = crate::session::View::Structured;
            inst.source_profile = profile.to_string();
            // Seeded Idle, so the poll below must observe the listener drive
            // Idle -> Running; a Running seed would pass without the fix.
            inst.status = Status::Idle;
            let id = inst.id.clone();
            seed_profile_store(profile, vec![inst.clone()]);

            let state = test_support::build_test_app_state(vec![inst]);

            // The pre-restart log, persisted but never folded into this cold cache.
            let log = [
                Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    text: "spawn and go".into(),
                    attachments: Vec::new(),
                    prompt_id: None,
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
                Event::BackgroundAgentLaunched {
                    agent_id: "bg-1".into(),
                    tool_call_id: "tc-1".into(),
                    description: "map backend".into(),
                    prompt: "do it".into(),
                    model: "claude-opus-4-8".into(),
                    output_file: "/tmp/bg-1.output".into(),
                    started_at: crate::time::Timestamp::now(),
                    workflow: None,
                },
                live_frame.clone(),
            ];
            for (seq, event) in (1..).zip(&log) {
                state
                    .acp_event_store
                    .record(&id, seq, event)
                    .expect("record");
            }
            assert!(
                !state.acp_control_cache.is_hydrated(&id),
                "{name}: precondition: a fresh process starts with a cold cache"
            );

            let listener = tokio::spawn(acp_event_listener(state.clone()));
            // A broadcast only reaches receivers that subscribed before the send,
            // and the spawned listener subscribes as its first act. Wait for that
            // rather than racing it; nothing else in this test subscribes, so the
            // count reaching 1 is precisely "the listener is listening".
            for _ in 0..500 {
                if state.acp_events_tx.receiver_count() > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            assert!(
                state.acp_events_tx.receiver_count() > 0,
                "listener never subscribed"
            );
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    session_id: id.clone(),
                    seq: 3,
                    event: Arc::new(live_frame),
                    worker_generation: None,
                    sidebar_status: None,
                })
                .expect("listener is subscribed");

            // Status is the discriminating signal: `should_mark_acp_unread` only
            // marks off an old Running, so unread cannot flip from the Idle seed.
            let mut resolved = false;
            for _ in 0..500 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                let instances = state.instances.read().await;
                if instances
                    .iter()
                    .any(|i| i.id == id && i.status == Status::Running)
                {
                    resolved = true;
                    break;
                }
            }
            listener.abort();

            assert!(
                resolved,
                "{name}: live work must not drop to Idle off a cold-cache miss"
            );
            assert!(
                !state.instances.read().await[0].unread,
                "{name}: a resolved live turn must not be unread"
            );
            assert!(state.acp_control_cache.is_hydrated(&id), "{name}");
            assert_eq!(
                state.acp_control_cache.sidebar_status(&id),
                Some(Status::Running),
                "{name}"
            );
        }
    }

    #[test]
    fn acp_session_assigned_preserves_dormancy_on_first_and_same_id() {
        for previous in [None, Some("sid-1")] {
            let mut inst = Instance::new("seed", "/tmp/seed");
            inst.view = crate::session::View::Structured;
            inst.acp_session_id = previous.map(str::to_owned);
            let dormant = crate::time::Timestamp::now();
            inst.idle_dormant_since = Some(dormant);
            let persist = apply_acp_session_change(
                &mut inst,
                "seed",
                Some(&AcpSessionChange::Assigned("sid-1".to_string())),
                false,
                true,
            );
            assert_eq!(inst.idle_dormant_since, Some(dormant));
            assert_eq!(inst.acp_session_id.as_deref(), Some("sid-1"));
            assert_eq!(persist.is_some(), previous.is_none());
        }
    }

    // A structured fork mints a brand-new child id on its first session/fork,
    // so the assigned id differs from the (None) acp_session_id and we take the
    // new-assignment path. That path must consume the one-shot fork_pending seed
    // and persist, so a restart resumes the child via session/load rather than
    // re-forking the parent.
    #[test]
    fn assigning_forked_id_clears_fork_pending_and_persists() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = None;
        inst.fork_pending = Some("parent-acp-id".into());
        inst.import_pending = Some(true);

        let profile = apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Assigned("forked-child-id".into())),
            true,
            true,
        );

        assert_eq!(inst.acp_session_id.as_deref(), Some("forked-child-id"));
        assert_eq!(
            inst.fork_pending, None,
            "fork_pending cleared once the forked id is assigned"
        );
        assert_eq!(
            inst.import_pending, None,
            "import_pending consumed alongside fork_pending so a restart does not re-seed the transcript into the forked store"
        );
        assert!(
            profile.is_some(),
            "must persist so the forked id survives restart"
        );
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

    // A SessionContextReset that finds a structured fork still pending clears the
    // one-shot fork marker (and its paired import marker) with the conversation it
    // seeded. A refused session/fork emits no reset (the spawn fails and keeps the
    // seed); the reset carries no new id, so acp_session_id is cleared too.
    #[test]
    fn reset_clears_fork_pending_and_import_pending() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = Some("stale-parent-id".into());
        inst.fork_pending = Some("parent-acp-id".into());
        inst.import_pending = Some(true);

        let profile = apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Reset("context reset".into())),
            false,
            true,
        );

        assert_eq!(inst.acp_session_id, None, "reset clears the stored id");
        assert_eq!(
            inst.fork_pending, None,
            "a failed fork's one-shot marker must clear so it is not retried"
        );
        assert_eq!(
            inst.import_pending, None,
            "import_pending is consumed alongside fork_pending on reset"
        );
        assert!(profile.is_some(), "the reset must persist");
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

    #[test]
    fn acp_session_assigned_same_id_no_marker_is_noop() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.acp_session_id = Some("sid-1".to_string());
        inst.idle_dormant_since = None;
        // Same id, nothing stale to clear: must stay a no-op (no rewrite).
        let persist = apply_acp_session_change(
            &mut inst,
            "seed",
            Some(&AcpSessionChange::Assigned("sid-1".to_string())),
            false,
            true,
        );
        assert!(
            persist.is_none(),
            "unchanged id with no stale marker is a no-op"
        );
    }

    // #3080: a user /clear emits Event::SessionCleared. Before the fix this
    // derived no session change, so the stale ACP id survived on disk and the
    // next worker restart replayed the pre-clear conversation via session/load.
    // It must now derive a Cleared change so the stored id is dropped.
    #[test]
    fn session_cleared_derives_cleared_change() {
        assert_eq!(
            derive_acp_session_change(&crate::acp::Event::SessionCleared),
            Some(AcpSessionChange::Cleared),
            "a /clear must invalidate the persisted ACP resume id"
        );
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

    #[test]
    fn derive_acp_session_change_extracts_assigned_id() {
        use crate::acp::Event;
        let ev = Event::AcpSessionAssigned {
            acp_session_id: "uuid-1234".into(),
        };
        assert_eq!(
            derive_acp_session_change(&ev),
            Some(AcpSessionChange::Assigned("uuid-1234".into()))
        );
    }

    #[test]
    fn derive_acp_session_change_extracts_reset_reason() {
        use crate::acp::Event;
        let ev = Event::SessionContextReset {
            reason: "session/load failed: bad id".into(),
        };
        assert_eq!(
            derive_acp_session_change(&ev),
            Some(AcpSessionChange::Reset(
                "session/load failed: bad id".into()
            ))
        );
    }

    #[test]
    fn derive_acp_session_change_ignores_unrelated_events() {
        use crate::acp::Event;
        assert_eq!(
            derive_acp_session_change(&Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None
            }),
            None
        );
        assert_eq!(
            derive_acp_session_change(&Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            }),
            None
        );
        assert_eq!(derive_acp_session_change(&Event::ThinkingStarted), None);
    }

    #[test]
    fn status_policy_classifies_the_events_that_move_the_sidebar() {
        use crate::acp::approvals::{ApprovalDecision, Nonce};
        use crate::acp::state::test_support::{chunk, prompt, stopped};
        use crate::acp::state::BackgroundAgentStatus;
        use crate::acp::Event;
        use StatusPolicy::{Authoritative, Background, Heal};
        let completed = Event::BackgroundAgentCompleted {
            agent_id: "bg-1".into(),
            status: BackgroundAgentStatus::Completed,
            tools: Vec::new(),
            result: None,
            warning: None,
            ended_at: crate::time::Timestamp::now(),
        };
        let progress = |status| Event::BackgroundAgentProgress {
            agent_id: "bg-1".into(),
            status,
            tool_count: 0,
            tools: Vec::new(),
            last_tool: None,
            last_text: None,
            at: crate::time::Timestamp::now(),
        };
        let cases = [
            (prompt("hi"), Some(Authoritative)),
            (chunk("x"), Some(Authoritative)),
            (Event::ThinkingStarted, Some(Authoritative)),
            (stopped("prompt_complete"), Some(Authoritative)),
            (stopped("prompt_failed"), Some(Authoritative)),
            (
                Event::PromptRuntimeError {
                    message: "request failed".into(),
                    evidence: None,
                },
                Some(Authoritative),
            ),
            (Event::startup_error("boom"), Some(Authoritative)),
            (
                Event::ApprovalResolved {
                    nonce: Nonce("x".into()),
                    decision: ApprovalDecision::Allow,
                },
                Some(Authoritative),
            ),
            (completed, Some(Background)),
            (
                Event::BackgroundTaskFinished {
                    task_id: "t".into(),
                    status: None,
                    exit_code: None,
                    ended_at: None,
                },
                Some(Background),
            ),
            (progress(BackgroundAgentStatus::Running), Some(Background)),
            (progress(BackgroundAgentStatus::Completed), None),
            (
                Event::SubagentUpdated {
                    subagent: crate::acp::state::SubagentRecord {
                        session_id: "child".into(),
                        parent_session_id: "root".into(),
                        parent_tool_call_id: None,
                        title: None,
                        description: None,
                        state: crate::acp::state::SubagentState::Idle,
                        stop_reason: Some("end_turn".into()),
                        error: None,
                        cancel_capable: false,
                        model: None,
                        background: true,
                        runs: 0,
                    },
                    at: crate::time::Timestamp::now(),
                },
                Some(Background),
            ),
            (
                Event::AcpSessionAssigned {
                    acp_session_id: "a".into(),
                },
                None,
            ),
            (
                Event::RateLimitAutoResumed {
                    resets_at: crate::time::Timestamp::now(),
                    manual: false,
                },
                Some(Heal),
            ),
            (Event::ThinkingEnded, None),
        ];
        for (event, want) in cases {
            assert_eq!(status_policy(&event), want, "{event:?}");
        }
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

    /// A redundant intent that resolves to the row's current status is a no-op for `status`
    /// itself, but must still release a stale pending mark rather than being silently skipped
    /// by the same early return.
    #[test]
    fn a_noop_transition_still_clears_a_pending_plugin_revival() {
        let mut inst = Instance::new("s", "/tmp/s");
        inst.view = crate::session::View::Structured;
        inst.status = Status::Running;
        inst.plugin_revival_pending = true;

        apply(&mut inst, StatusPolicy::Authoritative, Status::Running);

        assert_eq!(inst.status, Status::Running);
        assert!(
            !inst.plugin_revival_pending,
            "a no-op transition to an already-counted status must still release a stale mark"
        );
    }

    #[test]
    fn relayed_intent_stamp_wipes_concurrent_archive() {
        // Full #3465 residual chain on structured rows.
        let user_touch = crate::time::Timestamp::now() - crate::time::Duration::seconds(60);

        let mut daemon_row = stopped_structured_instance();
        daemon_row.status = Status::Idle;
        daemon_row.last_accessed_at = Some(user_touch);
        apply(
            &mut daemon_row,
            StatusPolicy::Authoritative,
            Status::Running,
        );

        let mut disk = stopped_structured_instance();
        disk.status = Status::Idle;
        disk.last_accessed_at = Some(user_touch);
        let pre = disk.clone();

        disk.merge_from_tui(&daemon_row);

        let mut post = pre.clone();
        post.archive();
        disk.merge_user_action_diff(&pre, &post);

        assert!(
            disk.archived_at.is_some(),
            "relayed intent stamp must not wipe a concurrent archive (#3465)"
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

    /// A busy row's runner may reattach and stream at once, so boot folds it
    /// before returning, from a checkpoint at its head without reading the log.
    /// A quiet row stays cold: deferred with no checkpoint, seeded from one.
    #[tokio::test]
    async fn boot_folds_busy_rows_inline_and_defers_quiet_ones() {
        use crate::acp::state::test_support::{prompt, stopped};
        let statuses = [
            Status::Running,
            Status::Waiting,
            Status::Error,
            Status::Idle,
            Status::Stopped,
        ];
        for checkpointed in [false, true] {
            let instances = statuses
                .iter()
                .map(|status| {
                    let mut inst = stopped_structured_instance();
                    inst.status = *status;
                    inst
                })
                .collect();
            let state = test_support::build_test_app_state(instances);
            let ids: Vec<(String, String)> = state
                .instances
                .read()
                .await
                .iter()
                .map(|i| (i.id.clone(), i.tool.clone()))
                .collect();
            let store = &state.acp_event_store;
            for (id, tool) in &ids {
                store.record(id, 1, &prompt("go")).unwrap();
                store.record(id, 2, &stopped("end_turn")).unwrap();
                if checkpointed {
                    let agent = crate::acp::state::AgentName(tool.clone());
                    let gate = crate::acp::control_cache::CheckpointGate::default();
                    crate::acp::control_cache::hydrate(store, id, agent, None, None, &gate);
                }
            }
            let before = store.rows_read();
            seed_acp_statuses(state.clone()).await.abort();
            if checkpointed {
                assert_eq!(store.rows_read() - before, 0, "no event row is read");
            }
            for (status, (id, _)) in statuses.iter().zip(&ids) {
                let busy = matches!(status, Status::Running | Status::Waiting | Status::Error);
                let case = format!("{status:?}, checkpointed {checkpointed}");
                assert_eq!(state.acp_control_cache.is_hydrated(id), busy, "{case}");
                assert_eq!(
                    boot_seed_head(&state.boot_seeds, id),
                    (!busy && !checkpointed).then_some(2),
                    "{case}"
                );
            }
            assert_eq!(state.instances.read().await[0].status, Status::Idle);
        }
    }

    #[tokio::test]
    async fn a_deferred_boot_fold_leaves_a_checkpoint_for_the_next_boot() {
        use crate::acp::state::test_support::{prompt, stopped};
        let inst = stopped_structured_instance();
        let id = inst.id.clone();
        let state = test_support::build_test_app_state(vec![inst]);
        let store = &state.acp_event_store;
        for (seq, event) in [prompt("go"), stopped("end_turn"), prompt("again")]
            .into_iter()
            .enumerate()
        {
            store.record(&id, seq as u64 + 1, &event).unwrap();
        }
        seed_acp_statuses(state.clone()).await.await.unwrap();
        assert_eq!(state.instances.read().await[0].status, Status::Running);

        state.acp_control_cache.forget(&id);
        let before = store.rows_read();
        seed_acp_statuses(state.clone()).await.await.unwrap();
        assert_eq!(store.rows_read() - before, 0);
        assert!(
            state.acp_control_cache.is_hydrated(&id),
            "the row is now Running, so it folds from the checkpoint"
        );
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

    /// A reattached in-flight turn reseeds from the current fold after the boot
    /// seed, which then cannot put back the boot head's Running.
    #[tokio::test]
    async fn an_in_flight_reattach_seeds_the_boot_status_first() {
        use crate::acp::state::test_support::stopped;
        let (state, id) = deferred_seed_fixture(Status::Idle);
        seed_acp_statuses(state.clone()).await.abort();
        publish_live(&state, &id, 2, stopped("end_turn"));
        crate::server::acp_reconciler::seed_in_flight_status(&state, &id).await;
        seed_deferred_statuses(state.clone(), vec![id]).await;
        assert_eq!(state.instances.read().await[0].status, Status::Idle);
    }

    /// Record an event and fold it as the sink does, returning the frame it
    /// would broadcast.
    fn publish_live(state: &AppState, id: &str, seq: u64, event: Event) -> AcpBroadcastFrame {
        state.acp_event_store.record(id, seq, &event).unwrap();
        AcpBroadcastFrame {
            session_id: id.to_string(),
            seq,
            sidebar_status: state.acp_control_cache.apply_if_cached(id, seq, &event),
            event: Arc::new(event),
            worker_generation: None,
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

    /// A turn the old daemon left open ends live before the deferred fold runs.
    /// Whichever of the seed task, the listener's frame, or its lag recovery
    /// seeds first writes the boot-time Running, so the listener's Stopped
    /// takes the Running to Idle edge and marks the row unread.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_deferred_seed_keeps_the_unread_edge_of_a_turn_end_after_boot() {
        use crate::acp::state::test_support::{chunk, stopped};
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum First {
            Task,
            Frame,
            Lag,
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::set_unread_enabled(true);
        for (boot_status, first) in [
            (Status::Idle, First::Task),
            (Status::Idle, First::Frame),
            (Status::Idle, First::Lag),
        ] {
            let (state, id) = deferred_seed_fixture(boot_status);
            seed_profile_store("acp-deferred-seed", state.instances.read().await.clone());
            // Current-thread runtime: the seed task cannot run before the next await.
            let task = seed_acp_statuses(state.clone()).await;
            let frame = publish_live(&state, &id, 2, stopped("end_turn"));
            if first == First::Task {
                task.await.unwrap();
                assert_eq!(
                    state.instances.read().await[0].status,
                    Status::Running,
                    "{boot_status:?}"
                );
            } else {
                task.abort();
            }
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            state.acp_events_tx.send(frame).unwrap();
            if first == First::Lag {
                // Overflow the channel with another session's output so the
                // Stopped frame is dropped.
                for seq in 1..=8 {
                    let frame = publish_live(&state, "other", seq, chunk("..."));
                    state.acp_events_tx.send(frame).unwrap();
                }
            }
            let row = await_row(&state, &id, |i| i.unread, "the turn end marks unread").await;
            listener.abort();
            let _ = listener.await;
            assert_eq!(row.status, Status::Idle, "{first:?}");
            assert!(lock_boot_seeds(&state.boot_seeds).is_empty(), "{first:?}");
            if first == First::Frame {
                // The seed ran once: a second would put back the boot-head Running.
                seed_deferred_statuses(state.clone(), vec![id.clone()]).await;
                assert_eq!(state.instances.read().await[0].status, Status::Idle);
            }
        }
    }

    /// A quiet row whose log left a turn open is lifted even after live frames
    /// without a status advance the log.
    #[tokio::test]
    async fn a_deferred_seed_lifts_a_quiet_row_whose_log_left_a_turn_open() {
        let (state, id) = deferred_seed_fixture(Status::Idle);
        let task = seed_acp_statuses(state.clone()).await;
        let capabilities = Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: Some(true),
            steering: false,
        };
        assert!(status_policy(&capabilities).is_none());
        publish_live(&state, &id, 2, capabilities);
        task.await.unwrap();
        assert_eq!(state.instances.read().await[0].status, Status::Running);
    }

    /// A deferred seed corrects a status persisted before the restart. The
    /// dashboard sees it, but no notifier treats it as a live move.
    #[tokio::test]
    async fn a_deferred_seed_reaches_the_dashboard_but_notifies_nothing() {
        let want = Status::Running;
        for boot in [Status::Idle, Status::Stopped] {
            let (state, _) = deferred_seed_fixture(boot);
            let mut rx = state.status_tx.subscribe();
            seed_acp_statuses(state.clone()).await.await.unwrap();
            assert_eq!(state.instances.read().await[0].status, want, "{boot:?}");
            assert!(state.runtime.take_publish_request().await, "{boot:?}");
            let mut changes = Vec::new();
            while let Ok(change) = rx.try_recv() {
                changes.push(change);
            }
            assert_eq!(changes.last().map(|c| c.new), Some(want), "{boot:?}");
            for change in changes {
                assert!(change.boot_seed, "{boot:?} {change:?}");
                let mut cues = crate::server::sound_cues::Dwells::default();
                cues.on_change(&change, tokio::time::Instant::now());
                assert_eq!(cues.next_due(), None, "{boot:?} {change:?}");
            }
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

    /// A deferred session with a log of `head` prompts, a checkpoint at
    /// `checkpoint` if given, and its seed task aborted before it ran.
    async fn deferred_seed_log(
        boot_status: Status,
        head: u64,
        checkpoint: Option<u64>,
    ) -> (Arc<AppState>, String) {
        use crate::acp::state::test_support::prompt;
        let (state, id) = deferred_seed_fixture(boot_status);
        let inst = state.instances.read().await[0].clone();
        let agent = inst.agent_name.clone().unwrap_or(inst.tool.clone());
        let mut fold = crate::acp::state::AcpState::new(
            crate::acp::state::AcpSessionId(id.clone()),
            crate::acp::state::AgentName(agent),
            None,
        );
        let _ = fold.apply_event(1, prompt("go"));
        let store = &state.acp_event_store;
        for seq in 2..=head {
            store.record(&id, seq, &prompt("go")).unwrap();
            if checkpoint.is_some_and(|at| seq <= at) {
                let _ = fold.apply_event(seq, prompt("go"));
            }
        }
        if let Some(at) = checkpoint {
            let json = fold.to_checkpoint().unwrap();
            assert_eq!(
                store.write_checkpoint(&id, at, fold.sidebar_status(), &json),
                crate::acp::event_store::CheckpointWrite::Written
            );
        }
        seed_acp_statuses(state.clone()).await.abort();
        assert_eq!(boot_seed_head(&state.boot_seeds, &id), Some(head));
        (state, id)
    }

    /// A live frame that reaches a deferred session before its seed task does
    /// costs one replay of the log in total: the frame's hydrate and the seed
    /// share it, from the start or past a checkpoint retention pruned past.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_frame_before_the_deferred_seed_replays_the_log_once() {
        use crate::acp::control_cache::CHECKPOINT_INTERVAL;
        use crate::acp::state::test_support::stopped;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::set_unread_enabled(true);
        for (checkpoint, head) in [(None, 50), (Some(10), 12 + CHECKPOINT_INTERVAL)] {
            let (state, id) = deferred_seed_log(Status::Idle, head, checkpoint).await;
            seed_profile_store("acp-deferred-seed", state.instances.read().await.clone());
            let store = &state.acp_event_store;
            let frame = publish_live(&state, &id, head + 1, stopped("end_turn"));
            assert_eq!(frame.sidebar_status, None, "the fold is cold");
            // Retention may have pruned the log's start.
            let log = store.replay_from(&id, checkpoint.unwrap_or(0)).len() as u64;
            let before = store.rows_read();
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            state.acp_events_tx.send(frame).unwrap();
            // The seed's Running, then the frame's Idle.
            let row = await_row(&state, &id, |i| i.unread, "the turn end marks unread").await;
            listener.abort();
            let _ = listener.await;
            assert_eq!(row.status, Status::Idle);
            let rows = store.rows_read() - before;
            assert!(rows <= log, "{checkpoint:?}: read {rows} rows of {log}");
        }
    }

    /// Lag recovery folds only the deferred sessions whose logs moved past
    /// their boot heads; the quiet ones stay with the seed task.
    #[tokio::test]
    #[serial_test::serial]
    async fn lag_recovery_leaves_quiet_deferred_sessions_to_the_seed_task() {
        use crate::acp::state::test_support::{prompt, stopped};
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::set_unread_enabled(true);
        let profile = "acp-deferred-lag";
        let rows: Vec<Instance> = (0..20)
            .map(|_| {
                let mut inst = stopped_structured_instance();
                inst.source_profile = profile.to_string();
                inst.status = Status::Idle;
                inst
            })
            .collect();
        seed_profile_store(profile, rows.clone());
        let ids: Vec<String> = rows.iter().map(|i| i.id.clone()).collect();
        let state = test_support::build_test_app_state(rows);
        for id in &ids {
            for seq in 1..=20 {
                state
                    .acp_event_store
                    .record(id, seq, &prompt("go"))
                    .unwrap();
            }
        }
        seed_acp_statuses(state.clone()).await.abort();
        let (active, quiet) = ids.split_first().unwrap();
        // A Stopped whose frame the lag dropped.
        publish_live(&state, active, 21, stopped("end_turn"));
        recover_after_lag(&state, 1).await;
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == *active)
            .cloned()
            .unwrap();
        assert!(row.unread, "the turn end marks unread");
        assert_eq!(row.status, Status::Idle);
        let pending = lock_boot_seeds(&state.boot_seeds).clone();
        for id in quiet {
            assert!(
                pending.contains_key(id),
                "a quiet session was seeded inline"
            );
            assert!(!state.acp_control_cache.is_hydrated(id));
        }
    }

    #[tokio::test]
    async fn seeded_task_activity_preserves_an_open_main_turn() {
        for main_running in [false, true] {
            let instance = stopped_structured_instance();
            let id = instance.id.clone();
            let state = test_support::build_test_app_state(vec![instance]);
            let mut events = vec![
                crate::acp::Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    prompt_id: None,
                    text: "go".into(),
                    attachments: Vec::new(),
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
                crate::acp::Event::BackgroundTaskStarted {
                    task_id: "task-1".into(),
                    tool_call_id: Some("toolu_1".into()),
                    description: Some("sleep".into()),
                    workflow: None,
                    started_at: None,
                },
            ];
            if !main_running {
                events.push(crate::acp::Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                });
            }
            for (index, event) in events.iter().enumerate() {
                state
                    .acp_event_store
                    .record(&id, index as u64 + 1, event)
                    .unwrap();
            }
            seed_acp_statuses(state.clone()).await.await.unwrap();
            assert_eq!(state.instances.read().await[0].status, Status::Running);
            // The store write bypasses the cache; a reboot starts cold.
            state.acp_control_cache.forget(&id);
            state
                .acp_event_store
                .record(
                    &id,
                    events.len() as u64 + 1,
                    &crate::acp::Event::BackgroundTaskFinished {
                        task_id: "task-1".into(),
                        status: None,
                        exit_code: None,
                        ended_at: None,
                    },
                )
                .unwrap();
            seed_acp_statuses(state.clone()).await.await.unwrap();
            assert_eq!(
                state.instances.read().await[0].status,
                if main_running {
                    Status::Running
                } else {
                    Status::Idle
                },
            );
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
                await_subscribed(&state).await;
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        session_id: id.clone(),
                        seq,
                        event: Arc::new(event),
                        worker_generation: tagged.then_some(epoch),
                        sidebar_status: None,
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
            await_subscribed(&state).await;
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
        for (case, fork) in [("forked child", true), ("same-SID import", false)] {
            real_attach_completes_pending_context(case, fork).await;
        }
    }

    async fn real_attach_completes_pending_context(case: &str, fork: bool) {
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
            await_subscribed(&state).await;
            tokio::time::timeout(
                timeout,
                state.acp_supervisor.attach(
                    id.clone(),
                    temp.path().to_path_buf(),
                    vec![],
                    false,
                    None,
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
                    row.fork_pending.is_none(),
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
    /// A broadcast only reaches receivers that subscribed before the send, and a spawned
    /// listener subscribes as its first act.
    async fn await_subscribed(state: &AppState) {
        for _ in 0..500 {
            if state.acp_events_tx.receiver_count() > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        panic!("listener never subscribed");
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
        use crate::session::smart_rename::SmartRenameError;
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

    fn elicitation_requested(nonce: &str) -> crate::acp::state::Event {
        crate::acp::state::Event::ElicitationRequested {
            elicitation: crate::acp::elicitations::Elicitation {
                nonce: crate::acp::approvals::Nonce(nonce.into()),
                message: "Pick one".into(),
                title: None,
                description: None,
                tool_call_id: None,
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        }
    }

    fn elicitation_resolved(nonce: &str) -> crate::acp::state::Event {
        crate::acp::state::Event::ElicitationResolved {
            nonce: crate::acp::approvals::Nonce(nonce.into()),
            outcome: crate::acp::elicitations::ElicitationOutcome::Accepted,
            answers: Vec::new(),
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

    /// Same contract for questions: only the answered request's push is dropped,
    /// including an answer that lands inside the window.
    #[tokio::test]
    async fn response_window_rechecks_a_question_answered_during_the_wait() {
        use crate::acp::approvals::Nonce;

        let state = test_support::build_test_app_state(vec![]);
        let id = live_window_session(&state, "window question").await;
        state
            .acp_event_store
            .record(&id, 1, &elicitation_requested("e-a"))
            .expect("record");
        state
            .acp_event_store
            .record(&id, 2, &elicitation_requested("e-b"))
            .expect("record");

        let e_a = Nonce("e-a".into());
        let state_for_task = state.clone();
        let id_for_task = id.clone();
        let waiting = tokio::spawn(async move {
            response_window_allows(
                &state_for_task,
                &id_for_task,
                Duration::from_secs(1),
                PendingRequest::Elicitation(&e_a),
            )
            .await
        });
        await_hydrated(&state, &id).await;
        record_and_fold(&state, &id, 3, &elicitation_resolved("e-a"));
        assert!(
            !waiting.await.expect("task"),
            "an answer during the window must suppress the question push"
        );

        let e_b = Nonce("e-b".into());
        let pending = response_window_allows(
            &state,
            &id,
            Duration::from_millis(20),
            PendingRequest::Elicitation(&e_b),
        )
        .await;
        assert!(pending, "still-pending question was suppressed");
    }

    /// An approval nonce must not answer a question lookup, or vice versa: the
    /// listener passes the kind its event names.
    #[test]
    fn pending_request_checks_only_its_own_fold_field() {
        use crate::acp::approvals::Nonce;
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};

        let mut fold = AcpState::new(AcpSessionId("s".into()), AgentName("agent".into()), None);
        fold.apply_event(1, approval_requested("a")).unwrap();
        fold.apply_event(2, elicitation_requested("e")).unwrap();
        let a = Nonce("a".into());
        let e = Nonce("e".into());
        assert!(PendingRequest::Approval(&a).is_pending(&fold));
        assert!(!PendingRequest::Elicitation(&a).is_pending(&fold));
        assert!(PendingRequest::Elicitation(&e).is_pending(&fold));
        assert!(!PendingRequest::Approval(&e).is_pending(&fold));
    }

    /// `RuntimeWork::drain` joins these tasks; a wait that ignores shutdown holds
    /// daemon cleanup past its deadline. One poll puts the window inside its
    /// sleep, so the cancel below lands there rather than ahead of the read.
    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_the_response_window() {
        let state = test_support::build_test_app_state(vec![]);

        let window = response_window_elapses(&state, Duration::from_secs(600));
        tokio::pin!(window);
        tokio::select! {
            biased;
            elapsed = &mut window => panic!("the window ended before shutdown: {elapsed}"),
            _ = tokio::task::yield_now() => {}
        }

        state.runtime.work.shutdown.cancel();
        assert!(
            !window.await,
            "shutdown must end the wait instead of delivering"
        );
    }

    /// A stop leaves the request in the fold until the next attach sweeps it, and
    /// a trash or a delete leaves it there too, so the pending check alone would
    /// push for a request no device can settle.
    #[tokio::test]
    async fn the_response_window_skips_a_session_that_cannot_be_answered() {
        use crate::acp::approvals::Nonce;

        let state = test_support::build_test_app_state(vec![]);
        let a = Nonce("a".into());
        let wait = Duration::from_millis(20);

        let row = Instance::new("window stopped", "/tmp/aoe-response-window");
        let stopped = row.id.clone();
        state.instances.write().await.push(row);
        state
            .acp_event_store
            .record(&stopped, 1, &approval_requested("a"))
            .expect("record");
        assert!(
            !response_window_allows(&state, &stopped, wait, PendingRequest::Approval(&a)).await,
            "a session with no running worker must not push"
        );

        let trashed = live_window_session(&state, "window trashed").await;
        state
            .acp_event_store
            .record(&trashed, 1, &approval_requested("a"))
            .expect("record");
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|row| row.id == trashed)
            .expect("row")
            .trash();
        assert!(
            !response_window_allows(&state, &trashed, wait, PendingRequest::Approval(&a)).await,
            "a trashed session must not push"
        );

        let deleted = live_window_session(&state, "window deleted").await;
        state
            .acp_event_store
            .record(&deleted, 1, &approval_requested("a"))
            .expect("record");
        state
            .instances
            .write()
            .await
            .retain(|row| row.id != deleted);
        assert!(
            !response_window_allows(&state, &deleted, wait, PendingRequest::Approval(&a)).await,
            "a deleted session must not push"
        );
    }

    /// Retention pins unanswered attention requests, so a cold fold after the
    /// window still sees them even when the cap pruned the surrounding history.
    #[tokio::test]
    async fn retention_pruning_during_the_window_does_not_read_as_answered() {
        use crate::acp::approvals::Nonce;

        let store = std::sync::Arc::new(
            crate::acp::event_store::EventStore::temporary_for_test(2).expect("event store"),
        );
        let state = test_support::build_test_app_state_impl_with_event_store(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            Some(store),
            |_| {},
            |supervisor| supervisor,
        );

        let approval_id = live_window_session(&state, "window prune approval").await;
        state
            .acp_event_store
            .record(&approval_id, 1, &approval_requested("a"))
            .expect("record");
        state
            .acp_event_store
            .record(
                &approval_id,
                2,
                &crate::acp::state::test_support::chunk("x"),
            )
            .expect("record");
        state
            .acp_event_store
            .record(
                &approval_id,
                3,
                &crate::acp::state::test_support::chunk("y"),
            )
            .expect("record");
        assert!(!state.acp_control_cache.is_hydrated(&approval_id));
        assert_eq!(
            state
                .acp_event_store
                .unresolved_approval_nonces(&approval_id),
            [Nonce("a".into())],
            "retention must pin the unanswered request"
        );
        let a = Nonce("a".into());
        let approval_delivers = response_window_allows(
            &state,
            &approval_id,
            Duration::from_millis(20),
            PendingRequest::Approval(&a),
        )
        .await;
        assert!(
            approval_delivers,
            "pruning must not suppress an unanswered approval"
        );

        let question_id = live_window_session(&state, "window prune question").await;
        state
            .acp_event_store
            .record(&question_id, 1, &elicitation_requested("e"))
            .expect("record");
        state
            .acp_event_store
            .record(
                &question_id,
                2,
                &crate::acp::state::test_support::chunk("x"),
            )
            .expect("record");
        state
            .acp_event_store
            .record(
                &question_id,
                3,
                &crate::acp::state::test_support::chunk("y"),
            )
            .expect("record");
        assert!(!state.acp_control_cache.is_hydrated(&question_id));
        assert_eq!(
            state
                .acp_event_store
                .unresolved_elicitation_nonces(&question_id),
            [Nonce("e".into())],
            "retention must pin the unanswered question"
        );
        let e = Nonce("e".into());
        let question_delivers = response_window_allows(
            &state,
            &question_id,
            Duration::from_millis(20),
            PendingRequest::Elicitation(&e),
        )
        .await;
        assert!(
            question_delivers,
            "pruning must not suppress an unanswered question"
        );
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
