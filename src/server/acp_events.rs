//! The ACP event listener: turning agent events into session status,
//! unread marks, and stored session ids.

use crate::acp::state::AcpSessionChange;
use crate::server::push::{publish_status_change, StatusChange};
use crate::session::Instance;
use crate::session::Status;
use std::sync::Arc;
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
            questions = elicitation.questions.len(),
            "question asked"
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

pub(super) async fn acp_event_listener(state: Arc<AppState>) {
    let mut rx = state.acp_events_tx.subscribe();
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
                tracing::warn!(
                    target: "acp.event_listener",
                    skipped,
                    "broadcast lagged; status and acp_session_id may briefly desync"
                );
                let recovered = recover_structured_unread_after_lag(
                    &state.instances,
                    &state.session_service,
                    &state.instance_locks,
                    state.file_watch.clone(),
                    &state.status_tx,
                    &state.retry_starting,
                )
                .await;
                if recovered > 0 {
                    tracing::info!(
                        target: "acp.event_listener",
                        skipped,
                        recovered,
                        "replayed turn-end unread marks missed by the lagged frames"
                    );
                }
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

        // Approval pushes bypass active-session suppression.
        if let crate::acp::state::Event::ApprovalRequested { approval } = frame.event.as_ref() {
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let approval_title = approval.tool_call.name.clone();
            let destructive = approval.destructive;
            let seq = frame.seq;
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    acp_ws::trigger_approval_push(
                        &state_for_push,
                        &session_id,
                        &approval_title,
                        destructive,
                        seq,
                    )
                    .await;
                });
        }

        // Retract resolved approvals on every device.
        if let crate::acp::state::Event::ApprovalResolved { decision, .. } = frame.event.as_ref() {
            record_approval_decision(&state, *decision);
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let seq = frame.seq;
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    acp_ws::trigger_approval_clear_push(&state_for_push, &session_id, seq).await;
                });
        }

        // Questions use the same push policy as approvals.
        if let crate::acp::state::Event::ElicitationRequested { elicitation } = frame.event.as_ref()
        {
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let question = elicitation.message.clone();
            let seq = frame.seq;
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    acp_ws::trigger_question_push(&state_for_push, &session_id, &question, seq)
                        .await;
                });
        }

        // Retract answered questions.
        if matches!(
            frame.event.as_ref(),
            crate::acp::state::Event::ElicitationResolved { .. }
        ) {
            let state_for_push = state.clone();
            let session_id = frame.session_id.clone();
            let seq = frame.seq;
            state
                .runtime
                .work
                .spawn("server.acp_event_effect", async move {
                    acp_ws::trigger_question_clear_push(&state_for_push, &session_id, seq).await;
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
        let native_subject = frame
            .native_subject
            .or_else(|| frame.event.native_subject());
        let status_policy = status_policy_for_subject(frame.event.as_ref(), native_subject);
        // Retired cleanup cannot settle Retry. Avoid a cold projection while install holds workers.
        let status_policy = if status_policy.is_some() && frame.sidebar_status.is_none() {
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
        // Retired cleanup cannot settle Retry. Avoid a cold projection while install holds workers.
        let status_policy = if status_policy.is_some() && frame.sidebar_status.is_none() {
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
                let mut fold = state
                    .session_service
                    .fold_control_state(&frame.session_id)
                    .await;
                if fold.last_seq < frame.seq {
                    let _ = fold.apply_event(frame.seq, (*frame.event).clone());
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
        let acp_change = match derive_acp_session_change(frame.event.as_ref()) {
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
        if let Some(subject) = native_subject {
            persist_native_runtime_observation(
                &state,
                &frame,
                subject,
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

        let mut canonical_changed = false;
        // Acquire `instances` once for both branches. Releases before
        // the (potentially blocking) sessions.json save.
        let (profile_to_save, unread_profile) = loop {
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
                    Ok(changed) => canonical_changed |= changed,
                    Err(error) if error.is::<crate::acp::supervisor::NativeObservationBusy>() => {
                        drop(instances);
                        tokio::task::yield_now().await;
                        continue;
                    }
                    Err(_) => continue 'frames,
                }
            }

            let old_status = inst.status;
            if let Some((policy, projected)) = status_update.filter(|_| live_worker) {
                apply_retry_aware_status(&state, inst, frame.seq, policy, projected);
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
            break (profile_to_save, unread_profile);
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
        if let Some(profile) = unread_profile {
            let lock = state.instance_lock(&frame.session_id).await;
            persist_and_mirror_unread(
                &state.instances,
                &lock,
                state.file_watch.clone(),
                &frame.session_id,
                profile,
            )
            .await;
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

async fn persist_native_runtime_observation(
    state: &Arc<AppState>,
    frame: &crate::acp::protocol::AcpBroadcastFrame,
    subject: crate::acp::state::NativeEventSubject,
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
    let seq = frame.seq;
    let saved = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let storage = crate::session::Storage::open_reference(&profile)?;
        anyhow::ensure!(
            crate::acp::state::NativeEventContext::capture_identity(
                &id, created_at, generation, &storage,
            )? == subject.context,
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
        loop {
            let native_guard = fence.lock_observation()?;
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
                        row.is_structured()
                            && crate::acp::state::NativeEventContext::capture(row, &storage)?
                                == subject.context
                            && subject.owner_is_current(&id),
                        crate::session::LifecycleReservationError::Superseded
                    );
                    let old = row.status;
                    if let Some((policy, projected)) = status_update {
                        apply_retry_aware_status(&owner, row, seq, policy, projected);
                    }
                    let mut changed = row.status != old;
                    if let Some((capable, issued)) = load_session_capability {
                        if epoch == Some(issued) && row.acp_load_session_capable != Some(capable) {
                            row.acp_load_session_capable = Some(capable);
                            changed = true;
                        }
                    }
                    if changed {
                        owner.note_row_mutation();
                    }
                    Ok((
                        changed,
                        should_mark_acp_unread(row, old, crate::session::unread_enabled()),
                    ))
                });
            drop(rows);
            drop(publication);
            let (changed, unread) = match applied {
                Err(error) if error.is::<crate::acp::supervisor::NativeObservationBusy>() => {
                    drop(native_guard);
                    std::thread::yield_now();
                    continue;
                }
                result => result?,
            };
            if changed {
                owner.runtime.request_publish();
            }
            if unread {
                storage.update(|rows, _| {
                    owner
                        .acp_supervisor
                        .commit_native_observation(&id, epoch, || {
                            let row = rows
                                .iter_mut()
                                .find(|row| row.id == id)
                                .ok_or(crate::session::SessionGone)?;
                            anyhow::ensure!(
                                crate::acp::state::NativeEventContext::capture(row, &storage)?
                                    == subject.context
                                    && subject.owner_is_current(&id),
                                crate::session::LifecycleReservationError::Superseded
                            );
                            row.mark_unread();
                            Ok(())
                        })
                })?;
                let _publication = owner.publication.blocking_write();
                let mut rows = owner.instances.blocking_write();
                owner
                    .acp_supervisor
                    .commit_native_observation(&id, epoch, || {
                        if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                            anyhow::ensure!(
                                crate::acp::state::NativeEventContext::capture(row, &storage)?
                                    == subject.context
                                    && subject.owner_is_current(&id),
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

    /// Caller holds native lifecycle exclusion after original retirement.
    /// Preserve captured receipts and the deferred original-receiver drain;
    /// lossless ingestion of installed SDK results is a separate requirement.
    pub(crate) fn commit_under_native_lock(
        &self,
        native: &dyn crate::session::SessionStore,
        id: &str,
    ) -> anyhow::Result<()> {
        self.ensure_settled()?;
        if self.target.binding_receipt().is_none() || self.checkpoint.is_none() {
            return Ok(());
        }
        native.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            self.apply(row, native.storage())
        })
    }

    pub(crate) fn apply(
        &self,
        row: &mut Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<()> {
        let Some(receipt) = self.target.binding_receipt() else {
            return Ok(());
        };
        let Some(checkpoint) = self.checkpoint.as_ref() else {
            return Ok(());
        };
        let lease = self
            .target
            .lease
            .as_ref()
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        let original = lease
            .native_scope()
            .ok()
            .flatten()
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            receipt.producer == lease.epoch()
                && Some(receipt.owner) == self.target.identity
                && receipt.owner.birth_fingerprint.is_some()
                && receipt.source_context == checkpoint.source_context
                && crate::acp::state::NativeEventContext::capture(row, storage)?
                    == checkpoint.destination.context
                && original.context == checkpoint.source_context
                && self
                    .supervisor
                    .upgrade()
                    .is_some_and(|supervisor| supervisor.binding_producer_is_current(&self.target)),
            crate::session::LifecycleReservationError::Superseded
        );
        let source_matches = checkpoint
            .destination
            .choice
            .as_ref()
            .is_some_and(|choice| choice.matches(row))
            && receipt_source_route_matches(
                &receipt,
                &checkpoint.source.choice,
                original.choice.as_deref(),
            );
        // Same SID alone never enriches a changed route. This is a decline of
        // an obsolete receipt, not an idempotence claim about the current row.
        if !source_matches
            && matches!(&receipt.change, AcpSessionChange::Assigned(id)
            if row.acp_session_id.as_deref() == Some(id.as_str()))
        {
            return Ok(());
        }
        anyhow::ensure!(
            source_matches,
            crate::session::LifecycleReservationError::Superseded
        );
        let id = row.id.clone();
        apply_acp_session_change(row, &id, Some(&receipt.change), true, true);
        row.attest_launch_default_store(receipt.store.as_ref());
        if let AcpSessionChange::Assigned(assigned) = &receipt.change {
            if receipt.store.is_some() {
                row.record_observed_acp_store(assigned, receipt.store.as_ref());
            }
        }
        Ok(())
    }
}

pub(crate) fn receipt_source_route_matches(
    receipt: &crate::acp::supervisor::QualifiedBindingReceipt,
    source: &crate::session::ConversationState,
    original: Option<&crate::acp::state::NativeBindingState>,
) -> bool {
    receipt.store.as_ref().is_none_or(|observed| {
        let admitted = original.map(|source| &source.choice);
        [&source.binding, &source.resume_binding]
            .into_iter()
            .zip([
                admitted.map(|source| &source.binding),
                admitted.map(|source| &source.resume_binding),
            ])
            .all(|(binding, before)| {
                let Some(route) = binding
                    .as_ref()
                    .and_then(|binding| binding.execution.as_ref())
                else {
                    return true;
                };
                route == observed
                    && (route.exported_default_store == observed.exported_default_store
                        || (route.exported_default_store.is_none()
                            && before.is_some_and(|before| {
                                before == binding
                                    && before
                                        .as_ref()
                                        .and_then(|binding| binding.execution.as_ref())
                                        .is_some_and(|execution| {
                                            execution.exported_default_store.is_none()
                                        })
                            })))
            })
    })
}

pub(crate) fn commit_retired_binding(
    native: &dyn crate::session::SessionStore,
    id: &str,
    retirement: &BindingRetirement,
) -> anyhow::Result<()> {
    let _lifecycle = native.storage().acquire_instance_lifecycle_lock(id)?;
    retirement.commit_under_native_lock(native, id)
}

/// Caller retains its namespace and operation exclusion, never a native flock.
pub(crate) async fn retire_native_worker(
    state: &Arc<AppState>,
    id: &str,
    deadline: std::time::Duration,
) -> anyhow::Result<()> {
    use crate::session::SessionStore as _;
    let retirement =
        BindingRetirement::captured(state, state.acp_supervisor.capture_retirement(id)?, None);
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
    // An enqueued selector may already be applied when persistence fails.
    // Failed preparation cannot leave that original actor alive; a genuine
    // unconfirmed metadata obligation still retains its exact retirement lease.
    state
        .acp_supervisor
        .shutdown_captured_and_wait(id, &retirement.target, deadline)
        .await?;
    retirement.ensure_settled()?;
    if retirement.target.binding_receipt().is_none() {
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
        binding.commit_under_native_lock(&native, &id_owned)?;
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
    for (id, target) in state.acp_supervisor.retired_binding_targets() {
        let _namespace = state.profile_namespace.read().await;
        let instance = state.instance_lock(&id).await;
        let _instance = instance.lock().await;
        let owner = state.clone();
        let captured = target.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use crate::session::SessionStore as _;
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
            let _lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
            if captured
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
            let committed = retirement.commit_under_native_lock(&native, &id);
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
    let observed = match &change {
        AcpSessionChange::Assigned(assigned) => {
            state
                .acp_supervisor
                .native_handoff_store(&frame.session_id, assigned)
                .await
        }
        _ => None,
    };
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
                        current.context == subject.context && current.owner == subject.owner
                    })
            })
    } else {
        None
    };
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
                                    current.ready && current.client.connection_ready()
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
                    apply_acp_session_change(row, &id, Some(&change), correlated, true);
                    if correlated {
                        row.attest_launch_default_store(observed.as_ref());
                        if let AcpSessionChange::Assigned(assigned) = &change {
                            row.record_observed_acp_store(assigned, observed.as_ref());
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
                            current.ready && current.client.connection_ready()
                                && current.client.connection_unavailable().is_none()
                        }) {
                            return Ok(());
                        }
                        let old = row.status;
                        apply_retry_aware_status(&owner, row, seq, StatusPolicy::Heal, status);
                        if row.status != old {
                            owner.note_row_mutation();
                            owner.runtime.request_publish();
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

/// Seed each acp-enabled session's `Instance.status` from the most
/// recent lifecycle event in the on-disk event log. Runs once at
/// daemon startup, before the status poll loop and the acp event
/// listener start, so a session that was mid-turn when the previous
/// daemon died doesn't render Idle until the next live event arrives.
/// Acts via the same `apply_status_intent` path as the live listener
/// so push subscribers and the broadcast channel see the seeded
/// transitions as ordinary StatusChange events. See #1103 (B).
pub(crate) async fn seed_acp_statuses(state: Arc<AppState>) {
    let acp_ids: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|i| i.is_structured())
        .map(|i| i.id.clone())
        .collect();
    for id in acp_ids {
        let Some(projected) = folded_sidebar_status(&state.session_service, &id).await else {
            continue;
        };
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
            apply_status_seed(inst, projected, &state.status_tx);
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
    if inst.status == Status::Stopped && matches!(projected, Status::Running | Status::Waiting) {
        inst.status = Status::Idle;
    }
    apply_status_intent(inst, StatusPolicy::Authoritative, projected, status_tx);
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

/// The Retry attempt that owns a row's `Starting`, by session id. Never held across an await.
/// Order: `instances`, then the supervisor's `workers`, then this map; `retired_through` is read
/// before this map is locked.
pub(crate) type RetryStarting = std::sync::Mutex<std::collections::HashMap<String, RetryAttempt>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetryAttempt {
    attempt: u64,
    /// The latest event seq when the attempt began: frames at or below it are a retired worker's.
    watermark: u64,
    /// The launch's epoch: once its worker is installed, the attempt can no longer roll back.
    epoch: u64,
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
            epoch: 0,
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
            Some((epoch, seq)) if epoch == self.epoch => self.watermark.max(seq),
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

/// Scoped callers have already checked the worker epoch and native subject.
fn apply_retry_aware_status(
    state: &AppState,
    inst: &mut Instance,
    seq: u64,
    policy: StatusPolicy,
    projected: Status,
) {
    let old = inst.status;
    let retired = state.acp_supervisor.retired_through(&inst.id);
    if take_rolled_back_retry(&state.retry_starting, &inst.id, seq, projected, retired) {
        report_failure_after_rollback(inst, &state.status_tx);
    } else if !retired_before_retry(&state.retry_starting, inst, seq, retired) {
        apply_status_intent(inst, policy, projected, &state.status_tx);
        settle_retry_starting(&state.retry_starting, inst, old);
    }
}

/// A Retry's `Starting`, held until the launch succeeds. Dropped armed (an error return, a
/// panic or a cancelled handler), it restores the Error unless a newer frame moved the row
/// or a later attempt owns it.
pub(crate) struct RetryStartingGuard {
    state: Arc<AppState>,
    id: String,
    attempt: u64,
    epoch: u64,
    armed: bool,
}

impl RetryStartingGuard {
    /// Moves an `Error` row to `Starting`, or takes over the `Starting` an earlier
    /// attempt left; `None` otherwise. Callers hold the session's launch admission (a spawn
    /// reservation, or a restart claim with the old worker gone), which proves no earlier attempt
    /// is still launching, so taking over is safe even before that attempt's guard has dropped.
    /// `epoch` is that admission's launch epoch.
    pub(crate) async fn begin(state: &Arc<AppState>, id: &str, epoch: u64) -> Option<Self> {
        let mut instances = state.instances.write().await;
        let inst = instances.iter_mut().find(|i| i.id == id)?;
        let attempt = NEXT_RETRY_ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let watermark = state.acp_supervisor.latest_seq(id);
        let mut owners = state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let took_over = inst.status == Status::Starting;
        match (inst.status, owners.get(id)) {
            (Status::Starting, Some(earlier)) if !earlier.rolled_back => {}
            (Status::Starting, _) => return None,
            _ => {
                apply_status_intent(
                    inst,
                    StatusPolicy::Launch,
                    Status::Starting,
                    &state.status_tx,
                );
                if inst.status != Status::Starting {
                    return None;
                }
                state.note_row_mutation();
                state.runtime.request_publish();
            }
        }
        owners.insert(
            id.to_string(),
            RetryAttempt {
                attempt,
                watermark,
                epoch,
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
            armed: true,
        })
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
        self.state
            .runtime
            .work
            .spawn("server.acp.retry_starting_revert", async move {
                revert_retry_starting(&state, &id, attempt, epoch).await;
            });
    }
}

async fn revert_retry_starting(state: &AppState, id: &str, attempt: u64, epoch: u64) {
    #[cfg(test)]
    retry_test_gate::RevertGate::wait(id).await;
    // Installed, the launch succeeded even if its request dropped later: the worker's frames move
    // the row. Its handler awaited the launch inline, so no install can follow this check.
    if state
        .acp_supervisor
        .is_current_worker_generation(id, epoch)
        .await
    {
        return;
    }
    let mut instances = state.instances.write().await;
    {
        let mut owners = state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A newer frame settled the row, or a later attempt owns it now.
        match owners.get_mut(id) {
            Some(owner) if owner.attempt == attempt && !owner.rolled_back => {
                owner.rolled_back = true;
            }
            _ => return,
        }
    }
    if let Some(inst) = instances
        .iter_mut()
        .find(|i| i.id == id && i.status == Status::Starting)
    {
        let restored = commit_status_intent(inst, StatusPolicy::Authoritative, Status::Error);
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
        // Retired identity frames cannot repair a stopped row.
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
    let now = crate::time::Timestamp::now();
    // last_accessed_at is deliberately NOT stamped here (#3465 residual).
    inst.idle_entered_at = if target == Status::Idle {
        Some(now)
    } else {
        None
    };
    Some(prev)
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
/// project `Idle`; `prompt_failed` projects `Error`, not a successful unread edge.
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
/// A missing disk row must never produce a live mark.
pub(super) async fn persist_and_mirror_unread(
    instances: &RwLock<Vec<Instance>>,
    instance_lock: &tokio::sync::Mutex<()>,
    file_watch: Arc<crate::file_watch::FileWatchService>,
    id: &str,
    profile: String,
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
        let mut fold = service.fold_control_state_raw(&id).await;
        if fold.last_seq == 0 {
            continue;
        }
        let Some(newest_status_seq) =
            status_evidence_seq(retry_starting, service, &id, fold.last_seq).await
        else {
            continue;
        };
        let projection = service
            .native_control_projection(&id, fold.native_availability, fold.native_control_seq)
            .await;
        fold.apply_native_availability(projection);
        let projected = fold.sidebar_status();
        // Same snapshot-around-apply as the live path, so "the transition that
        // was actually applied" means the same thing in both.
        let unread_profile = {
            let mut guard = instances.write().await;
            let Some(inst) = guard.iter_mut().find(|i| i.id == id) else {
                continue;
            };
            if !inst.is_structured() {
                continue;
            }
            let old_status = inst.status;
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
            should_mark_acp_unread(inst, old_status, unread_enabled)
                .then(|| inst.source_profile.clone())
        };
        if let Some(profile) = unread_profile {
            let lock = instance_lock_in(instance_locks, &id).await;
            if persist_and_mirror_unread(instances, &lock, file_watch.clone(), &id, profile).await {
                marked += 1;
            }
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
/// `live_worker` never grants assignment authority by itself. Dormancy belongs to typed launch commit.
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
        AcpSessionChange::Reset(reason) if reason.starts_with("fork_") => return None,
        AcpSessionChange::Reset(reason) => {
            tracing::info!(
                target: "acp.event_listener",
                session = %session_id,
                %reason,
                "clearing stored ACP session id after a context reset (session/load or session/fork failure)"
            );
            inst.acp_session_id = None;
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
    /// A Retry starting the Agent from `Error`. Set by handlers, never by an event. A Stopped row
    /// is already Idle by then: `resume_structured_stop` resumes it first (#5977).
    Launch,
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

    type Gate = (Option<oneshot::Sender<()>>, Option<oneshot::Receiver<()>>);
    static GATES: std::sync::Mutex<Vec<(String, Gate)>> = std::sync::Mutex::new(Vec::new());

    /// Test-only: parks a Retry for `id` until released: its rollback, before it takes
    /// `instances`; with `id#mode`, a spawn applying its mode to an installed worker; or with
    /// `id#launched`, a spawn past both; with `id#retire`, an install between publishing for the
    /// retired worker and its final cutoff; with `id#evidence`, a status read between its scan
    /// and its apply. Dropping the gate releases a parked Retry.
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::protocol::AcpBroadcastFrame;
    use crate::server::test_support;
    use crate::session::SessionStore as _;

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
        assert!(
            load_profile_row(profile, &missed_id).expect("row").unread,
            "the replayed mark must be durable, not memory-only"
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
                    native_subject: None,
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
        let gate = pause_assignment_listener_for_test(&id, 3);
        state
            .acp_events_tx
            .send(AcpBroadcastFrame {
                native_subject: None,
                session_id: id.clone(),
                seq: 3,
                event: Arc::new(crate::acp::Event::AcpSessionAssigned {
                    acp_session_id: "replacement-acp-id".to_string(),
                    connection_ready: false,
                    native_subject: None,
                }),
                worker_generation: None,
                sidebar_status: None,
            })
            .expect("listener is subscribed");
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.arrived)
            .await
            .expect("sentinel reached listener")
            .expect("listener gate");
        gate.release.send(()).expect("release sentinel");
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.applied)
            .await
            .expect("sentinel processed")
            .expect("listener application");
        let instance = state
            .instances
            .read()
            .await
            .iter()
            .find(|inst| inst.id == id)
            .cloned()
            .expect("instance");
        assert_ne!(
            instance.acp_session_id.as_deref(),
            Some("replacement-acp-id"),
            "an unqualified sentinel must not change the native identity"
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
                    native_subject: None,
                    session_id: id.clone(),
                    seq: 1,
                    event: Arc::new(crate::acp::Event::AcpSessionAssigned {
                        acp_session_id: "assigned-acp-id".to_string(),
                        connection_ready: false,
                        native_subject: None,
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
            let expected_id = live.then_some("assigned-acp-id");
            assert_eq!(disk.acp_session_id.as_deref(), expected_id, "live={live}");
            assert_eq!(memory.acp_session_id.as_deref(), expected_id, "live={live}");
            // A current raw identity can be retained, but only typed launch admission
            // owns readiness and dormancy. A retired epoch has no mutation authority.
            for row in [&memory, &disk] {
                assert_eq!(row.status, Status::Stopped, "live={live}");
                assert!(row.idle_dormant_since.is_some(), "live={live}");
            }
            listener.abort();
            let _ = listener.await;
        }
    }
    /// A finished turn marks both durable and in-memory unread state.
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_event_listener_marks_a_finished_turn_unread_on_disk_and_in_memory() {
        let temp = tempfile::tempdir_in("/tmp").expect("tempdir");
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
                native_subject: None,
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
        let temp = tempfile::tempdir_in("/tmp").expect("tempdir");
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
                    native_subject: None,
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
                        native_subject: None,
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
                native_subject: None,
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
            let guard = RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
                .await
                .expect("an Error row starts");
            guard.disarm();
            let mut changes = state.status_tx.subscribe();

            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            let frame = |seq, event: Event, sidebar_status| AcpBroadcastFrame {
                native_subject: None,
                session_id: id.clone(),
                seq,
                event: Arc::new(event),
                worker_generation: None,
                sidebar_status,
            };
            let retired = Event::Stopped {
                reason: "user_stopped".into(),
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
            RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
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
                RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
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

        let guard = RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
            .await
            .expect("an Error row starts");
        assert!(state.runtime.take_publish_request().await, "Starting");
        assert_eq!(published_status(&state, &id).await, Some(Status::Starting));

        drop(guard);
        drained(&state).await;
        assert!(state.runtime.take_publish_request().await, "the rollback");
        assert_eq!(published_status(&state, &id).await, Some(Status::Error));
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
            let earlier = RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
                .await
                .expect("an Error row starts");
            let later = if begins_first {
                let later = RetryStartingGuard::begin(&state, &id, NO_LAUNCH).await;
                drop(earlier);
                later
            } else {
                drop(earlier);
                tokio::time::timeout(std::time::Duration::from_secs(10), parked)
                    .await
                    .expect("the earlier rollback parks")
                    .expect("gate open");
                RetryStartingGuard::begin(&state, &id, NO_LAUNCH).await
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
                };
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        native_subject: None,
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
            native_subject: None,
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
            let guard = RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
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
            let guard = RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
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
        };
        let cases: [(&str, Event); 2] = [
            ("mid-turn completion", completed),
            ("stopped with an outstanding agent", stopped),
        ];
        for (name, live_frame) in cases {
            let temp = tempfile::tempdir_in("/tmp").expect("tempdir");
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
                    native_subject: None,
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
                false,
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

    #[test]
    fn message_only_fork_reset_cannot_consume_original_seed() {
        let mut inst = Instance::new("seed", "/tmp/seed");
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = Some("stale-parent-id".into());
        inst.fork_pending = Some("parent-acp-id".into());
        inst.import_pending = Some(true);

        let profile = apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Reset("fork_failed: boom".into())),
            false,
            false,
        );

        assert_eq!(inst.acp_session_id.as_deref(), Some("stale-parent-id"));
        assert_eq!(inst.fork_pending.as_deref(), Some("parent-acp-id"));
        assert_eq!(inst.import_pending, Some(true));
        assert!(profile.is_none());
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
            false,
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
            false,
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
            false,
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
            false,
        );
        assert_eq!(inst.acp_session_id, Some("old-id".into()));

        apply_acp_session_change(
            &mut inst,
            "sess-1",
            Some(&AcpSessionChange::Cleared),
            false,
            false,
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
                false,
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
            connection_ready: false,
            native_subject: None,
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
            fork_rejection: None,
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
                reason: "prompt_complete".into()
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
                    native_subject: None,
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
                    connection_ready: false,
                    native_subject: None,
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
        use StatusPolicy::{Authoritative, Background, Heal, Launch};
        let user_touch = crate::time::Timestamp::now() - crate::time::Duration::seconds(60);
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
            if trashed {
                inst.trash();
            }
            apply(&mut inst, policy, target);
            assert_eq!(inst.status, want, "{case}");
            assert_eq!(inst.last_accessed_at, Some(user_touch), "{case}");
            if want != from {
                assert_eq!(inst.idle_entered_at.is_some(), want == Idle, "{case}");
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
            seed_acp_statuses(state.clone()).await;
            assert_eq!(state.instances.read().await[0].status, want, "{event:?}");
        }

        // A session with no events has nothing to project and keeps its row.
        let mut fresh = stopped_structured_instance();
        fresh.status = Status::Starting;
        let state = test_support::build_test_app_state(vec![fresh]);
        seed_acp_statuses(state.clone()).await;
        assert_eq!(state.instances.read().await[0].status, Status::Starting);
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
                });
            }
            for (index, event) in events.iter().enumerate() {
                state
                    .acp_event_store
                    .record(&id, index as u64 + 1, event)
                    .unwrap();
            }
            seed_acp_statuses(state.clone()).await;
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
                        ended_at: None,
                    },
                )
                .unwrap();
            seed_acp_statuses(state.clone()).await;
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
        for (tagged, cached_status, stale, pinned, renamed) in [
            (true, Status::Error, false, false, false),
            (true, Status::Stopped, false, false, false),
            (false, Status::Error, false, false, false),
            (true, Status::Error, true, false, false),
            (true, Status::Error, false, true, false),
            (true, Status::Error, false, true, true),
        ] {
            let case = (tagged, cached_status, stale, pinned, renamed);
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
            inst.last_error.set("earlier operation diagnostic");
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
            let native_scope = Some(
                crate::acp::state::NativeObservationScope::capture(&expected, native.storage())
                    .unwrap(),
            );
            state
                .acp_supervisor
                .current_lease(&id)
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: native,
                    generation: expected.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                    native_scope,
                }));
            if stale {
                let replacement = state.acp_supervisor.test_respawn_worker(&id).await;
                assert_ne!(replacement, epoch);
            }
            let gate = pause_assignment_listener_for_test(&id, 1);

            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;

            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    native_subject: None,
                    session_id: id.clone(),
                    seq: 1,
                    event: Arc::new(crate::acp::Event::AcpSessionAssigned {
                        acp_session_id: if stale {
                            "stale-producer-id"
                        } else {
                            "attested-acp-id"
                        }
                        .into(),
                        connection_ready: false,
                        native_subject: None,
                    }),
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
            let row = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .clone();
            listener.abort();
            let _ = listener.await;

            assert_eq!(
                row.acp_session_id.as_deref(),
                Some("attested-acp-id"),
                "{case:?}"
            );
            assert_eq!(
                row.status,
                if tagged && !stale && cached_status == Status::Stopped {
                    Status::Idle
                } else {
                    cached_status
                },
                "{case:?}: assignment is not operation success"
            );
            assert_eq!(
                row.last_error.as_deref(),
                Some("earlier operation diagnostic"),
                "{case:?}"
            );
            let durable = load_profile_row(profile, &id).expect("row");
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
            let native_scope = Some(
                crate::acp::state::NativeObservationScope::capture(&original, native.storage())
                    .unwrap(),
            );
            state
                .acp_supervisor
                .current_lease(&id)
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: native,
                    generation: original.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                    native_scope,
                }));
            let gate = pause_assignment_listener_for_test(&id, 1);
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            let event = crate::acp::Event::AcpSessionAssigned {
                acp_session_id: assigned.into(),
                connection_ready: false,
                native_subject: None,
            };
            state.acp_event_store.record(&id, 1, &event).unwrap();
            state
                .acp_events_tx
                .send(AcpBroadcastFrame {
                    native_subject: None,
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
                Some((1, crate::acp::Event::AcpSessionAssigned { acp_session_id, .. }))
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
        let mut runner = HeldAttachRunner::ready(&id, temp.path(), 71, Some(profile), None).await;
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

    #[tokio::test]
    #[serial_test::serial]
    async fn owned_channel_ready_heals_only_the_current_identity_fenced_connection_error() {
        use crate::acp::state::{
            AcpConnectionCause, AcpConnectionPhase, AcpConnectionSource, NativeEventContext,
            NativeEventSubject,
        };
        use crate::acp::supervisor::test_support::HeldAttachRunner;
        for condition in [
            "ready",
            "sticky_loss",
            "superseded",
            "retry_ready",
            "retry_sticky_loss",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            let profile = "ready-status-repair";
            let mut row = Instance::new("ready-status", temp.path().to_str().unwrap());
            row.source_profile = profile.into();
            row.view = crate::session::View::Structured;
            row.tool = "test-agent".into();
            row.status = Status::Idle;
            row.lifecycle_generation = 37;
            let id = row.id.clone();
            let mut runner =
                HeldAttachRunner::ready(&id, temp.path(), 71, Some(profile), None).await;
            row.acp_session_id = runner.record.stored_acp_session_id.clone();
            row.agent_session_id = row.acp_session_id.clone();
            seed_profile_store(profile, vec![row.clone()]);
            let storage = crate::session::Storage::open_reference(profile).unwrap();
            let context = NativeEventContext::capture(&row, &storage).unwrap();
            let mut cached = row;
            cached.status = Status::Error;
            cached.last_error.set("previous operation diagnostic");
            let state = test_support::build_test_app_state(vec![cached]);
            test_support::refresh_canonical_metadata_for_test(&state).await;
            // The previous daemon's control transport ended, not the retained
            // native runner. Reattach must obtain its actual positive declaration.
            let mut loss = crate::acp::Event::AcpConnectionUnavailable {
                source: AcpConnectionSource::Control,
                cause: AcpConnectionCause::IncomingEnded,
                phase: AcpConnectionPhase::Established,
                native_subject: None,
            };
            loss.set_native_subject(NativeEventSubject::channel(
                context,
                Some(runner.identity),
                &loss,
            ));
            state.acp_event_store.record(&id, 1, &loss).unwrap();
            state
                .acp_supervisor
                .hydrate_seqs(state.acp_event_store.all_session_seqs());
            let pending_status = if condition.starts_with("retry_") {
                RetryStartingGuard::begin(&state, &id, NO_LAUNCH)
                    .await
                    .expect("an Error row starts")
                    .disarm();
                Status::Starting
            } else {
                Status::Error
            };
            let gate = assignment_listener_gate_for_test(&id, None);
            let listener = tokio::spawn(acp_event_listener(state.clone()));
            await_subscribed(&state).await;
            let timeout = std::time::Duration::from_secs(5);
            tokio::time::timeout(
                timeout,
                state
                    .acp_supervisor
                    .attach(id.clone(), temp.path().into(), vec![], false, None),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                tokio::time::timeout(timeout, runner.resumed_session())
                    .await
                    .unwrap(),
                runner.record.stored_acp_session_id.as_deref().unwrap()
            );
            tokio::time::timeout(timeout, gate.arrived)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.instances.read().await[0].status, pending_status);
            if matches!(condition, "sticky_loss" | "retry_sticky_loss") {
                state
                    .acp_supervisor
                    .current_native_availability(&id)
                    .await
                    .unwrap()
                    .client
                    .test_observe_native_loss();
            } else if condition == "superseded" {
                state.acp_supervisor.test_respawn_worker(&id).await;
            }
            if pending_status == Status::Starting {
                let fold = state.session_service.fold_control_state(&id).await;
                assert_eq!(
                    state
                        .session_service
                        .reports_status_after(&id, 1, fold.last_seq)
                        .await,
                    condition == "retry_ready",
                    "{condition}: only a current ready declaration supplies recovery evidence"
                );
            }
            gate.release.send(()).unwrap();
            tokio::time::timeout(timeout, gate.applied)
                .await
                .unwrap()
                .unwrap();
            let current = state.instances.read().await[0].clone();
            assert_eq!(
                current.status,
                if matches!(condition, "ready" | "retry_ready") {
                    Status::Idle
                } else {
                    pending_status
                },
                "{condition}"
            );
            assert_eq!(
                current.last_error.as_deref(),
                Some("previous operation diagnostic")
            );
            if matches!(condition, "ready" | "retry_ready") {
                let folded = state.session_service.fold_control_state(&id).await;
                assert!(folded.connection_ready && folded.connection_unavailable.is_none());
                assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
                assert_eq!(folded.sidebar_status(), Status::Idle);
                assert_eq!(
                    state.acp_supervisor.running_identity(&id),
                    Some(runner.identity)
                );
            }
            assert!(state
                .acp_event_store
                .replay_from(&id, 0)
                .iter()
                .any(|(_, event)| matches!(
                    event,
                    crate::acp::Event::AcpConnectionUnavailable { .. }
                )));
            listener.abort();
            let _ = listener.await;
            tokio::time::timeout(timeout, state.acp_supervisor.detach_all())
                .await
                .unwrap();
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
            native_subject: None,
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
}
