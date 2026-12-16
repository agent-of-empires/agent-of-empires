//! The between-prompt command loop over an established session, including
//! the driven conversation reset.

use crate::acp::state::{Event, TurnIdentity};
use agent_client_protocol::v1::schema::{
    CancelNotification, McpServer, NewSessionRequest, NewSessionResponse, SessionConfigId,
    SessionConfigOption, SessionConfigValueId, SessionId, SetSessionConfigOptionRequest,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::Agent;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use super::notifications::{now_ms, Shared};
use crate::acp::acp_client::between_prompt::{
    between_prompt_stop_reason, BETWEEN_PROMPT_IDLE_CHECK_INTERVAL,
};
use crate::acp::acp_client::commands::{ClientCmd, PromptInput};
use crate::acp::acp_client::config_options::{
    config_option_failure_event, config_options_event, dispatch_set_config_option,
    dispatch_set_mode, mode_config_id, model_config_values, model_option, modes_available_event,
    thought_level_config_id, ConfigOptionDispatchPurpose, SessionChannels,
};
use crate::acp::acp_client::control::DaemonControlClient;
use crate::acp::acp_client::control::{control_outcome_reason, prompt_outcome_to_response};
use crate::acp::acp_client::delete::handle_delete_session_cmd;
use crate::acp::acp_client::errors::acp_internal_error;
use crate::acp::acp_client::errors::AcpError;
use crate::acp::acp_client::lifecycle::LifecycleEnvelope;
use crate::acp::acp_client::pre_assignment::CarriedPrompts;
use crate::acp::acp_client::rate_limit::take_rate_limit_from_captured_rejection;
use crate::acp::acp_client::reset::{
    await_reset_request, ResetRequestError, ResetSessionOutcome, SESSION_RESET_IN_TASK_TIMEOUT,
};
use crate::acp::acp_client::session_identity::{ordered_session_request, SessionRequestError};
use crate::acp::acp_client::turns::CancelOutcome;

pub(super) struct Session {
    pub(super) connection: ConnectionTo<Agent>,
    pub(super) shared: Arc<Shared>,
    pub(super) control: Option<Arc<DaemonControlClient>>,
    /// Mirrors the ingress's committed identity, refreshed each iteration so
    /// a reset's swap cannot be missed.
    pub(super) acp_session_id: SessionId,
    /// The id came from storage rather than this agent, so a prompt
    /// rejection may mean the agent dropped it (#3560).
    pub(super) session_from_storage: bool,
    pub(super) channels: SessionChannels,
    pub(super) steering_capable: bool,
    pub(super) close_capable: bool,
    pub(super) source_profile: Option<String>,
    pub(super) default_effort: Option<String>,
    pub(super) default_model_config: std::collections::BTreeMap<String, String>,
    pub(super) default_mode: Option<String>,
    pub(super) default_model: Option<String>,
    pub(super) agent_cwd: PathBuf,
    /// Capability-filtered servers, forwarded again by a driven reset.
    pub(super) mcp_servers: Vec<McpServer>,
    pub(super) cmd_rx: mpsc::Receiver<ClientCmd>,
    pub(super) lifecycle_rx: mpsc::Receiver<LifecycleEnvelope>,
    /// Steers the adapter handed back unconsumed, run as ordinary turns.
    /// Kept here rather than re-sent on the bounded channel this task drains.
    pub(super) pending_prompts: VecDeque<PromptInput>,
    /// Accepted before `cmd_rx`; stays shared until popped so a stop or a
    /// second restart still sees what has not run.
    pub(super) carried_prompts: CarriedPrompts,
}

/// A named cancel whose control write failed: the turn is still live, so the
/// caller is told the worker is not ready, never that the turn is gone.
pub(super) fn control_write_failed(error: &agent_client_protocol::Error) -> AcpError {
    warn!(target: "acp.protocol", %error, "named session/cancel was not written to the runner");
    AcpError::NotRunning
}

impl Session {
    pub(super) async fn send_cancel(&self) -> Result<(), agent_client_protocol::Error> {
        self.send_cancel_checked(false).await
    }

    /// A cancel naming a turn must not report `Requested` for a frame the
    /// runner never got, so its failed control write is an error. An
    /// unconditional cancel ignores it.
    pub(super) async fn send_cancel_for(
        &self,
        expect: Option<TurnIdentity>,
    ) -> Result<(), agent_client_protocol::Error> {
        self.send_cancel_checked(expect.is_some()).await
    }

    async fn send_cancel_checked(&self, strict: bool) -> Result<(), agent_client_protocol::Error> {
        #[cfg(test)]
        let _gate = self.shared.cancel_send_gate.read().await;
        match self.control.as_ref() {
            Some(control) => match control.cancel().await {
                Err(e) if strict => Err(acp_internal_error(e.to_string())),
                _ => Ok(()),
            },
            None => self
                .connection
                .send_notification(CancelNotification::new(self.acp_session_id.clone())),
        }
    }

    /// A subagent session only honours `session/cancel` when it announced the
    /// capability; the root turn is unaffected either way.
    pub(super) async fn cancel_child(&self, session_id: String) -> bool {
        let child = SessionId::from(session_id.clone());
        if !self
            .shared
            .ingress
            .child_route(&child)
            .is_some_and(|route| route.cancel_capable)
        {
            return false;
        }
        match self.control.as_ref() {
            Some(control) => control.cancel_session(session_id).await,
            None => self
                .connection
                .send_notification(CancelNotification::new(child))
                .is_ok(),
        }
    }

    pub(super) fn dispatch_config_option(
        &mut self,
        config_id: String,
        value: String,
        remember: bool,
    ) {
        // A reset re-applies `default_model`, so it follows the live pick.
        if self
            .channels
            .model_option
            .as_ref()
            .is_some_and(|option| option.id == config_id)
        {
            self.default_model = Some(value.clone());
        }
        if remember {
            self.default_model_config
                .insert(config_id.clone(), value.clone());
        }
        dispatch_set_config_option(
            &self.connection,
            &self.acp_session_id,
            config_id,
            value,
            ConfigOptionDispatchPurpose::Generic,
            self.shared.event_tx.clone(),
        );
    }

    pub(super) fn dispatch_mode(&self, mode_id: String, while_prompting: bool) {
        dispatch_set_mode(
            &self.connection,
            &self.acp_session_id,
            mode_id,
            &self.channels,
            self.shared.event_tx.clone(),
            while_prompting,
        );
    }

    pub(super) async fn run(mut self) -> Result<(), agent_client_protocol::Error> {
        // Only polled while parked between prompts, so the per-prompt
        // watchdog stays the sole idle authority during a turn and this emit
        // is serialized with every command.
        let mut idle_tick = tokio::time::interval(BETWEEN_PROMPT_IDLE_CHECK_INTERVAL);
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let shared = self.shared.clone();
        let mut completion = shared.adopted_completion_tx.subscribe();
        loop {
            self.acp_session_id =
                self.shared.ingress.current().ok_or_else(|| {
                    acp_internal_error("native session is not established".into())
                })?;
            let cancel_deadline = *shared.cancel_deadline.lock().unwrap();
            // Carried and fallback prompts go first. They wait while an adopted turn is
            // outstanding, since sending now would supersede it; new prompts queue behind them.
            let queued = if shared.adopted_turn_active.load(Ordering::Relaxed) {
                None
            } else {
                self.carried_prompts
                    .pop_front()
                    .or_else(|| self.pending_prompts.pop_front())
            };
            let cmd = match queued {
                Some(prompt) => Some(ClientCmd::Prompt(prompt)),
                None => tokio::select! {
                    biased;
                    outcome = async {
                        completion.wait_for(Option::is_some).await.expect("shared owns the completion sender").clone().unwrap()
                    } => {
                        let parked = self.finish_adopted_turn(outcome).await;
                        shared.adopted_completion_tx.send_replace(None);
                        shared.runner_completion_pending.store(false, Ordering::Release);
                        shared.local_prompt_settled.notify_waiters();
                        if parked {
                            break;
                        }
                        continue;
                    }
                    cmd = self.cmd_rx.recv() => cmd,
                    _ = async {
                        match cancel_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let owner = shared.turns.current();
                        if shared.prompt_in_flight.swap(false, Ordering::Relaxed)
                            && shared.terminal_claim.claim()
                        {
                            self.stand_down_idle_completion();
                            *shared.cancel_deadline.lock().unwrap() = None;
                            shared.publish_terminal(owner, "agent_unresponsive".into(), vec![]).await;
                            break;
                        }
                        *shared.cancel_deadline.lock().unwrap() = None;
                        continue;
                    }
                    _ = idle_tick.tick() => {
                        if self.between_prompt_idle_tick().await {
                            break;
                        }
                        continue;
                    }
                },
            };
            match cmd {
                Some(ClientCmd::Prompt(prompt)) => {
                    // A replacement worker owns it now.
                    if shared.pre_assignment.is_handed_off(prompt.token) {
                        continue;
                    }
                    if shared.adopted_turn_active.load(Ordering::Relaxed)
                        && (!self.carried_prompts.is_empty() || !self.pending_prompts.is_empty())
                    {
                        self.defer_to_carrier(prompt);
                        continue;
                    }
                    if self.run_prompt(prompt).await? {
                        break;
                    }
                }
                Some(ClientCmd::CancelChild {
                    session_id,
                    respond_to,
                }) => {
                    let _ = respond_to.send(self.cancel_child(session_id).await);
                }
                Some(ClientCmd::Cancel { expect, respond_to }) => {
                    // A claimed terminal is already being published, so the
                    // named turn is over even while the tracker still lists it.
                    if expect.is_some() && shared.terminal_claim.claimed() {
                        let _ = respond_to.send(Ok(CancelOutcome::Stale));
                        continue;
                    }
                    if let Some(outcome) = shared.turns.begin_cancel(expect).refusal() {
                        let _ = respond_to.send(Ok(outcome));
                        continue;
                    }
                    let claimed = shared.turns.current();
                    if shared.adopted_turn_active.load(Ordering::Relaxed)
                        && shared.prompt_in_flight.load(Ordering::Relaxed)
                        && !shared.terminal_claim.claimed()
                    {
                        // An unconditional cancel arms first, so a control loss
                        // during the send keeps the deadline; a named one arms
                        // after, so a failed write leaves the turn unescalated.
                        if expect.is_none() {
                            self.request_cancel().await;
                        }
                        if let Err(e) = self.send_cancel_for(expect).await {
                            shared.turns.release_cancel(claimed);
                            let _ = respond_to.send(Err(control_write_failed(&e)));
                            continue;
                        }
                        if expect.is_some() {
                            self.request_cancel().await;
                        }
                        let _ = respond_to.send(Ok(CancelOutcome::Requested));
                        continue;
                    }
                    info!(target: "acp.protocol", "sending session/cancel (no prompt in flight)");
                    // Not `?` for an unconditional cancel: a dead connection is
                    // when the UI most needs the synthetic Stopped below. A named
                    // cancel must not report a frame the runner never got.
                    if let Err(e) = self.send_cancel_for(expect).await {
                        if expect.is_some() {
                            shared.turns.release_cancel(claimed);
                            let _ = respond_to.send(Err(control_write_failed(&e)));
                            continue;
                        }
                        warn!(
                            target: "acp.protocol",
                            error = %e,
                            "session/cancel (no prompt in flight) notification failed; still emitting Stopped"
                        );
                    }
                    if shared.turns.current() == claimed && self.stand_down_idle_completion() {
                        shared
                            .publish_terminal(claimed, "cancelled".into(), vec![])
                            .await;
                    }
                    let _ = respond_to.send(Ok(CancelOutcome::CancelledIdle));
                }
                Some(ClientCmd::ForceStop) => {
                    // The supervisor publishes the terminal here (#1100).
                    info!(target: "acp.protocol", "force-stop requested with no prompt in flight; best-effort cancel only");
                    self.stand_down_idle_completion();
                    if let Err(error) = self.send_cancel().await {
                        debug!(target: "acp.protocol", %error, "cancel notification failed");
                    }
                }
                Some(ClientCmd::SetMode(mode_id)) => self.dispatch_mode(mode_id, false),
                Some(ClientCmd::DeleteSession {
                    acp_session_id,
                    respond_to,
                }) => handle_delete_session_cmd(&self.connection, acp_session_id, respond_to),
                Some(ClientCmd::SetConfigOption {
                    config_id,
                    value,
                    remember,
                }) => self.dispatch_config_option(config_id, value, remember),
                Some(ClientCmd::ResumeBackgroundTailing(launches)) => {
                    self.shared.resume_background_tailing(launches)
                }
                Some(ClientCmd::ResumeTaskTailing(task_ids)) => {
                    self.shared
                        .resume_task_tailing(&self.acp_session_id.0, task_ids)
                        .await
                }
                Some(ClientCmd::ResetSession {
                    text,
                    deadline,
                    respond_to,
                }) => self.reset_session(text, deadline, respond_to).await?,
                #[cfg(test)]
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
                    info!(target: "acp.protocol", "shutdown received, exiting connection loop");
                    break;
                }
            }
        }
        Ok(())
    }

    /// Moves a prompt queued behind the adopted turn to the shared carrier, so a
    /// second restart still sees it. Tokens are per client, so it loses its own.
    fn defer_to_carrier(&mut self, mut prompt: PromptInput) {
        prompt.token = 0;
        let mut deferred: Vec<_> = self.pending_prompts.drain(..).collect();
        deferred.push(prompt);
        if let Err(deferred) = self.carried_prompts.try_extend(deferred) {
            self.pending_prompts.extend(deferred);
        }
    }

    /// Finish the adopted turn, returning whether it must park for a rate limit.
    pub(super) async fn finish_adopted_turn(
        &self,
        outcome: crate::acp::control_protocol::PromptOutcome,
    ) -> bool {
        let shared = &self.shared;
        // A live notification can open the next turn only after this terminal is queued.
        let _admission = shared.aoe.lifecycle_gate.lock().await;
        let owner = shared.turns.current();
        if !shared.adopted_turn_active.swap(false, Ordering::Relaxed)
            || !shared.prompt_in_flight.load(Ordering::Relaxed)
        {
            return false;
        }
        let completion_reason = control_outcome_reason(&outcome);
        let result = prompt_outcome_to_response(outcome);
        let rate_limit = self.completion_rate_limit(&result);
        let parked = rate_limit.is_some();
        let prompt_failed = !parked && result.is_err();
        let claimed = if prompt_failed {
            shared.terminal_claim.claim_failed()
        } else {
            shared.terminal_claim.claim()
        };
        if !claimed {
            return false;
        }
        shared.between_prompt.deactivate();
        *shared.cancel_deadline.lock().unwrap() = None;
        let mut preceding = Vec::new();
        let reason = if let Some(info) = rate_limit {
            preceding.push(Event::RateLimit { info });
            "rate_limited".into()
        } else if let Err(error) = result {
            warn!(target: "acp.protocol", error = ?error, "adopted prompt failed; preserving runner and conversation");
            preceding.push(crate::acp::acp_client::errors::prompt_runtime_error(
                &error,
                crate::session::ErrorEvidenceSource::RunnerCompletion,
            ));
            "prompt_failed".into()
        } else {
            completion_reason.into()
        };
        shared.prompt_in_flight.store(false, Ordering::Release);
        shared.reset_message_dedup();
        shared.publish_terminal(owner, reason, preceding).await;
        parked
    }

    /// Claim an idle terminal without overriding an already-completed turn.
    fn stand_down_idle_completion(&self) -> bool {
        let claimed = self.shared.terminal_claim.claim();
        self.shared
            .adopted_turn_active
            .store(false, Ordering::Relaxed);
        self.shared.between_prompt.deactivate();
        claimed
    }

    /// Returns true when the turn ended on a rate limit: the connection must
    /// then end so the drain loop drops the worker and the reaper can resume it.
    async fn between_prompt_idle_tick(&self) -> bool {
        let shared = &self.shared;
        {
            let _gate = shared.aoe.lifecycle_gate.lock().await;
            for event in shared.aoe.lapsed_events(now_ms()) {
                shared.emit(event).await;
            }
        }
        shared.expire_silent_subagents(now_ms()).await;
        // Before the idle fire resets tracking, after which a new turn may arm.
        let owner = shared.turns.current();
        let Some(cost_seen) = shared.between_prompt.take_idle_fire(
            now_ms(),
            shared.aoe.leases.working(now_ms()),
            shared.subagent_working(now_ms()),
        ) else {
            return false;
        };
        // An adopted turn races the detached resume-idle task for its
        // terminal; state is reset either way.
        let adopted = shared.adopted_turn_active.swap(false, Ordering::Relaxed);
        if adopted && !shared.terminal_claim.claim() {
            return false;
        }
        // The limit arrives as agent text with no prompt error; park like the
        // prompt path so the reaper can resume after the reset (#4373).
        let lone_text_limit = shared
            .agent_turn_text
            .lock()
            .expect("agent turn text mutex poisoned")
            .take_rate_limit();
        let captured = take_rate_limit_from_captured_rejection(
            &shared.rate_limit_rejections,
            crate::time::Timestamp::now(),
        )
        .or(lone_text_limit);
        if let Some(info) = captured {
            info!(
                target: "acp.protocol",
                session = %shared.session_label,
                resets_at = ?info.resets_at,
                "agent-initiated turn ended on a rejected rate-limit window; emitting RateLimit + Stopped"
            );
            shared
                .publish_terminal(
                    owner,
                    "rate_limited".into(),
                    vec![Event::RateLimit { info }],
                )
                .await;
            return true;
        }
        let reason = between_prompt_stop_reason(adopted, cost_seen);
        info!(
            target: "acp.protocol",
            session = %shared.session_label,
            reason,
            "between-prompt idle watchdog: synthesizing Stopped for completed turn"
        );
        shared.publish_terminal(owner, reason.into(), vec![]).await;
        false
    }

    /// Open a fresh session on the live worker for a clear command whose
    /// adapter cannot hand back a durable post-reset id (#2979). The caller's
    /// deadline bounds every request, including queueing time.
    async fn reset_session(
        &mut self,
        text: String,
        deadline: tokio::time::Instant,
        respond_to: oneshot::Sender<ResetSessionOutcome>,
    ) -> Result<(), agent_client_protocol::Error> {
        let label = self.shared.session_label.clone();
        let ingress = self.shared.ingress.clone();
        // No identity transition while an agent callback holds the fence.
        let Ok(transition_guard) = tokio::time::timeout_at(deadline, ingress.fence.write()).await
        else {
            let _ = respond_to.send(ResetSessionOutcome::Failed {
                message: "reset deadline expired while agent callbacks were in flight".into(),
            });
            return Ok(());
        };
        if ingress.has_parked() {
            let _ = respond_to.send(ResetSessionOutcome::Failed {
                message: "an approval is waiting for an answer; resolve it before clearing the conversation".into(),
            });
            return Ok(());
        }
        if self.shared.has_active_subagent() {
            self.shared
                .emit(Event::PromptRejected {
                    reason: "agent_busy".into(),
                    text,
                    attachments: Vec::new(),
                })
                .await;
            let _ = respond_to.send(ResetSessionOutcome::Failed {
                message: "a subagent is still running; wait for it to finish before clearing the conversation".into(),
            });
            return Ok(());
        }
        let work = self.shared.between_prompt.work_state();
        if work.is_busy()
            || !self.shared.bg_tasks.is_empty()
            || self.shared.aoe.leases.any_live(now_ms())
        {
            // Old-session events would be attributed to the new conversation.
            warn!(
                target: "acp.protocol",
                tool_calls_in_flight = work.tool_calls,
                background_agents_in_flight = work.background_agents,
                "conversation reset requested while between-prompt work is in flight; refusing"
            );
            self.shared
                .emit(Event::PromptRejected {
                    reason: "agent_busy".into(),
                    text,
                    attachments: Vec::new(),
                })
                .await;
            let _ = respond_to.send(ResetSessionOutcome::Failed {
                message: "agent work is still in flight; wait for it to finish before clearing the conversation".into(),
            });
            return Ok(());
        }
        info!(
            target: "acp.protocol",
            session = %label,
            old_id = %self.acp_session_id.0,
            "conversation reset: issuing fresh session/new on the live worker"
        );
        let req =
            NewSessionRequest::new(self.agent_cwd.clone()).mcp_servers(self.mcp_servers.clone());
        let connection = self.connection.clone();
        let owner = self.shared.turns.current();
        let generation = ingress.begin();
        drop(transition_guard);
        let result = await_reset_request(deadline, || {
            ordered_session_request(
                &connection,
                &ingress,
                generation,
                req,
                |resp: &NewSessionResponse| resp.session_id.clone(),
                self.control.is_some(),
            )
        })
        .await;
        // A failed reset keeps the old session, so its buffered updates are
        // replayed onto it rather than dropped.
        let commit_guard = ingress.fence.write().await;
        let retained_id = result
            .as_ref()
            .map(|resp| resp.session_id.clone())
            .unwrap_or_else(|_| self.acp_session_id.clone());
        let mut replay = ingress.finish(Some(retained_id.clone()))?;
        if retained_id == self.acp_session_id {
            self.shared.apply_replay(std::mem::take(&mut replay)).await;
        }
        let uncertain = matches!(
            &result,
            Err(ResetRequestError::TimedOut
                | ResetRequestError::Request(SessionRequestError::Unconfirmed(_)))
        );
        let message = match result {
            Ok(new_session) if new_session.session_id.0 != self.acp_session_id.0 => {
                let new_id = new_session.session_id.clone();
                // session/new is the irreversible commit; the loop picks the
                // id back up from the ingress on its next iteration.
                self.session_from_storage = false;
                self.shared.turns.end(owner);
                for event in self.shared.aoe.session_reset() {
                    self.shared.emit(event).await;
                }
                self.shared.settle_discarded().await;
                self.channels = SessionChannels::new(
                    new_session.modes.as_ref(),
                    new_session.config_options.as_deref(),
                );
                info!(
                    target: "acp.protocol",
                    session = %label,
                    new_id = %new_id.0,
                    "conversation reset: session/new succeeded, swapped acp_session_id"
                );
                self.shared.terminal_claim.clear_failed_outcome();
                self.shared.emit(Event::SessionCleared).await;
                self.shared
                    .emit(Event::SessionContextReset {
                        reason: "conversation cleared; the agent started a fresh session".into(),
                    })
                    .await;
                self.shared
                    .emit(Event::AcpSessionAssigned {
                        acp_session_id: new_id.0.to_string(),
                    })
                    .await;
                self.shared.apply_replay(replay).await;
                drop(commit_guard);
                if let Some(modes) = &new_session.modes {
                    self.shared.emit(modes_available_event(modes)).await;
                }
                if let Some(event) = config_options_event(new_session.config_options.clone()) {
                    self.shared.emit(event).await;
                }
                self.reapply_defaults(&new_id, new_session.config_options.as_deref(), deadline)
                    .await;
                self.shared
                    .emit(Event::Stopped {
                        reason: "session_reset".into(),
                        initiator: None,
                    })
                    .await;
                let _ = respond_to.send(ResetSessionOutcome::Reset {
                    new_acp_session_id: new_id.0.to_string(),
                });
                return Ok(());
            }
            // A stale runner answered from its handshake cache.
            Ok(_) => "the worker replayed the existing session \
                 instead of creating a fresh one; restart the \
                 structured view worker to clear context"
                .to_string(),
            Err(ResetRequestError::Request(error)) => {
                let error = error.into_acp_error();
                warn!(target: "acp.protocol", ?error, "session/new request failed");
                format!(
                    "session/new failed: {}",
                    super::super::errors::public_error_message(&error)
                )
            }
            Err(ResetRequestError::ExpiredBeforeRequest) => {
                "reset deadline expired before sending session/new".to_string()
            }
            Err(ResetRequestError::TimedOut) => {
                "agent did not answer session/new before the reset deadline".to_string()
            }
        };
        warn!(target: "acp.protocol", session = %label, "conversation reset failed: {message}");
        // Replaying buffered updates can start the turn this terminal closes.
        let retained_owner = self.shared.turns.current();
        if retained_owner.is_some() && !self.shared.adopted_turn_active.load(Ordering::Relaxed) {
            self.shared.between_prompt.deactivate();
        }
        self.shared
            .publish_terminal(
                retained_owner,
                "session_reset_failed".into(),
                vec![Event::PromptRuntimeError {
                    message: message.clone(),
                    evidence: Some(crate::session::OperationErrorEvidence::new(
                        crate::session::ErrorEvidenceSource::LocalPromptResult,
                        crate::session::ErrorOperation::ContextReset,
                    )),
                }],
            )
            .await;
        let outcome = if uncertain {
            ResetSessionOutcome::Unknown { message }
        } else {
            ResetSessionOutcome::Failed { message }
        };
        let _ = respond_to.send(outcome);
        Ok(())
    }

    /// The fresh session starts on adapter defaults, so the model, effort and
    /// mode and model_config picks are re-sent, best-effort, within the reset
    /// deadline. The model goes first because a switch rebuilds the option
    /// set the effort and the toggles are resolved from.
    async fn reapply_defaults(
        &self,
        new_id: &SessionId,
        options: Option<&[SessionConfigOption]>,
        deadline: tokio::time::Instant,
    ) {
        let mut effort_id = options.and_then(thought_level_config_id);
        let mut toggles = options.map(model_config_values).unwrap_or_default();
        if let (Some(model), Some(option)) = (
            self.default_model.as_deref(),
            options.and_then(model_option),
        ) {
            if !option.is_current(model) {
                let config_id = SessionConfigId::new(option.id.clone());
                match self
                    .reset_set_option(new_id, config_id, model, deadline)
                    .await
                {
                    Some(Ok(options)) => {
                        effort_id = thought_level_config_id(&options);
                        toggles = model_config_values(&options);
                    }
                    Some(Err(reason)) => {
                        let event = config_option_failure_event(
                            option.id,
                            model.to_string(),
                            reason,
                            ConfigOptionDispatchPurpose::Generic,
                        );
                        self.shared.emit(event).await;
                    }
                    None => return,
                }
            }
        }
        for (value, config_id) in [
            (self.default_effort.as_deref(), effort_id),
            (
                self.default_mode.as_deref(),
                options.and_then(mode_config_id),
            ),
        ] {
            let (Some(value), Some(config_id)) = (value, config_id) else {
                debug!(
                    "post-reset config option skipped: no configured value or matching option id"
                );
                continue;
            };
            if self
                .reset_set_option(new_id, config_id, value, deadline)
                .await
                .is_none()
            {
                return;
            }
        }
        for (id, value) in &self.default_model_config {
            if toggles.get(id).is_none_or(|current| current == value) {
                continue;
            }
            match self
                .reset_set_option(new_id, SessionConfigId::new(id.clone()), value, deadline)
                .await
            {
                Some(Ok(options)) => toggles = model_config_values(&options),
                Some(Err(reason)) => {
                    debug!(target: "acp.protocol", "post-reset {id} rejected: {reason}")
                }
                None => return,
            }
        }
    }

    /// The agent's option list or rejection reason; `None` once the reset
    /// deadline passes, which skips the remaining defaults.
    async fn reset_set_option(
        &self,
        new_id: &SessionId,
        config_id: SessionConfigId,
        value: &str,
        deadline: tokio::time::Instant,
    ) -> Option<Result<Vec<SessionConfigOption>, String>> {
        let label = &self.shared.session_label;
        let request = || {
            self.connection
                .send_request(SetSessionConfigOptionRequest::new(
                    new_id.clone(),
                    config_id,
                    SessionConfigValueId::new(value.to_string()),
                ))
                .block_task()
        };
        match await_reset_request(deadline, request).await {
            Ok(resp) => {
                if let Some(event) = config_options_event(Some(resp.config_options.clone())) {
                    self.shared.emit(event).await;
                }
                Some(Ok(resp.config_options))
            }
            Err(ResetRequestError::Request(e)) => {
                warn!(
                    target: "acp.protocol",
                    session = %label,
                    value,
                    "re-applying structured view default after reset failed: {e}"
                );
                Some(Err(e.to_string()))
            }
            Err(ResetRequestError::ExpiredBeforeRequest | ResetRequestError::TimedOut) => {
                warn!(
                    target: "acp.protocol",
                    session = %label,
                    value,
                    timeout_secs = SESSION_RESET_IN_TASK_TIMEOUT.as_secs(),
                    "post-reset config re-application timed out; skipping remaining defaults"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::session_identity::{RequestPolicy, SessionIngress};
    use agent_client_protocol::{ByteStreams, Client};
    use futures_util::FutureExt as _;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Mutex;
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    #[tokio::test]
    async fn reset_write_fence_releases_or_expires_with_an_actual_read_admission() {
        for expire in [false, true] {
            let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
            let (mut agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
            let received = Arc::new(Mutex::new(Vec::new()));
            let received_frames = received.clone();
            let agent = tokio::spawn(async move {
                let mut lines = BufReader::new(agent_read).lines();
                let mut new_sessions = 0;
                while let Some(line) = lines.next_line().await.unwrap() {
                    let message: serde_json::Value = serde_json::from_str(&line).unwrap();
                    received_frames.lock().await.push(message.clone());
                    assert_eq!(message["method"], "session/new");
                    let session_id = if new_sessions == 0 {
                        "s-fence-reset".to_string()
                    } else {
                        format!("s-fence-reset-reset-{new_sessions}")
                    };
                    new_sessions += 1;
                    let response = serde_json::json!({
                        "jsonrpc":"2.0","id":message["id"],"result":{"sessionId":session_id}
                    })
                    .to_string();
                    agent_write.write_all(response.as_bytes()).await.unwrap();
                    agent_write.write_all(b"\n").await.unwrap();
                    agent_write.flush().await.unwrap();
                }
            });
            let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
            tokio::time::timeout(Duration::from_secs(10), Client.v1().name("reset-fence-test").connect_with(
                transport,
                move |connection: ConnectionTo<Agent>| async move {
                    let cwd = tempfile::tempdir().unwrap();
                    let (event_tx, mut event_rx) = mpsc::channel(64);
                    let (lifecycle_tx, lifecycle_rx) = mpsc::channel(128);
                    let (_cmd_tx, cmd_rx) = mpsc::channel(1);
                    let ingress = Arc::new(SessionIngress::default());
                    let shared = Arc::new(Shared::new(
                        event_tx,
                        "reset-fence-test".into(),
                        &crate::acp::agent_profiles::GEMINI,
                        lifecycle_tx,
                        Arc::new(crate::acp::acp_client::SessionState::default()),
                        Arc::new(AtomicBool::new(false)),
                        None,
                        ingress.clone(),
                        None,
                        Arc::new(super::super::PreAssignment::new(false)),
                    ));
                    let initial = connection.send_request(NewSessionRequest::new(cwd.path().to_path_buf()))
                        .block_task().await?;
                    let old = initial.session_id;
                    assert_eq!(old.0.as_ref(), "s-fence-reset");
                    shared.commit_session(old.clone()).await?;
                    assert!(matches!(event_rx.recv().await,
                        Some(Event::AcpSessionAssigned { acp_session_id }) if acp_session_id == "s-fence-reset"));
                    let mut session = Session {
                        connection,
                        shared,
                        control: None,
                        acp_session_id: old.clone(),
                        session_from_storage: false,
                        channels: SessionChannels::default(),
                        steering_capable: false,
                        close_capable: false,
                        source_profile: None,
                        default_effort: None,
                        default_model_config: Default::default(),
                        default_mode: None,
                        default_model: None,
                        agent_cwd: cwd.path().to_path_buf(),
                        mcp_servers: Vec::new(),
                        cmd_rx,
                        lifecycle_rx,
                        pending_prompts: VecDeque::new(),
                        carried_prompts: super::CarriedPrompts::default(),
                    };
                    let notification = || serde_json::from_value(serde_json::json!({
                        "sessionId":"s-fence-reset","update":{
                            "sessionUpdate":"agent_message_chunk",
                            "content":{"type":"text","text":"non-parked progress"}
                        }
                    })).unwrap();
                    let mut held = Some(ingress.request(&old, RequestPolicy::ParentOnly).await?);
                    assert!(!ingress.has_parked());
                    drop(ingress.request(&old, RequestPolicy::ParentOnly)
                        .now_or_never().expect("admitted callbacks share progress")?);
                    drop(ingress.notification(notification(), None)
                        .now_or_never().expect("old-session progress shares admission")?
                        .expect("old-session notification admitted"));
                    if expire {
                        tokio::time::pause();
                    }
                    let bound = if expire { Duration::from_millis(100) } else { Duration::from_secs(10) };
                    let (respond_to, response) = oneshot::channel();
                    {
                        let reset = session.reset_session(
                            "/clear".into(), tokio::time::Instant::now() + bound, respond_to,
                        );
                        tokio::pin!(reset);
                        assert!(futures_util::poll!(reset.as_mut()).is_pending());
                        assert_eq!(ingress.current(), Some(old.clone()));
                        assert_eq!(received.lock().await.len(), 1);
                        assert!(matches!(event_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
                        let mut later = std::pin::pin!(ingress.request(&old, RequestPolicy::ParentOnly));
                        assert!(futures_util::poll!(later.as_mut()).is_pending());
                        if expire {
                            tokio::time::advance(bound).await;
                            reset.as_mut().await?;
                            tokio::time::resume();
                            assert!(matches!(response.await.unwrap(),
                                ResetSessionOutcome::Failed { message }
                                if message == "reset deadline expired while agent callbacks were in flight"));
                            assert!(held.is_some());
                            drop(later.as_mut().await?);
                            drop(ingress.notification(notification(), None)
                                .now_or_never().expect("expired writer releases notification progress")?
                                .expect("original notification remains admitted"));
                            assert_eq!(ingress.current(), Some(old.clone()));
                            assert_eq!(received.lock().await.len(), 1);
                            assert!(matches!(event_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
                        } else {
                            drop(held.take());
                            let (reset_result, later_result) = futures_util::join!(reset.as_mut(), later.as_mut());
                            reset_result?;
                            assert!(matches!(response.await.unwrap(),
                                ResetSessionOutcome::Reset { new_acp_session_id }
                                if new_acp_session_id == "s-fence-reset-reset-1"));
                            let stale = later_result.map(|_| ()).unwrap_err();
                            assert_eq!(stale.message, "sessionId does not identify the active native session");
                        }
                    }
                    drop(held.take());
                    if expire {
                        let (respond_to, response) = oneshot::channel();
                        session.reset_session(
                            "/clear".into(), tokio::time::Instant::now() + Duration::from_secs(10), respond_to,
                        ).await?;
                        assert!(matches!(response.await.unwrap(),
                            ResetSessionOutcome::Reset { new_acp_session_id }
                            if new_acp_session_id == "s-fence-reset-reset-1"));
                    }
                    let fresh = SessionId::new("s-fence-reset-reset-1");
                    assert_eq!(ingress.current(), Some(fresh.clone()));
                    drop(ingress.request(&fresh, RequestPolicy::ParentOnly).await?);
                    let mut events = Vec::new();
                    while let Ok(event) = event_rx.try_recv() {
                        events.push(event);
                    }
                    assert!(matches!(events.as_slice(), [
                        Event::SessionCleared,
                        Event::SessionContextReset { .. },
                        Event::AcpSessionAssigned { acp_session_id },
                        Event::Stopped { reason, .. },
                    ] if acp_session_id == "s-fence-reset-reset-1" && reason == "session_reset"), "{events:?}");
                    let received = received.lock().await;
                    assert_eq!(received.len(), 2);
                    assert!(received.iter().all(|frame| frame["method"] == "session/new"));
                    assert_ne!(received[0]["id"], received[1]["id"]);
                    Ok(())
                },
            )).await.expect("real reset fixture completes").expect("SDK connection completes");
            agent.abort();
            let _ = agent.await;
        }
    }
}
