//! One in-flight prompt: driving `session/prompt` concurrently with commands,
//! lifecycle signals, the silent-orphan and cancel-escalation watchdogs, and
//! mid-turn steering.

use crate::acp::state::{Event, RateLimitInfo, TurnIdentity};
use agent_client_protocol::v1::schema::{ContentBlock, PromptRequest, PromptResponse, StopReason};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::{Instant, Sleep};
use tracing::{debug, info, trace, warn};

use super::command_loop::control_write_failed;
use super::command_loop::Session;
use super::notifications::now_ms;
use super::CANCEL_ESCALATION_GRACE;
use crate::acp::acp_client::commands::{ClientCmd, PromptInput};
use crate::acp::acp_client::control::{
    prompt_outcome_to_response, PromptDispatch, PromptStartError,
};
use crate::acp::acp_client::delete::handle_delete_session_cmd;
use crate::acp::acp_client::errors::{
    acp_internal_error, control_transport_closed_error, prompt_runtime_error,
};
use crate::acp::acp_client::lifecycle::{LifecycleSignal, OffProtocolWorkKind};
use crate::acp::acp_client::opencode::recover_opencode_prompt_error;
use crate::acp::acp_client::rate_limit::{clear_captured_rejections, is_unsupported_session_error};
use crate::acp::acp_client::reset::ResetSessionOutcome;
use crate::acp::acp_client::steer::{SteerOutcome, SteerRequest};
use crate::acp::acp_client::turns::CancelOutcome;
use crate::acp::acp_client::watchdog::{
    silent_orphan_check_interval, silent_orphan_fast_grace, silent_orphan_grace,
    terminal_stop_reason, SilentOrphanWatchdog, SilentOrphanWatchdogConfig,
    OFF_PROTOCOL_WORK_GRACE_FLOOR,
};
use crate::acp::provider_switch::PromptResponseEvidence;
use crate::daemon::PromptAttachmentRef;

type AcpResult<T> = Result<T, agent_client_protocol::Error>;
type PromptFut = Pin<Box<dyn Future<Output = PromptResult> + Send>>;
type SteerFut = Pin<Box<dyn Future<Output = (PromptInput, AcpResult<serde_json::Value>)> + Send>>;

enum PromptResult {
    Response(Box<PromptReply>),
    NotSent(agent_client_protocol::Error),
    ControlClosed(agent_client_protocol::Error),
}

struct LocalPromptScope(std::sync::Arc<super::notifications::Shared>);

impl Drop for LocalPromptScope {
    fn drop(&mut self) {
        self.0.prompt_in_flight.store(false, Ordering::Release);
        self.0
            .runner_completion_pending
            .store(false, Ordering::Release);
        self.0.local_prompt_settled.notify_waiters();
    }
}

#[cfg(test)]
pub(super) struct SelectProbe {
    pub(super) gate: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub(super) armed: bool,
    pub(super) winner: Option<tokio::sync::oneshot::Sender<bool>>,
}

#[cfg(test)]
tokio::task_local! {
    // Scoped to this connection future, not inherited by spawned tasks.
    pub(super) static SELECT_PROBE: std::cell::RefCell<SelectProbe>;
}

#[cfg(test)]
fn observe_select_win(command: bool) {
    let _ = SELECT_PROBE.try_with(|probe| {
        let mut probe = probe.borrow_mut();
        if probe.armed {
            if let Some(winner) = probe.winner.take() {
                let _ = winner.send(command);
            }
        }
    });
}

/// `session/prompt`'s result. `rejected` marks an error the agent answered
/// with, as opposed to a lost transport or runner.
struct PromptReply {
    result: AcpResult<PromptResponse>,
    rejected: bool,
    prompt_response: Option<PromptResponseEvidence>,
}

enum Flow {
    Continue,
    Break,
}

/// End-of-turn flags; precedence lives in `terminal_stop_reason`.
#[derive(Default)]
struct TurnFlags {
    shutdown: bool,
    rate_limit: Option<RateLimitInfo>,
    force_stopped: bool,
    prompt_orphaned: bool,
    agent_unresponsive: bool,
    /// The adapter resolved with `StopReason::Cancelled`.
    prompt_cancelled: bool,
    prompt_failed: bool,
    orphan_cancel_sent: bool,
    cancelling: bool,
    /// What the adapter reported; `None` when no `PromptResponse` arrived.
    agent_stop_reason: Option<StopReason>,
    /// The error the agent answered `session/prompt` with.
    rejection: Option<agent_client_protocol::Error>,
    prompt_response: Option<PromptResponseEvidence>,
}

struct Turn {
    epoch: u64,
    identity: TurnIdentity,
    /// Handed back on a rejection so the user can retry it.
    prompt_text: String,
    prompt_attachments: Vec<PromptAttachmentRef>,
    flags: TurnFlags,
    watchdog: SilentOrphanWatchdog,
    cfg: SilentOrphanWatchdogConfig,
    orphan_check_enabled: bool,
    orphan_check_period: Duration,
    orphan_check: Pin<Box<Sleep>>,
    cancel_grace: Pin<Box<Sleep>>,
    /// At most one steer is outstanding so racing steers cannot reorder the
    /// user's messages; later ones wait in the backlog.
    steer_fut: Option<SteerFut>,
    steer_backlog: VecDeque<PromptInput>,
}

impl Turn {
    fn apply(&mut self, signal: LifecycleSignal) {
        self.watchdog.apply_signal(
            signal,
            Instant::now(),
            crate::time::Timestamp::now(),
            self.cfg,
        );
    }

    fn start_cancel_grace(&mut self, deadline: Instant) {
        self.flags.cancelling = true;
        self.cancel_grace.as_mut().reset(deadline);
    }
}

/// The SDK's own error for a connection that ended before the response.
fn is_lost_response(error: &agent_client_protocol::Error) -> bool {
    agent_client_protocol::is_connection_terminated(error)
        || agent_client_protocol::is_incoming_transport_closed(error)
}

/// Debug-only fault injection: suppress the prompt response once so the
/// silent-orphan watchdog must break the loop (#1240).
fn simulate_orphan(session_label: &str) -> bool {
    if !cfg!(debug_assertions)
        || std::env::var("AOE_ACP_SIMULATE_ORPHAN_NEXT_PROMPT")
            .ok()
            .as_deref()
            != Some("1")
    {
        return false;
    }
    warn!(
        target: "acp.protocol",
        session = %session_label,
        "AOE_ACP_SIMULATE_ORPHAN_NEXT_PROMPT set; suppressing prompt_fut completion to trigger silent-orphan watchdog"
    );
    std::env::remove_var("AOE_ACP_SIMULATE_ORPHAN_NEXT_PROMPT");
    true
}

impl Session {
    /// Runs one turn and always emits its terminal `Stopped`. Returns whether
    /// the connection should shut down.
    pub(super) async fn run_prompt(&mut self, prompt: PromptInput) -> AcpResult<bool> {
        let prompt_text = prompt.text();
        let PromptInput {
            blocks,
            attachments,
            validation_origin,
            ..
        } = prompt;
        let shared = self.shared.clone();
        if let Some(control) = self.control.as_ref() {
            control.supersede_adopted_turn();
        }
        shared.reset_message_dedup();
        shared.seed_user_replay.store(false, Ordering::Relaxed);
        if shared
            .suppress_history_replay
            .swap(false, Ordering::Relaxed)
        {
            info!(
                target: "acp.protocol",
                session = %shared.session_label,
                "first user prompt after session/load; resuming notification pump"
            );
        }
        // This prompt owns the next terminal; every idle-completion path for
        // an adopted or agent-initiated turn stands down.
        shared
            .prompt_sent_since_attach
            .store(true, Ordering::Relaxed);
        shared.adopted_turn_active.store(false, Ordering::Relaxed);
        *shared
            .last_prompt
            .lock()
            .expect("last prompt mutex poisoned") = (
            blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned(),
            0,
        );
        shared.terminal_claim.begin_turn();
        shared.prompt_in_flight.store(true, Ordering::Release);
        let _scope = LocalPromptScope(shared.clone());
        shared.between_prompt.reset_for_prompt();
        shared
            .agent_turn_text
            .lock()
            .expect("agent turn text mutex poisoned")
            .disqualify();
        *shared.cancel_deadline.lock().unwrap() = None;
        let identity = shared.start_turn(now_ms()).await;
        info!(target: "acp.protocol", "sending prompt ({} content blocks)", blocks.len());
        // Bump the epoch before sending so envelopes from a handler parked on
        // the previous prompt are discarded. Under the gate, so none refills the
        // cleared limits.
        let epoch = loop {
            tokio::select! {
                biased;
                _gate = shared.aoe.lifecycle_gate.lock() => {
                    shared.forget_windows();
                    *shared.turn_error.lock().expect("turn error mutex poisoned") = None;
                    shared.adopted_turn_signals_lost.store(false, Ordering::Relaxed);
                    break shared.prompt_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                }
                // The gate holder may wait on this channel; what it sends is stale.
                Some(_) = self.lifecycle_rx.recv() => {}
            }
        };
        while self.lifecycle_rx.try_recv().is_ok() {}

        let base_grace = silent_orphan_grace(
            self.source_profile.as_deref(),
            shared.profile.silent_orphan_grace_floor,
        );
        let orphan_check_period = silent_orphan_check_interval();
        let mut turn = Turn {
            epoch,
            identity,
            prompt_text,
            prompt_attachments: attachments,
            flags: TurnFlags::default(),
            watchdog: SilentOrphanWatchdog::default(),
            cfg: SilentOrphanWatchdogConfig {
                base_grace,
                fast_grace: silent_orphan_fast_grace(),
                off_protocol_grace_floor: OFF_PROTOCOL_WORK_GRACE_FLOOR,
            },
            orphan_check_enabled: base_grace > Duration::ZERO,
            orphan_check_period,
            orphan_check: Box::pin(tokio::time::sleep(orphan_check_period)),
            cancel_grace: Box::pin(tokio::time::sleep(CANCEL_ESCALATION_GRACE)),
            steer_fut: None,
            steer_backlog: VecDeque::new(),
        };
        let prompt_started_at_ms = now_ms();
        *shared
            .prompt_candidate
            .lock()
            .expect("prompt candidate mutex poisoned") = None;
        shared
            .prompt_candidate_invalidated
            .store(false, Ordering::Release);
        let candidate = validation_origin.map(|origin| PromptDispatch {
            origin,
            native_session_id: self.acp_session_id.0.to_string(),
            turn: identity,
        });
        let mut prompt_fut = self.send_prompt(blocks, candidate).await;
        let simulate_orphan = simulate_orphan(&shared.session_label);

        loop {
            #[cfg(test)]
            self.select_probe_gate().await;
            let flow = tokio::select! {
                // The prompt first, then commands and their deadline ahead of
                // lifecycle traffic, which a busy agent keeps always ready.
                biased;
                res = &mut prompt_fut, if !simulate_orphan => {
                    match res {
                        PromptResult::Response(res) => self.on_prompt_result(&mut turn, *res).await?,
                        PromptResult::NotSent(error) => {
                            turn.flags.rejection = Some(error);
                            Flow::Break
                        }
                        PromptResult::ControlClosed(error) => return Err(error),
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    #[cfg(test)]
                    observe_select_win(true);
                    self.on_command(&mut turn, cmd).await?
                }
                _ = turn.cancel_grace.as_mut(), if turn.flags.cancelling => {
                    warn!(
                        target: "acp.protocol",
                        session = %shared.session_label,
                        grace_secs = CANCEL_ESCALATION_GRACE.as_secs(),
                        "agent ignored session/cancel past grace window; escalating to runner restart"
                    );
                    turn.flags.agent_unresponsive = true;
                    turn.flags.shutdown = true;
                    Flow::Break
                }
                env = self.lifecycle_rx.recv() => {
                    #[cfg(test)]
                    observe_select_win(false);
                    // None: the handler dropped; another arm ends the loop.
                    match env {
                        Some(env) if env.epoch == turn.epoch => turn.apply(env.signal),
                        Some(env) => trace!(
                            target: "acp.protocol",
                            session = %shared.session_label,
                            envelope_epoch = env.epoch,
                            current_epoch = turn.epoch,
                            "discarding stale lifecycle envelope across prompt boundary"
                        ),
                        None => {}
                    }
                    Flow::Continue
                }
                _ = turn.orphan_check.as_mut(),
                    if turn.orphan_check_enabled && !turn.flags.orphan_cancel_sent =>
                {
                    self.on_orphan_check(&mut turn).await
                }
                (prompt, res) = async {
                    turn.steer_fut.as_mut().expect("guarded by the arm condition").await
                }, if turn.steer_fut.is_some() => {
                    self.on_steer_result(&mut turn, prompt, res).await;
                    Flow::Continue
                }
            };
            if let Flow::Break = flow {
                break;
            }
        }
        let shutdown = turn.flags.shutdown;
        self.finish_turn(turn, prompt_started_at_ms).await;
        Ok(shutdown)
    }

    async fn send_prompt(
        &self,
        blocks: Vec<ContentBlock>,
        candidate: Option<PromptDispatch>,
    ) -> PromptFut {
        let request = PromptRequest::new(self.acp_session_id.clone(), blocks);
        let lost = |result| PromptReply {
            result,
            rejected: false,
            prompt_response: None,
        };
        let Some(control) = self.control.as_ref() else {
            let sent = self.connection.send_request(request).block_task();
            return Box::pin(async move {
                let result = sent.await;
                let rejected = result.as_ref().is_err_and(|e| !is_lost_response(e));
                PromptResult::Response(Box::new(PromptReply {
                    result,
                    rejected,
                    prompt_response: None,
                }))
            });
        };
        match serde_json::to_value(request) {
            Ok(params) => {
                let rx = match control.prompt(params, candidate).await {
                    Ok(rx) => rx,
                    Err(PromptStartError::NotSent(error)) => {
                        return Box::pin(async move { PromptResult::NotSent(error) });
                    }
                    Err(PromptStartError::TransportClosed) => {
                        return Box::pin(async move {
                            PromptResult::ControlClosed(control_transport_closed_error())
                        });
                    }
                };
                let shared = self.shared.clone();
                Box::pin(async move {
                    match rx.await {
                        Ok(completion) => {
                            let cancelled = shared.cancel_deadline.lock().unwrap().is_some();
                            let prompt_response =
                                shared.prompt_response_evidence(&completion, cancelled);
                            let outcome = completion.outcome;
                            PromptResult::Response(Box::new(PromptReply {
                                prompt_response,
                                rejected: matches!(
                                    outcome,
                                    crate::acp::control_protocol::PromptOutcome::Error { .. }
                                ),
                                result: prompt_outcome_to_response(outcome),
                            }))
                        }
                        Err(_) => PromptResult::ControlClosed(control_transport_closed_error()),
                    }
                })
            }
            Err(e) => {
                let result = Err(acp_internal_error(format!("serialize prompt params: {e}")));
                Box::pin(async move { PromptResult::Response(Box::new(lost(result))) })
            }
        }
    }

    #[cfg(test)]
    async fn select_probe_gate(&mut self) {
        if self.lifecycle_rx.is_empty() {
            return;
        }
        let gate = SELECT_PROBE
            .try_with(|probe| probe.borrow_mut().gate.take())
            .ok()
            .flatten();
        if let Some((ready, resume)) = gate {
            ready.send(()).expect("test receives readiness");
            resume.await.expect("test queues Cancel before resuming");
            assert!(!self.cmd_rx.is_empty());
            assert!(!self.lifecycle_rx.is_empty());
            SELECT_PROBE.with(|probe| probe.borrow_mut().armed = true);
        }
    }

    async fn on_prompt_result(&mut self, turn: &mut Turn, reply: PromptReply) -> AcpResult<Flow> {
        let PromptReply {
            result: res,
            rejected,
            prompt_response,
        } = reply;
        turn.flags.prompt_response = prompt_response;
        if let Ok(response) = &res {
            turn.flags.prompt_cancelled = matches!(response.stop_reason, StopReason::Cancelled);
            turn.flags.agent_stop_reason = Some(response.stop_reason);
        }
        if let Err(error) = &res {
            if self.refuse_unavailable_resumed_session(error).await {
                return Err(error.clone());
            }
        }
        if let Some(info) = self
            .shared
            .completion_rate_limit(&res, turn.flags.cancelling || turn.flags.orphan_cancel_sent)
        {
            turn.flags.rate_limit = Some(info);
            turn.flags.shutdown = true;
            return Ok(Flow::Break);
        }
        let mut e = match res {
            Ok(_) => return Ok(Flow::Break),
            Err(e) => e,
        };
        let label = &self.shared.session_label;
        // A dropped session only recovers through a respawn. A resumed id
        // also resets context so the respawn opens a fresh session (#3560).
        let dropped_session = is_unsupported_session_error(&e);
        // A login needs a fresh adapter, which the startup error's sign-in
        // steps and its Retry respawn provide.
        let auth_required = self.shared.mark_sign_in_failure(&mut e);
        if dropped_session || auth_required || !rejected {
            return Err(e);
        }
        // The agent is still answering, so only this turn ends (#5662).
        warn!(
            target: "acp.protocol",
            session = %label,
            error = %e,
            "agent rejected session/prompt; ending the turn and keeping the connection"
        );
        // An error answering our cancel ends the turn as cancelled.
        if turn.flags.cancelling || turn.flags.orphan_cancel_sent {
            turn.flags.prompt_cancelled = true;
            return Ok(Flow::Break);
        }
        turn.flags.rejection = Some(e);
        // A turn the agent still runs from before a restart is the usual
        // cause, and aoe already treats it as ended, so the retry needs it gone.
        if let Err(error) = self.send_cancel().await {
            debug!(target: "acp.protocol", %error, "cancel after a rejected prompt failed");
        }
        Ok(Flow::Break)
    }

    /// Starts the cancel escalation grace once and returns its deadline; a
    /// repeated cancel keeps the original deadline.
    pub(super) async fn request_cancel(&self) -> Instant {
        let deadline = Instant::now() + CANCEL_ESCALATION_GRACE;
        {
            let mut current = self.shared.cancel_deadline.lock().unwrap();
            if let Some(deadline) = *current {
                return deadline;
            }
            *current = Some(deadline);
        }
        let escalates_at = crate::time::Timestamp::now()
            + crate::time::Duration::try_from(CANCEL_ESCALATION_GRACE).unwrap();
        self.shared
            .emit(Event::CancelRequested { escalates_at })
            .await;
        deadline
    }

    async fn reject_busy(&self, text: String, attachments: Vec<PromptAttachmentRef>) {
        self.shared
            .emit(Event::PromptRejected {
                reason: "agent_busy".into(),
                text,
                attachments,
            })
            .await;
    }

    async fn on_command(&mut self, turn: &mut Turn, cmd: Option<ClientCmd>) -> AcpResult<Flow> {
        match cmd {
            Some(ClientCmd::CancelChild {
                session_id,
                respond_to,
            }) => {
                let _ = respond_to.send(self.cancel_child(session_id).await);
            }
            Some(ClientCmd::Cancel { expect, respond_to }) => {
                if let Some(outcome) = self.shared.turns.begin_cancel(expect).refusal() {
                    let _ = respond_to.send(Ok(outcome));
                    return Ok(Flow::Continue);
                }
                let claimed = self.shared.turns.current();
                info!(target: "acp.protocol", "sending session/cancel during in-flight prompt");
                // Only the first cancel arms escalation and tells the UI. An
                // unconditional cancel arms before the send, so a control loss
                // during it keeps the deadline; a named one arms after, so a
                // failed write leaves the turn running and unescalated.
                let arm_first = expect.is_none();
                if arm_first && !turn.flags.cancelling {
                    turn.start_cancel_grace(self.request_cancel().await);
                }
                if let Err(e) = self.send_cancel_for(expect).await {
                    self.shared.turns.release_cancel(claimed);
                    let _ = respond_to.send(Err(control_write_failed(&e)));
                    return Ok(Flow::Continue);
                }
                if !arm_first && !turn.flags.cancelling {
                    turn.start_cancel_grace(self.request_cancel().await);
                }
                let _ = respond_to.send(Ok(CancelOutcome::Requested));
            }
            Some(ClientCmd::ForceStop) => {
                warn!(
                    target: "acp.protocol",
                    "force-stop requested during in-flight prompt; ending turn and restarting worker"
                );
                if let Err(error) = self.send_cancel().await {
                    debug!(target: "acp.protocol", %error, "cancel notification failed");
                }
                turn.flags.force_stopped = true;
                turn.flags.shutdown = true;
                return Ok(Flow::Break);
            }
            Some(ClientCmd::SetConfigOption {
                config_id,
                value,
                remember,
            }) => self.dispatch_config_option(config_id, value, remember),
            Some(ClientCmd::SetMode { mode_id, confirmed }) => {
                self.dispatch_mode(mode_id, true, confirmed)
            }
            Some(ClientCmd::DeleteSession {
                acp_session_id,
                respond_to,
            }) => handle_delete_session_cmd(&self.connection, acp_session_id, respond_to),
            Some(ClientCmd::ResumeBackgroundTailing(launches)) => {
                self.shared.resume_background_tailing(launches)
            }
            Some(ClientCmd::ResumeTaskTailing(task_ids)) => {
                self.shared
                    .resume_task_tailing(&self.acp_session_id.0, task_ids)
                    .await
            }
            Some(ClientCmd::Prompt(prompt)) => return Ok(self.on_follow_up(turn, prompt).await),
            Some(ClientCmd::ResetSession {
                text, respond_to, ..
            }) => {
                // Resetting now would orphan the pending turn on the old id.
                warn!(
                    target: "acp.protocol",
                    "conversation reset requested during in-flight prompt; refusing"
                );
                self.reject_busy(text, Vec::new()).await;
                let _ = respond_to.send(ResetSessionOutcome::Failed {
                    message: "a turn is in flight; stop it before clearing the conversation".into(),
                });
            }
            #[cfg(any(test, debug_assertions))]
            Some(ClientCmd::FlushForTest(done)) => {
                let _ = done.send(());
            }
            Some(ClientCmd::CloseSession(respond_to)) => {
                crate::acp::acp_client::close::dispatch_close(
                    &self.connection,
                    self.acp_session_id.clone(),
                    self.close_capable,
                    respond_to,
                );
            }
            Some(ClientCmd::Shutdown) | None => {
                info!(
                    target: "acp.protocol",
                    "shutdown received during in-flight prompt; aborting turn"
                );
                turn.flags.shutdown = true;
                return Ok(Flow::Break);
            }
        }
        Ok(Flow::Continue)
    }

    async fn on_follow_up(&mut self, turn: &mut Turn, prompt: PromptInput) -> Flow {
        let label = self.shared.session_label.clone();
        // A follow-up while cancelling means the user force-ended and
        // re-typed: the agent is wedged. Reject first so nothing is lost.
        if turn.flags.cancelling {
            warn!(
                target: "acp.protocol",
                session = %label,
                "follow-up prompt arrived while cancel pending; escalating to runner restart"
            );
            self.reject_busy(prompt.text(), prompt.attachments).await;
            turn.flags.agent_unresponsive = true;
            turn.flags.shutdown = true;
            return Flow::Break;
        }
        // A `/compact` turn would swallow a steer with no reply and no Retry
        // pill, so it is rejected instead (#3219).
        let compacting =
            turn.watchdog.off_protocol_work_seen() == Some(OffProtocolWorkKind::Compaction);
        if self.steering_capable && !compacting {
            self.steer_or_backlog(turn, prompt);
        } else {
            warn!(
                target: "acp.protocol",
                compacting,
                "received Prompt while one is in flight and it cannot be steered into; rejecting"
            );
            self.reject_busy(prompt.text(), prompt.attachments).await;
        }
        Flow::Continue
    }

    fn steer_or_backlog(&self, turn: &mut Turn, prompt: PromptInput) {
        if turn.steer_fut.is_some() {
            turn.steer_backlog.push_back(prompt);
            return;
        }
        info!(
            target: "acp.protocol",
            session = %self.shared.session_label,
            "sending _session/steering during in-flight prompt ({} content blocks)",
            prompt.blocks.len()
        );
        let sent = self.connection.send_request(SteerRequest::new(
            self.acp_session_id.clone(),
            prompt.blocks.clone(),
        ));
        turn.steer_fut = Some(Box::pin(async move { (prompt, sent.block_task().await) }));
    }

    async fn on_orphan_check(&mut self, turn: &mut Turn) -> Flow {
        let label = self.shared.session_label.clone();
        let subagents_active = self.shared.subagent_working(now_ms());
        let background_job_running = self.shared.background_jobs.running();
        // Either holds the prompt open with no tool call in flight.
        let work_running = subagents_active || background_job_running;
        let fire = turn
            .watchdog
            .should_fire(Instant::now(), turn.cfg, work_running)
            && !self.shared.aoe.leases.working(now_ms());
        let off_protocol = turn.watchdog.off_protocol_work_seen();
        let grace_secs = turn
            .watchdog
            .effective_grace(turn.cfg, work_running)
            .as_secs();
        if fire && turn.watchdog.cost_seen() && off_protocol.is_none() && !work_running {
            // The turn finished but the PromptResponse never came: end cleanly
            // as prompt_complete with no flag set (#2237).
            info!(
                target: "acp.protocol",
                session = %label,
                grace_secs,
                "silent-orphan watchdog: turn wrapped up (cost-populated usage) without PromptResponse; ending cleanly as prompt_complete"
            );
            // The runner may still be running the turn; without this the next
            // local prompt hits the stale waiter and kills the connection.
            if let Some(control) = self.control.as_ref() {
                control.release_local_prompt();
            }
            let ended = Ok(PromptResponse::new(StopReason::EndTurn));
            if let Some(info) = self
                .shared
                .completion_rate_limit(&ended, turn.flags.cancelling)
            {
                turn.flags.rate_limit = Some(info);
                turn.flags.shutdown = true;
            }
            return Flow::Break;
        }
        if fire {
            warn!(
                target: "acp.protocol",
                session = %label,
                off_protocol_work = ?off_protocol,
                in_flight_tools = turn.watchdog.tool_calls_in_flight_len(),
                subagents_active,
                background_job_running,
                grace_secs,
                "silent-orphan watchdog fired: no progress past grace and no in-flight tools; sending session/cancel"
            );
            turn.flags.prompt_orphaned = true;
            // Armed before the send, like a user cancel, without telling the UI.
            if !turn.flags.cancelling {
                let deadline = Instant::now() + CANCEL_ESCALATION_GRACE;
                *self.shared.cancel_deadline.lock().unwrap() = Some(deadline);
                turn.start_cancel_grace(deadline);
            }
            if let Err(err) = self.send_cancel().await {
                warn!(
                    target: "acp.protocol",
                    session = %label,
                    error = %err,
                    "silent-orphan: session/cancel send failed; escalating immediately"
                );
                turn.flags.shutdown = true;
                return Flow::Break;
            }
            turn.flags.orphan_cancel_sent = true;
        }
        let next = Instant::now() + turn.orphan_check_period;
        turn.orphan_check.as_mut().reset(next);
        Flow::Continue
    }

    async fn on_steer_result(
        &mut self,
        turn: &mut Turn,
        prompt: PromptInput,
        res: AcpResult<serde_json::Value>,
    ) {
        turn.steer_fut = None;
        let label = self.shared.session_label.clone();
        match res.as_ref().map(SteerOutcome::from_response) {
            Ok(SteerOutcome::Injected) => {
                info!(target: "acp.protocol", session = %label, "_session/steering injected into the running turn");
                // The running turn still owns its Stopped. Injection can
                // swallow an update the watchdog awaited, so it counts as
                // progress.
                turn.apply(LifecycleSignal::Progress);
            }
            Ok(SteerOutcome::PromptRequired) => {
                // The turn settled first and the content is untouched: run it
                // and anything parked behind it as ordinary turns, in order.
                info!(
                    target: "acp.protocol",
                    session = %label,
                    "_session/steering raced the turn's end; re-dispatching as a normal prompt"
                );
                self.pending_prompts.push_back(prompt);
                self.pending_prompts.append(&mut turn.steer_backlog);
            }
            Ok(outcome @ (SteerOutcome::StartedNewTurn | SteerOutcome::Unknown)) => {
                // Consumed into a detached turn: resending would duplicate it.
                warn!(
                    target: "acp.protocol",
                    session = %label,
                    ?outcome,
                    "_session/steering returned an outcome that consumed the message without an owning request; the between-prompt watchdog will close the detached turn"
                );
            }
            Err(e) => {
                warn!(
                    target: "acp.protocol",
                    session = %label,
                    error = %e,
                    "_session/steering failed; falling back to agent_busy rejection"
                );
                self.reject_busy(prompt.text(), prompt.attachments).await;
            }
        }
        if let Some(next) = turn.steer_backlog.pop_front() {
            self.steer_or_backlog(turn, next);
        }
    }

    async fn finish_turn(&mut self, mut turn: Turn, prompt_started_at_ms: i64) {
        let shared = self.shared.clone();
        let mut preceding = Vec::new();
        // A cost marker can land in the same tick the prompt resolves (#2370).
        while let Ok(env) = self.lifecycle_rx.try_recv() {
            if env.epoch == turn.epoch {
                turn.apply(env.signal);
            }
        }
        let w = &turn.watchdog;
        let finished = w.cost_seen() && w.off_protocol_work_seen().is_none();
        if !turn.flags.prompt_failed
            && turn.flags.rejection.is_none()
            && shared.profile.key == "opencode"
            && finished
            && !w.saw_progress()
        {
            if let Some(message) =
                recover_opencode_prompt_error(&self.acp_session_id.0, prompt_started_at_ms)
            {
                preceding.push(Event::PromptRuntimeError {
                    message,
                    evidence: Some(crate::session::OperationErrorEvidence::new(
                        crate::session::ErrorEvidenceSource::TranscriptRecovery,
                        crate::session::ErrorOperation::Prompt,
                    )),
                });
                turn.flags.prompt_failed = true;
            }
        }
        let rejected = turn.flags.rejection.is_some();
        if let Some(error) = turn.flags.rejection.take() {
            preceding.push(prompt_runtime_error(
                &error,
                crate::session::ErrorEvidenceSource::LocalPromptResult,
            ));
            preceding.push(Event::PromptRejected {
                reason: "prompt_failed".into(),
                text: std::mem::take(&mut turn.prompt_text),
                attachments: std::mem::take(&mut turn.prompt_attachments),
            });
        }
        // A window with no reset never expires, so none may outlive its turn.
        clear_captured_rejections(&shared.rate_limit_rejections);
        let f = &mut turn.flags;
        let reason = if rejected {
            "prompt_rejected"
        } else if f.rate_limit.is_none() && f.prompt_failed {
            "prompt_failed"
        } else {
            terminal_stop_reason(
                f.rate_limit.is_some(),
                f.force_stopped,
                f.prompt_orphaned,
                f.agent_unresponsive,
                f.shutdown,
                f.prompt_cancelled,
                f.orphan_cancel_sent && finished,
            )
        };
        if let Some(info) = f.rate_limit.take() {
            preceding.push(Event::RateLimit { info });
        }
        let terminal_at = now_ms();
        let claimed = if matches!(reason, "prompt_failed" | "prompt_rejected") {
            shared.terminal_claim.claim_failed()
        } else {
            shared.terminal_claim.claim()
        };
        shared.reset_message_dedup();
        shared
            .last_prompt
            .lock()
            .expect("last prompt mutex poisoned")
            .1 = now_ms();
        *shared.cancel_deadline.lock().unwrap() = None;
        if claimed {
            shared
                .publish_terminal_with_response(
                    Some(turn.identity),
                    reason.into(),
                    preceding,
                    if reason == "prompt_complete" && !f.cancelling && !f.orphan_cancel_sent {
                        f.prompt_response.take()
                    } else {
                        None
                    },
                )
                .await;
        }
        shared.prompt_in_flight.store(false, Ordering::Release);
        if shared.subagent_activity_at.load(Ordering::Relaxed) >= terminal_at
            || shared.subagent_working(now_ms())
        {
            shared.arm_for_subagent_activity(now_ms()).await;
        }
        // Missing after a Stopped, this line signals a stranded prompt (#3190).
        info!(
            target: "acp.protocol",
            session = %shared.session_label,
            reason,
            agent_stop_reason = ?f.agent_stop_reason,
            duration_ms = now_ms() - prompt_started_at_ms,
            "turn finished; between-prompt idle ownership restored"
        );
    }
}
