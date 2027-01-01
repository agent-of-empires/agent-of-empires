//! One in-flight prompt: driving `session/prompt` concurrently with commands,
//! lifecycle signals, the silent-orphan and cancel-escalation watchdogs, and
//! mid-turn steering.

use crate::acp::state::{AcpConnectionSource, Event, RateLimitInfo, TurnIdentity};
use agent_client_protocol::v1::schema::{ContentBlock, PromptRequest, PromptResponse, StopReason};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::{Instant, Sleep};
use tracing::{info, trace, warn};

use super::command_loop::control_write_failed;
use super::command_loop::{
    current_effect, current_effect_wait, publish_scoped, require_operation, scoped_sender, Session,
};
use super::notifications::now_ms;
use super::CANCEL_ESCALATION_GRACE;
use crate::acp::acp_client::commands::{
    ClientCmd, ForceStopOutcome, QueuedClientCmd, QueuedPrompt,
};
use crate::acp::acp_client::control::{
    is_raw_end_turn, prompt_outcome_to_response, ControlPromptResult, PromptDispatch,
};
use crate::acp::acp_client::delete::handle_delete_session_cmd;
use crate::acp::acp_client::errors::{acp_internal_error, prompt_runtime_error, AcpError};
use crate::acp::acp_client::lifecycle::{LifecycleSignal, OffProtocolWorkKind};
use crate::acp::acp_client::opencode::recover_opencode_prompt_error;
use crate::acp::acp_client::rate_limit::{
    classify_rate_limit_error, clear_captured_rejections, turn_error_limit,
};
use crate::acp::acp_client::reset::ResetSessionOutcome;
use crate::acp::acp_client::session_identity::{ordered_native_request, OrderedRequestResult};
use crate::acp::acp_client::steer::{SteerOutcome, SteerRequest};
use crate::acp::acp_client::turns::CancelOutcome;
use crate::acp::acp_client::watchdog::{
    silent_orphan_check_interval, silent_orphan_fast_grace, silent_orphan_grace,
    terminal_stop_reason, SilentOrphanWatchdog, SilentOrphanWatchdogConfig,
    OFF_PROTOCOL_WORK_GRACE_FLOOR,
};
use crate::acp::control_protocol::NativePromptCompletionEvidence;
use crate::acp::establishment::{NativeOperationCorrelation, NativeRequestContext};
use crate::acp::event_sender::EventSender;
use crate::acp::protocol::AcpOriginalRequestResult;
use crate::acp::provider_switch::PromptResponseEvidence;

type AcpResult<T> = Result<T, agent_client_protocol::Error>;
type PromptResult = OrderedRequestResult<PromptResponse>;
/// The result, the runner's evidence, and whether its raw stop reason was `end_turn`.
type PromptFut = Pin<
    Box<
        dyn Future<
                Output = (
                    PromptResult,
                    Option<Box<NativePromptCompletionEvidence>>,
                    bool,
                ),
            > + Send,
    >,
>;
type SteerFut =
    Pin<Box<dyn Future<Output = (QueuedPrompt, OrderedRequestResult<serde_json::Value>)> + Send>>;

async fn initial_prompt_cancelled(cancellation: Option<&tokio_util::sync::CancellationToken>) {
    match cancellation {
        Some(cancellation) => cancellation.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

struct LocalPromptScope {
    shared: std::sync::Arc<super::notifications::Shared>,
    epoch: u64,
    terminal_epoch: u64,
    correlation: Option<NativeOperationCorrelation>,
}

impl Drop for LocalPromptScope {
    fn drop(&mut self) {
        {
            let mut window = self
                .shared
                .connection_state
                .native_prompt_window
                .lock()
                .unwrap();
            if window
                .as_ref()
                .is_some_and(|window| window.epoch == self.epoch)
            {
                window.take();
            }
        }
        self.shared
            .terminal_claim
            .with_current_epoch(self.terminal_epoch, || {
                self.shared.prompt_in_flight.store(false, Ordering::Release);
                self.shared.local_prompt_settled.notify_waiters();
                self.shared
                    .connection_state
                    .finish_initial_prompt_operation(self.correlation);
            });
    }
}

#[cfg(any(test, debug_assertions))]
pub struct SelectProbe {
    pub(super) gate: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub(super) armed: bool,
    pub(super) winner: Option<tokio::sync::oneshot::Sender<bool>>,
}

#[cfg(any(test, debug_assertions))]
tokio::task_local! {
    // Scoped to this connection future, not inherited by spawned tasks.
    pub static SELECT_PROBE: std::cell::RefCell<SelectProbe>;
}

#[cfg(any(test, debug_assertions))]
fn observe_select_win(command: bool) {
    _ = SELECT_PROBE.try_with(|probe| {
        let mut probe = probe.borrow_mut();
        if probe.armed {
            if let Some(winner) = probe.winner.take() {
                winner
                    .send(command)
                    .expect("the test is waiting for the selected command");
            }
        }
    });
}

pub(super) const AUTHORITY_RECHECK: Duration = Duration::from_millis(10);

enum ShutdownAuthority {
    Current,
    Busy,
    Refused,
}

fn shutdown_authority(
    scope: Option<&NativeRequestContext>,
    native: bool,
    continue_turn: bool,
) -> ShutdownAuthority {
    match scope {
        Some(scope) => match if continue_turn {
            scope.try_turn_continuation_guard()
        } else {
            scope.try_effect_guard()
        } {
            Ok(_) => ShutdownAuthority::Current,
            Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => {
                ShutdownAuthority::Busy
            }
            Err(_) => ShutdownAuthority::Refused,
        },
        None if native => ShutdownAuthority::Refused,
        None => ShutdownAuthority::Current,
    }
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
    connection_lost: bool,
    result_observed: bool,
    /// What the adapter reported; `None` when no `PromptResponse` arrived.
    agent_stop_reason: Option<StopReason>,
    rejected: bool,
    raw_end_turn: bool,
    prompt_response: Option<PromptResponseEvidence>,
}

struct Turn {
    epoch: u64,
    terminal_epoch: u64,
    scope: Option<NativeRequestContext>,
    correlation: Option<NativeOperationCorrelation>,
    stop_scope: Option<NativeRequestContext>,
    exact_stop_submitted: bool,
    sender: EventSender,
    result_current: bool,
    native_output_uncertain: bool,
    identity: TurnIdentity,
    flags: TurnFlags,
    preceding: Vec<Event>,
    retry_text: String,
    retry_attachments: Vec<crate::daemon::PromptAttachmentRef>,
    watchdog: SilentOrphanWatchdog,
    cfg: SilentOrphanWatchdogConfig,
    orphan_check_enabled: bool,
    orphan_check_period: Duration,
    orphan_check: Pin<Box<Sleep>>,
    cancel_grace: Pin<Box<Sleep>>,
    steer_fut: Option<SteerFut>,
    steer_backlog: VecDeque<QueuedPrompt>,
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

    fn require_stop_operation(
        &self,
        scope: &Option<NativeRequestContext>,
        correlation: Option<NativeOperationCorrelation>,
        native: bool,
    ) -> AcpResult<()> {
        require_operation(scope, correlation, native)?;
        if native
            && !scope
                .as_ref()
                .zip(self.scope.as_ref())
                .is_some_and(|(command, original)| command.continues_turn(original))
        {
            return Err(acp_internal_error(
                "NotIssued: stop belongs to a different Native turn owner or choice".into(),
            ));
        }
        Ok(())
    }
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
    async fn settle_initial_prompt(
        &self,
        scope: &Option<NativeRequestContext>,
        correlation: Option<NativeOperationCorrelation>,
        admitted: bool,
    ) {
        let event = Event::Stopped {
            reason: "user_stopped".into(),
            initiator: None,
            prompt_response: None,
        };
        if admitted {
            let native = self.control.is_some();
            let sender = scoped_sender(&self.shared, native, scope);
            publish_scoped(&self.shared, native, scope, &sender, event, true).await;
        } else {
            _ = self
                .shared
                .event_tx
                .with_metadata(crate::acp::event_sender::EventMetadata::host(&event))
                .send(event)
                .await;
        }
        self.shared
            .connection_state
            .finish_initial_prompt_operation(correlation);
    }

    async fn reject_prompt_not_issued(
        &self,
        message: String,
        scope: &Option<NativeRequestContext>,
    ) {
        let native = self.control.is_some();
        let sender = scoped_sender(&self.shared, native, scope);
        for event in [
            Event::PromptRuntimeError {
                message,
                evidence: Some(crate::session::OperationErrorEvidence::new(
                    crate::session::ErrorEvidenceSource::LocalPromptResult,
                    crate::session::ErrorOperation::Prompt,
                )),
                native_subject: None,
            },
            Event::Stopped {
                reason: "prompt_failed".into(),
                initiator: None,
                prompt_response: None,
            },
        ] {
            publish_scoped(&self.shared, native, scope, &sender, event, true).await;
        }
    }
    /// Runs one operation. A connection-loss event is itself terminal; it does
    /// not manufacture a second `Stopped` or a peer prompt failure.
    pub(super) async fn run_prompt(&mut self, prompt: QueuedPrompt) -> AcpResult<bool> {
        let QueuedPrompt {
            input,
            scope,
            correlation,
        } = prompt;
        let retry_text = input.text();
        let super::super::commands::PromptInput {
            blocks,
            attachments,
            validation_origin,
            ..
        } = input;
        // Read at admission, when the session id is the one the prompt goes to.
        let native_session_id = validation_origin.map(|_| self.acp_session_id.0.to_string());
        let shared = self.shared.clone();
        let native = self.control.is_some();
        let cancellation = shared
            .connection_state
            .initial_prompt_cancellation(correlation);

        if let Err(error) = require_operation(&scope, correlation, native) {
            self.reject_prompt_not_issued(error.to_string(), &scope)
                .await;
            return Ok(false);
        }
        let sender = scoped_sender(&shared, native, &scope);
        let (started, journaled) = if native {
            let permit = tokio::select! {
                biased;
                _ = initial_prompt_cancelled(cancellation.as_ref()) => {
                    self.settle_initial_prompt(&scope, correlation, false).await;
                    return Ok(false);
                }
                permit = sender.reserve() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return Ok(false),
                },
            };
            let (confirmation, journaled) = tokio::sync::oneshot::channel();
            (Some((permit, confirmation)), Some(journaled))
        } else {
            (None, None)
        };

        #[cfg(any(test, debug_assertions))]
        {
            let gate = shared
                .connection_state
                .test_prompt_admission
                .lock()
                .unwrap()
                .take();
            if let Some((entered, release)) = gate {
                _ = entered.send(());
                tokio::select! {
                    biased;
                    _ = initial_prompt_cancelled(cancellation.as_ref()) => {
                        self.settle_initial_prompt(&scope, correlation, false).await;
                        return Ok(false);
                    }
                    _ = shared.connection_state.wait_callback_end() => return Ok(false),
                    _ = release => {}
                }
            }
        }

        let publication = shared.state.publication.lock().await;
        let admission = tokio::select! {
            biased;
            _ = initial_prompt_cancelled(cancellation.as_ref()) => {
                drop(publication);
                self.settle_initial_prompt(&scope, correlation, false).await;
                return Ok(false);
            }
            admitted = current_effect_wait(scope.as_ref(), native, &shared.connection_state, || {
                let _admission = shared
                    .connection_state
                    .admission
                    .lock()
                    .expect("connection admission lock");
                if shared.connection_state.loss().is_some() || shared.connection_state.is_stopping()
                {
                    return None;
                }
                if cancellation.as_ref().is_some_and(|cancellation| cancellation.is_cancelled()) {
                    return None;
                }

                if let Some(control) = self.control.as_ref() {
                    control.supersede_adopted_turn();
                }
                shared.reset_message_dedup();
                shared.seed_user_replay.store(false, Ordering::Relaxed);
                shared.end_history_replay();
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
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                        .trim()
                        .to_owned(),
                    0,
                );
                let terminal_epoch = shared.terminal_claim.begin_turn();
                *shared.cancel_deadline.lock().unwrap() = None;
                shared.forget_windows();
                shared.note_window_turn_start(now_ms());
                shared.prompt_in_flight.store(true, Ordering::Release);
                if !native || !shared.ingress.autonomous_negotiated() {
                    shared.between_prompt.reset_for_prompt(native);
                    *shared.native_idle.lock().unwrap() = Default::default();
                }
                *shared.turn_error.lock().expect("turn error mutex poisoned") = None;
                let epoch = shared.prompt_epoch.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some((started, confirmation)) = started {
                    started.send_logical_admission(confirmation);
                }
                Some((epoch, terminal_epoch))
            }) => admitted,
        };
        drop(publication);

        let (epoch, terminal_epoch) = match admission {
            Ok(Some(admitted)) => admitted,
            Ok(None) => {
                if cancellation
                    .as_ref()
                    .is_some_and(|cancellation| cancellation.is_cancelled())
                {
                    self.settle_initial_prompt(&scope, correlation, false).await;
                }
                return Ok(false);
            }
            Err(error) => {
                self.reject_prompt_not_issued(error.to_string(), &scope)
                    .await;
                return Ok(false);
            }
        };

        // Installed immediately after the infallible synchronous admission block.
        // Every later return, including SDK/control failure, releases this slot.
        let _local_scope = LocalPromptScope {
            shared: shared.clone(),
            epoch,
            terminal_epoch,
            correlation,
        };
        while self.lifecycle_rx.try_recv().is_ok() {}

        let base_grace = silent_orphan_grace(
            self.source_profile.as_deref(),
            shared.profile.silent_orphan_grace_floor,
        );
        let orphan_check_period = silent_orphan_check_interval();
        let identity = shared.turns.begin();
        if !publish_scoped(
            &shared,
            native,
            &scope,
            &sender,
            Event::TurnStarted {
                generation: identity.generation,
                ordinal: identity.ordinal,
            },
            true,
        )
        .await
        {
            shared.turns.end(Some(identity));
            return Ok(false);
        }
        let mut turn = Turn {
            identity,
            epoch,
            terminal_epoch,
            scope: scope.clone(),
            correlation,
            stop_scope: None,
            exact_stop_submitted: false,
            sender,
            result_current: true,
            native_output_uncertain: false,
            flags: TurnFlags::default(),
            preceding: Vec::new(),
            retry_text,
            retry_attachments: attachments,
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
            .state
            .prompt_candidate
            .lock()
            .expect("prompt candidate mutex poisoned") = None;
        shared
            .state
            .prompt_candidate_invalidated
            .store(false, Ordering::Release);
        let candidate =
            validation_origin
                .zip(native_session_id)
                .map(|(origin, native_session_id)| PromptDispatch {
                    origin,
                    native_session_id,
                    turn: identity,
                });
        if let Some(journaled) = journaled {
            let durable = tokio::select! {
                biased;
                _ = initial_prompt_cancelled(cancellation.as_ref()) => {
                    self.settle_initial_prompt(&scope, correlation, true).await;
                    return Ok(false);
                }
                _ = shared.connection_state.wait_callback_end() => false,
                result = journaled => matches!(result, Ok(true)),
            };
            if !durable {
                if let Some(observation) = shared.connection_state.loss() {
                    self.on_prompt_result(&mut turn, PromptResult::Unavailable(observation), None)
                        .await?;
                    if turn.flags.connection_lost {
                        return Ok(false);
                    }
                } else if shared.connection_state.is_stopping() {
                    turn.flags.shutdown = true;
                } else {
                    self.on_prompt_result(&mut turn, PromptResult::Refused(acp_internal_error(
                        "local prompt admission was not durably journaled; Native request was not issued".into(),
                    )), None).await?;
                }
                return Ok(self.finish_turn(turn, prompt_started_at_ms).await);
            }
        }
        if cancellation
            .as_ref()
            .is_some_and(|cancellation| cancellation.is_cancelled())
        {
            self.settle_initial_prompt(&scope, correlation, true).await;
            return Ok(false);
        }
        if let Some((correlation, origin)) =
            correlation.zip(scope.as_ref().and_then(NativeRequestContext::origin))
        {
            *shared.connection_state.native_prompt_window.lock().unwrap() =
                Some(super::NativePromptWindow {
                    epoch,
                    correlation,
                    origin,
                    id: None,
                });
        }
        let mut prompt_fut = self
            .send_prompt(blocks, scope, correlation, candidate)
            .await;
        if cancellation
            .as_ref()
            .is_some_and(|cancellation| cancellation.is_cancelled())
            && !shared.connection_state.initial_prompt_issued(correlation)
        {
            self.settle_initial_prompt(&turn.scope, correlation, true)
                .await;
            return Ok(false);
        }
        let simulate_orphan = !native && simulate_orphan(&shared.session_label);

        loop {
            #[cfg(any(test, debug_assertions))]
            self.select_probe_gate().await;

            let flow = tokio::select! {
                biased;
                (result, evidence, raw_end_turn) = &mut prompt_fut, if !simulate_orphan => {
                    turn.flags.raw_end_turn = raw_end_turn;
                    self.on_prompt_result(&mut turn, result, evidence).await?
                }
                observation = shared.connection_state.wait_ordered_unavailable() => {
                    self.on_prompt_result(
                        &mut turn,
                        PromptResult::Unavailable(observation),
                        None,
                    ).await?
                }
                command = self.cmd_rx.recv() => {
                    #[cfg(any(test, debug_assertions))]
                    observe_select_win(true);
                    self.on_command(&mut turn, command).await?
                }
                _ = turn.cancel_grace.as_mut(),
                    if turn.flags.cancelling
                        && shared.connection_state.loss().is_none() =>
                {
                    match shutdown_authority(
                        turn.stop_scope.as_ref().or(turn.scope.as_ref()),
                        native,
                        turn.stop_scope.is_some(),
                    ) {
                        ShutdownAuthority::Current => {
                            turn.flags.agent_unresponsive = true;
                            turn.flags.shutdown = true;
                            Flow::Break
                        }
                        ShutdownAuthority::Busy => {
                            #[cfg(any(test, debug_assertions))]
                            if let Some(entered) = shared.connection_state
                                .test_prompt_admission_busy.lock().unwrap().take()
                            {
                                _ = entered.send(());
                            }
                            turn.cancel_grace.as_mut().reset(Instant::now() + AUTHORITY_RECHECK);
                            Flow::Continue
                        }
                        ShutdownAuthority::Refused => {
                            // Business refusal does not release the original result waiter.
                            turn.flags.cancelling = false;
                            Flow::Continue
                        }
                    }
                }
                envelope = self.lifecycle_rx.recv() => {
                    #[cfg(any(test, debug_assertions))]
                    observe_select_win(false);
                    match envelope {
                        Some(envelope)
                            if envelope.epoch == turn.epoch
                                && shared.connection_state.loss().is_none() =>
                        {
                            turn.apply(envelope.signal);
                        }
                        Some(envelope) => trace!(
                            target: "acp.protocol",
                            envelope_epoch = envelope.epoch,
                            current_epoch = turn.epoch,
                            "discarding stale lifecycle envelope across prompt boundary"
                        ),
                        None => {}
                    }
                    Flow::Continue
                }
                _ = turn.orphan_check.as_mut(),
                    if turn.orphan_check_enabled
                        && !turn.flags.cancelling
                        && !turn.flags.orphan_cancel_sent
                        && shared.connection_state.loss().is_none() =>
                {
                    self.on_orphan_check(&mut turn).await
                }
                (prompt, result) = async {
                    turn.steer_fut
                        .as_mut()
                        .expect("guarded by the arm condition")
                        .await
                }, if turn.steer_fut.is_some() => {

                    self.on_steer_result(&mut turn, prompt, result).await;
                    Flow::Continue
                }
            };

            if let Flow::Break = flow {
                break;
            }
        }

        if turn.flags.connection_lost {
            return Ok(false);
        }
        Ok(self.finish_turn(turn, prompt_started_at_ms).await)
    }

    async fn send_prompt(
        &self,
        blocks: Vec<ContentBlock>,
        scope: Option<NativeRequestContext>,
        correlation: Option<NativeOperationCorrelation>,
        candidate: Option<PromptDispatch>,
    ) -> PromptFut {
        if let Err(error) = require_operation(&scope, correlation, self.control.is_some()) {
            return Box::pin(std::future::ready((
                PromptResult::Refused(error),
                None,
                false,
            )));
        }

        let request = PromptRequest::new(self.acp_session_id.clone(), blocks);
        let Some(control) = self.control.as_ref() else {
            let request = ordered_native_request(
                &self.connection,
                &self.shared.connection_state,
                scope,
                request,
            );
            return Box::pin(async move {
                let result = match request {
                    Ok(request) => request.wait().await,
                    Err(AcpError::ConnectionUnavailable(observation)) => {
                        PromptResult::Unavailable(observation)
                    }
                    Err(error) => PromptResult::Refused(acp_internal_error(error.to_string())),
                };
                (result, None, false)
            });
        };

        let Some(context) = scope else {
            return Box::pin(std::future::ready((
                PromptResult::Refused(acp_internal_error(
                    "NotIssued: native prompt requires retained request context".into(),
                )),
                None,
                false,
            )));
        };

        let params = match serde_json::to_value(request) {
            Ok(params) => params,
            Err(error) => {
                return Box::pin(std::future::ready((
                    PromptResult::Refused(acp_internal_error(format!(
                        "serialize prompt params: {error}"
                    ))),
                    None,
                    false,
                )));
            }
        };
        let state = self.shared.connection_state.clone();
        let receiver = control.prompt(params, context.scope, candidate).await;

        Box::pin(async move {
            match receiver {
                Ok(receiver) => match receiver.await {
                    Ok(ControlPromptResult::Outcome {
                        outcome: crate::acp::control_protocol::PromptOutcome::Aborted,
                        evidence,
                    }) => (PromptResult::Abandoned, evidence, false),
                    Ok(ControlPromptResult::Outcome { outcome, evidence }) => {
                        let raw_end_turn = is_raw_end_turn(&outcome);
                        (
                            PromptResult::Correlated(prompt_outcome_to_response(outcome)),
                            evidence,
                            raw_end_turn,
                        )
                    }
                    Ok(ControlPromptResult::NativeLost) => (
                        PromptResult::Unavailable(
                            state.loss().expect("ordered native loss observed"),
                        ),
                        None,
                        false,
                    ),
                    Err(_) if state.loss().is_some() => (
                        PromptResult::Unavailable(state.loss().expect("control loss observed")),
                        None,
                        false,
                    ),
                    Err(_) => (PromptResult::Abandoned, None, false),
                },
                Err(AcpError::ConnectionUnavailable(observation)) => {
                    (PromptResult::Unavailable(observation), None, false)
                }
                Err(error) => (
                    PromptResult::Refused(acp_internal_error(error.to_string())),
                    None,
                    false,
                ),
            }
        })
    }

    #[cfg(any(test, debug_assertions))]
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

    async fn on_prompt_result(
        &mut self,
        turn: &mut Turn,
        result: PromptResult,
        evidence: Option<Box<NativePromptCompletionEvidence>>,
    ) -> AcpResult<Flow> {
        let native = self.control.is_some();
        turn.flags.result_observed = !matches!(&result, PromptResult::Unavailable(_));

        let native_correlated = matches!(&result, PromptResult::Correlated(_));
        let evidence_matches = evidence.as_ref().is_some_and(|evidence| {
            turn.scope.as_ref().is_some_and(|context| {
                evidence.scope == context.scope
                    && context.origin() == Some(evidence.origin)
                    && evidence.scope.correlation() == turn.correlation
                    && turn.correlation.is_some()
            })
        });

        if native {
            turn.result_current = native_correlated && evidence_matches;
            if turn.result_current {
                let evidence = evidence.as_ref().expect("matching Native evidence");
                turn.native_output_uncertain = evidence.uncertain_output;
                turn.sender.set_native_completion(evidence);
            }
            if !turn.result_current {
                turn.sender = turn.sender.historical();
            }
        }
        let now = crate::time::Timestamp::now();
        let original_signals = if native && native_correlated && evidence_matches {
            self.shared.ingress.take_original_turn_signals(
                evidence.as_deref().expect("matching Native evidence"),
                now,
            )
        } else {
            Default::default()
        };

        let (result, correlated) = match result {
            PromptResult::Correlated(result) => {
                if !native || evidence_matches {
                    turn.sender = turn.sender.with_outcome(if result.is_ok() {
                        AcpOriginalRequestResult::Succeeded
                    } else {
                        AcpOriginalRequestResult::Failed
                    });
                }
                (result, true)
            }
            PromptResult::Refused(error) => (Err(error), false),
            PromptResult::Unavailable(observation) => {
                if observation.source == AcpConnectionSource::Native {
                    turn.flags.connection_lost = true;
                    return Ok(Flow::Break);
                }
                return Err(acp_internal_error("ACP connection unavailable".into()));
            }
            PromptResult::Abandoned => {
                turn.preceding.push(Event::PromptRuntimeError {
                    message: "Prompt completion was not observed".into(),
                    evidence: Some(crate::session::OperationErrorEvidence::new(
                        crate::session::ErrorEvidenceSource::LocalPromptResult,
                        crate::session::ErrorOperation::Prompt,
                    )),
                    native_subject: None,
                });
                turn.flags.prompt_failed = true;
                return Ok(Flow::Break);
            }
        };

        let cancelled = turn.flags.cancelling || turn.flags.orphan_cancel_sent;
        let claims_turn_error = native
            && self
                .shared
                .aoe
                .handles(crate::acp::aoe_meta::Primitive::TurnError);
        let native_sign_in = native
            && correlated
            && turn.result_current
            && result.as_ref().err().is_some_and(|error| {
                original_signals.error.as_ref().map_or_else(
                    || {
                        !claims_turn_error
                            && error.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED
                            && crate::acp::acp_client::is_authentication_failure(&error.message)
                    },
                    |signal| signal.kind == crate::acp::aoe_meta::TurnErrorKind::AuthRequired,
                )
            });
        let rate_limit = if !correlated || cancelled {
            None
        } else if !native && turn.result_current {
            self.shared.completion_rate_limit(&result, false)
        } else if native && evidence_matches {
            let reset = original_signals.reset;
            match &result {
                Ok(response) if matches!(response.stop_reason, StopReason::Cancelled) => None,
                Ok(_) if original_signals.proxy_reset => {
                    reset.as_ref().map(|reset| reset.to_limit())
                }
                Ok(_) => None,
                Err(error) => {
                    if let Some(signal) = &original_signals.error {
                        turn_error_limit(signal, &error.message, reset.as_ref())
                    } else if native_sign_in {
                        None
                    } else {
                        let typed = (!claims_turn_error)
                            .then(|| classify_rate_limit_error(error, reset.as_ref(), now))
                            .flatten();
                        typed.or_else(|| {
                            if original_signals.proxy_reset {
                                reset.as_ref().map(|reset| reset.to_limit())
                            } else {
                                None
                            }
                        })
                    }
                }
            }
        } else {
            None
        };
        if let Some(info) = rate_limit {
            turn.flags.rate_limit = Some(info);
            turn.flags.shutdown = !native;
            return Ok(Flow::Break);
        }
        let mut error = match result {
            Ok(response) => {
                turn.flags.prompt_cancelled = matches!(response.stop_reason, StopReason::Cancelled);
                turn.flags.agent_stop_reason = Some(response.stop_reason);
                if turn.flags.raw_end_turn
                    && turn.result_current
                    && original_signals.error.is_none()
                {
                    turn.flags.prompt_response = evidence.as_ref().and_then(|evidence| {
                        self.shared
                            .prompt_response_evidence(evidence.prompt_req_id, cancelled)
                    });
                }
                return Ok(Flow::Break);
            }
            Err(_) if correlated && cancelled => {
                turn.flags.prompt_cancelled = true;
                return Ok(Flow::Break);
            }
            Err(error) => error,
        };

        if correlated
            && turn.result_current
            && !native
            && self.shared.mark_sign_in_failure(&mut error)
        {
            return Err(error);
        }
        let mut diagnostic = if native_sign_in {
            let message = crate::acp::acp_client::errors::public_error_message(&error);
            Event::auth_required(message)
        } else {
            prompt_runtime_error(
                &error,
                crate::session::ErrorEvidenceSource::LocalPromptResult,
            )
        };
        if !correlated {
            if let Event::PromptRuntimeError {
                evidence: Some(evidence),
                ..
            } = &mut diagnostic
            {
                evidence.reported_code = None;
            }
        }
        turn.preceding.push(diagnostic);
        if correlated {
            turn.flags.rejected = true;
            turn.preceding.push(Event::PromptRejected {
                reason: "prompt_failed".into(),
                text: std::mem::take(&mut turn.retry_text),
                attachments: std::mem::take(&mut turn.retry_attachments),
            });
            if !native && turn.result_current {
                _ = self.send_cancel(turn.scope.clone()).await;
            }
        } else {
            turn.flags.prompt_failed = true;
        }
        Ok(Flow::Break)
    }

    /// Repeated cancellation keeps the original deadline.
    pub(super) fn arm_cancel_grace(
        &self,
        scope: &Option<NativeRequestContext>,
        epoch: u64,
        submitted_turn: Option<TurnIdentity>,
        adopted_window: Option<crate::acp::protocol::AcpPromptWindowId>,
    ) -> Option<(Instant, bool)> {
        self.shared
            .terminal_claim
            .with_current_epoch(epoch, || {
                if submitted_turn.is_some_and(|turn| self.shared.turns.current() != Some(turn)) {
                    return None;
                }
                let mut current = self.shared.cancel_deadline.lock().unwrap();
                match current.as_ref() {
                    Some(grace) if grace.turn == epoch => Some((grace.deadline, false)),
                    Some(_) => None,
                    None => {
                        let deadline = Instant::now() + CANCEL_ESCALATION_GRACE;
                        *current = Some(crate::acp::acp_client::CancelGrace {
                            deadline,
                            turn: epoch,
                            scope: scope.clone(),
                            adopted_window,
                        });
                        Some((deadline, true))
                    }
                }
            })
            .flatten()
    }

    async fn request_cancel(
        &self,
        scope: &Option<NativeRequestContext>,
        epoch: u64,
        submitted_turn: Option<TurnIdentity>,
    ) -> AcpResult<(Instant, bool)> {
        let arm = || self.arm_cancel_grace(scope, epoch, submitted_turn, None);
        let native = self.control.is_some();
        let state = &self.shared.connection_state;
        let armed = if submitted_turn.is_some() {
            super::command_loop::submitted_stop_effect_wait(scope.as_ref(), native, state, arm)
                .await
        } else {
            current_effect_wait(scope.as_ref(), native, state, arm).await
        };
        armed?
            .ok_or_else(|| acp_internal_error("NotIssued: cancellation turn was superseded".into()))
    }

    async fn reject_busy(
        &self,
        text: String,
        attachments: Vec<crate::daemon::PromptAttachmentRef>,
        scope: &Option<NativeRequestContext>,
    ) {
        let native = self.control.is_some();
        let sender = scoped_sender(&self.shared, native, scope);
        publish_scoped(
            &self.shared,
            native,
            scope,
            &sender,
            Event::PromptRejected {
                reason: "agent_busy".into(),
                text,
                attachments,
            },
            false,
        )
        .await;
    }

    async fn on_command(
        &mut self,
        turn: &mut Turn,
        command: Option<QueuedClientCmd>,
    ) -> AcpResult<Flow> {
        let mut command = command;
        if matches!(
            command.as_ref().map(|queued| &queued.command),
            Some(ClientCmd::InitialPromptIntent(_))
        ) {
            command = self
                .resolve_initial_command(command.take().expect("initial host intent"))
                .await;
            if command.is_none() {
                return Ok(Flow::Continue);
            }
        }
        if self.refuse_unavailable_command(&mut command) {
            return Ok(Flow::Continue);
        }
        let Some(QueuedClientCmd {
            command,
            scope,
            correlation,
        }) = command
        else {
            turn.flags.shutdown = true;
            return Ok(Flow::Break);
        };
        let native = self.control.is_some();

        if let ClientCmd::CancelInitialPrompt { id, expected } = &command {
            // An initial-intent cancellation still names the original
            // admission, not a new stop command against the live turn.
            if turn.correlation != Some(*expected)
                || !self
                    .shared
                    .connection_state
                    .initial_prompt_matches(*id, *expected)
                || self.shared.turns.current() != Some(turn.identity)
            {
                return Ok(Flow::Continue);
            }
        }
        match command {
            ClientCmd::CancelChild {
                session_id,
                respond_to,
            } => {
                let sent = if require_operation(&scope, correlation, native).is_ok() {
                    self.cancel_child(session_id, scope).await
                } else {
                    false
                };
                _ = respond_to.send(sent);
            }
            command @ (ClientCmd::Cancel { .. } | ClientCmd::CancelInitialPrompt { .. }) => {
                let (expect, respond_to) = match command {
                    ClientCmd::Cancel { expect, respond_to } => (expect, Some(respond_to)),
                    _ => (None, None),
                };
                if let Err(error) = turn.require_stop_operation(&scope, correlation, native) {
                    if let Some(reply) = respond_to {
                        _ = reply.send(Err(control_write_failed(&error)));
                    }
                    return Ok(Flow::Continue);
                }
                // The initial intent was already matched to this prompt before this branch.
                let local_stop = expect.is_none_or(|expected| expected == turn.identity)
                    && self.shared.turns.current() == Some(turn.identity);
                if expect.is_some() && !local_stop {
                    if let Some(reply) = respond_to {
                        _ = reply.send(Ok(CancelOutcome::Stale));
                    }
                    return Ok(Flow::Continue);
                }
                if let Some(outcome) = self.shared.turns.begin_cancel(expect).refusal() {
                    if let Some(reply) = respond_to {
                        _ = reply.send(Ok(outcome));
                    }
                    return Ok(Flow::Continue);
                }
                if expect.is_some() {
                    if let Err(error) = self.send_cancel(scope.clone()).await {
                        self.shared.turns.release_cancel(expect);
                        if let Some(reply) = respond_to {
                            _ = reply.send(Err(control_write_failed(&error)));
                        }
                        return Ok(Flow::Continue);
                    }
                    #[cfg(any(test, debug_assertions))]
                    self.shared.wait_after_cancel_send().await;
                }
                let (deadline, newly_armed) = match self
                    .request_cancel(&scope, turn.terminal_epoch, expect)
                    .await
                {
                    Ok(armed) => armed,
                    Err(error) => {
                        if !turn.flags.cancelling {
                            self.shared.turns.release_cancel(Some(turn.identity));
                        }
                        if let Some(reply) = respond_to {
                            let outcome = if expect.is_some() {
                                Ok(CancelOutcome::Requested)
                            } else {
                                Err(control_write_failed(&error))
                            };
                            _ = reply.send(outcome);
                        }
                        return Ok(Flow::Continue);
                    }
                };
                if expect.is_none() {
                    if let Err(error) = self.send_cancel(scope.clone()).await {
                        // Do not escalate a Cancel that never entered the transport.
                        if newly_armed {
                            self.shared.terminal_claim.with_current_epoch(
                                turn.terminal_epoch,
                                || {
                                    *self.shared.cancel_deadline.lock().unwrap() = None;
                                },
                            );
                            self.shared.turns.release_cancel(Some(turn.identity));
                        }
                        if let Some(reply) = respond_to {
                            _ = reply.send(Err(control_write_failed(&error)));
                        }
                        return Ok(Flow::Continue);
                    }
                }
                turn.start_cancel_grace(deadline);
                if newly_armed {
                    let escalates_at = crate::time::Timestamp::now()
                        + crate::time::Duration::try_from(
                            deadline.saturating_duration_since(Instant::now()),
                        )
                        .unwrap_or_default();
                    let sender = scoped_sender(&self.shared, native, &scope);
                    publish_scoped(
                        &self.shared,
                        native,
                        &scope,
                        &sender,
                        Event::CancelRequested { escalates_at },
                        true,
                    )
                    .await;
                }
                if turn.stop_scope.is_none() {
                    turn.stop_scope = scope;
                    turn.exact_stop_submitted =
                        local_stop && self.shared.turns.current() == Some(turn.identity);
                }
                if let Some(reply) = respond_to {
                    _ = reply.send(Ok(CancelOutcome::Requested));
                }
            }
            ClientCmd::ForceStop { expect, respond_to } => {
                if expect != Some(turn.identity) || self.shared.turns.current() != expect {
                    _ = respond_to.send(Err(AcpError::NotRunning));
                    return Ok(Flow::Continue);
                }
                if let Err(error) = turn.require_stop_operation(&scope, correlation, native) {
                    _ = respond_to.send(Err(control_write_failed(&error)));
                    return Ok(Flow::Continue);
                }
                if let Err(error) = self.send_cancel(scope.clone()).await {
                    _ = respond_to.send(Err(control_write_failed(&error)));
                    return Ok(Flow::Continue);
                }
                turn.stop_scope = scope;
                turn.exact_stop_submitted = true;
                turn.flags.force_stopped = true;
                turn.flags.shutdown = true;
                _ = respond_to.send(Ok(ForceStopOutcome::Active));
                return Ok(Flow::Break);
            }
            ClientCmd::SetConfigOption {
                config_id,
                value,
                remember,
            } => {
                self.dispatch_config_option(config_id, value, remember, scope)
                    .await;
            }
            ClientCmd::SetMode { mode_id, confirmed } => {
                self.dispatch_mode(mode_id, true, scope, confirmed)
            }
            ClientCmd::DeleteSession {
                acp_session_id,
                respond_to,
            } => handle_delete_session_cmd(
                &self.connection,
                &self.shared.connection_state,
                acp_session_id,
                respond_to,
                scope,
            ),
            ClientCmd::CloseSession(respond_to) => {
                crate::acp::acp_client::close::dispatch_close(
                    &self.connection,
                    &self.shared.connection_state,
                    self.acp_session_id.clone(),
                    self.close_capable,
                    respond_to,
                    scope,
                );
            }
            ClientCmd::ResumeBackgroundTailing(launches) => {
                let receipt = self
                    .control
                    .as_ref()
                    .and_then(|control| control.original_receipt());
                self.shared
                    .resume_background_tailing(launches, receipt)
                    .await;
            }
            ClientCmd::ResumeTaskTailing(tasks) => {
                let receipt = self
                    .control
                    .as_ref()
                    .and_then(|control| control.original_receipt());
                self.shared.resume_task_tailing(tasks, receipt).await;
            }
            ClientCmd::Prompt(input) => {
                return Ok(self
                    .on_follow_up(
                        turn,
                        QueuedPrompt {
                            input,
                            scope,
                            correlation,
                        },
                    )
                    .await);
            }
            ClientCmd::InitialPromptIntent(_) => {
                unreachable!("host intent resolved before Native dispatch");
            }
            ClientCmd::ResetSession {
                text, respond_to, ..
            } => {
                self.reject_busy(text, Vec::new(), &scope).await;
                _ = respond_to.send(ResetSessionOutcome::Failed {
                    message: "a turn is in flight; stop it before clearing the conversation".into(),
                });
            }
            #[cfg(any(test, debug_assertions))]
            ClientCmd::FlushForTest(done) => {
                _ = done.send(());
            }
            ClientCmd::Shutdown => {
                turn.flags.shutdown = true;
                return Ok(Flow::Break);
            }
        }
        Ok(Flow::Continue)
    }

    async fn on_follow_up(&mut self, turn: &mut Turn, prompt: QueuedPrompt) -> Flow {
        let native = self.control.is_some();
        let admission = match require_operation(&prompt.scope, prompt.correlation, native) {
            Ok(()) => {
                current_effect_wait(
                    prompt.scope.as_ref(),
                    native,
                    &self.shared.connection_state,
                    || (),
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = admission {
            self.reject_prompt_not_issued(error.to_string(), &prompt.scope)
                .await;
            return Flow::Continue;
        }

        if turn.flags.cancelling {
            self.reject_busy(prompt.input.text(), prompt.input.attachments, &prompt.scope)
                .await;
            if current_effect(&turn.scope, native, || ()).is_ok() {
                turn.flags.agent_unresponsive = true;
                turn.flags.shutdown = true;
                return Flow::Break;
            }
            return Flow::Continue;
        }

        let compacting = if native {
            self.shared.native_compacting()
        } else {
            turn.watchdog.off_protocol_work_seen() == Some(OffProtocolWorkKind::Compaction)
        };
        if self.steering_capable && !compacting {
            self.steer_or_backlog(turn, prompt);
        } else {
            self.reject_busy(prompt.input.text(), prompt.input.attachments, &prompt.scope)
                .await;
        }
        Flow::Continue
    }

    fn steer_or_backlog(&self, turn: &mut Turn, prompt: QueuedPrompt) {
        if turn.steer_fut.is_some() {
            turn.steer_backlog.push_back(prompt);
            return;
        }
        let request = ordered_native_request(
            &self.connection,
            &self.shared.connection_state,
            prompt.scope.clone(),
            SteerRequest::new(self.acp_session_id.clone(), prompt.input.blocks.clone()),
        );
        turn.steer_fut = Some(Box::pin(async move {
            let result = match request {
                Ok(request) => request.wait().await,
                Err(AcpError::ConnectionUnavailable(observation)) => {
                    OrderedRequestResult::Unavailable(observation)
                }
                Err(error) => OrderedRequestResult::Refused(acp_internal_error(error.to_string())),
            };
            (prompt, result)
        }));
    }

    async fn on_orphan_check(&mut self, turn: &mut Turn) -> Flow {
        let next = Instant::now() + turn.orphan_check_period;
        turn.orphan_check.as_mut().reset(next);

        if current_effect(&turn.scope, self.control.is_some(), || ()).is_err() {
            // Stale business permission cannot authorize watchdog cancellation or
            // restart. Keep waiting for the original admitted completion.
            return Flow::Continue;
        }

        let required_epoch = self.control.is_some().then_some(turn.epoch);
        let subagents_active = self.shared.subagent_working_for(now_ms(), required_epoch);
        let work_running = subagents_active || self.shared.background_jobs.running();
        let fire = turn
            .watchdog
            .should_fire(Instant::now(), turn.cfg, work_running)
            && !self.shared.aoe.leases.working(now_ms());
        let off_protocol = turn.watchdog.off_protocol_work_seen();
        let grace_secs = turn
            .watchdog
            .effective_grace(turn.cfg, work_running)
            .as_secs();
        if fire
            && self.control.is_none()
            && turn.watchdog.cost_seen()
            && off_protocol.is_none()
            && !work_running
        {
            // The turn finished but the PromptResponse never came: end cleanly
            // as prompt_complete with no flag set (#2237).
            info!(
                target: "acp.protocol",
                session = %self.shared.session_label,
                grace_secs,
                "silent-orphan watchdog: turn wrapped up (cost-populated usage) without PromptResponse"
            );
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
        if !fire {
            return Flow::Continue;
        }

        turn.flags.prompt_orphaned = true;
        let Ok((deadline, _)) = self
            .request_cancel(&turn.scope, turn.terminal_epoch, None)
            .await
        else {
            turn.flags.prompt_orphaned = false;
            return Flow::Continue;
        };
        turn.start_cancel_grace(deadline);
        if let Err(error) = self.send_cancel(turn.scope.clone()).await {
            // Permission may have expired during the await. That is not evidence
            // that the native agent ignored a cancellation.
            if let ShutdownAuthority::Refused =
                shutdown_authority(turn.scope.as_ref(), self.control.is_some(), false)
            {
                turn.flags.prompt_orphaned = false;
                return Flow::Continue;
            }
            warn!(target: "acp.protocol", %error, "silent-orphan cancel failed");
            turn.flags.shutdown = true;
            return Flow::Break;
        }

        turn.flags.orphan_cancel_sent = true;
        Flow::Continue
    }

    async fn on_steer_result(
        &mut self,
        turn: &mut Turn,
        prompt: QueuedPrompt,
        result: OrderedRequestResult<serde_json::Value>,
    ) {
        turn.steer_fut = None;
        let result = match result {
            OrderedRequestResult::Correlated(result) => result,
            OrderedRequestResult::Refused(error) => Err(error),
            OrderedRequestResult::Unavailable(_) => {
                turn.steer_backlog.clear();
                return;
            }
            OrderedRequestResult::Abandoned => Err(acp_internal_error(
                "Steering response was not observed".into(),
            )),
        };

        match result.as_ref().map(SteerOutcome::from_response) {
            Ok(SteerOutcome::Injected) => {
                if self.control.is_none()
                    && current_effect(&prompt.scope, false, || ()).is_ok()
                    && current_effect(&turn.scope, false, || ()).is_ok()
                {
                    turn.apply(LifecycleSignal::Progress);
                }
            }
            Ok(SteerOutcome::PromptRequired) => {
                // Preserve the entire original envelope, including its UUID and
                // nonce. Running this fallback never captures a replacement scope.
                self.pending_prompts.push_back(prompt);
                self.pending_prompts.append(&mut turn.steer_backlog);
            }
            Ok(outcome @ (SteerOutcome::StartedNewTurn | SteerOutcome::Unknown)) => {
                warn!(
                    target: "acp.protocol",
                    ?outcome,
                    "_session/steering consumed the message without an owning request"
                );
            }
            Err(error) => {
                warn!(target: "acp.protocol", %error, "_session/steering failed");
                self.reject_busy(prompt.input.text(), prompt.input.attachments, &prompt.scope)
                    .await;
            }
        }

        if let Some(next) = turn.steer_backlog.pop_front() {
            self.steer_or_backlog(turn, next);
        }
    }

    async fn finish_turn(&mut self, mut turn: Turn, prompt_started_at_ms: i64) -> bool {
        let shared = self.shared.clone();
        let native = self.control.is_some();
        if !turn.flags.result_observed && shared.connection_state.loss().is_some() {
            return false;
        }

        while let Ok(envelope) = self.lifecycle_rx.try_recv() {
            if envelope.epoch == turn.epoch {
                turn.apply(envelope.signal);
            }
        }

        let finished =
            turn.watchdog.cost_seen() && turn.watchdog.off_protocol_work_seen().is_none();

        // A correlated Native end-turn is stronger than best-effort usage
        // accounting. Do not recover from SQLite if its window carried output,
        // including output that did not reach the local watchdog.
        let empty_reply_candidate = if native {
            !turn.native_output_uncertain
                && matches!(
                    turn.flags.agent_stop_reason.as_ref(),
                    Some(StopReason::EndTurn)
                )
                && turn.watchdog.off_protocol_work_seen().is_none()
        } else {
            finished
        };

        if !turn.flags.prompt_failed
            && !turn.flags.rejected
            && shared.profile.key == "opencode"
            && empty_reply_candidate
            && !turn.watchdog.saw_progress()
            && turn.result_current
            && current_effect_wait(turn.scope.as_ref(), native, &shared.connection_state, || ())
                .await
                .is_ok()
        {
            if let Some(message) =
                recover_opencode_prompt_error(&self.acp_session_id.0, prompt_started_at_ms)
            {
                turn.preceding.push(Event::PromptRuntimeError {
                    message,
                    evidence: Some(crate::session::OperationErrorEvidence::new(
                        crate::session::ErrorEvidenceSource::TranscriptRecovery,
                        crate::session::ErrorOperation::Prompt,
                    )),
                    native_subject: None,
                });
                turn.flags.prompt_failed = true;
            }
        }

        let rate_limited = turn.flags.rate_limit.is_some();
        let flags = &turn.flags;
        let reason = if flags.rejected {
            "prompt_rejected"
        } else if flags.prompt_failed {
            "prompt_failed"
        } else {
            terminal_stop_reason(
                rate_limited,
                flags.force_stopped,
                flags.prompt_orphaned,
                flags.agent_unresponsive,
                flags.shutdown,
                flags.prompt_cancelled,
                flags.orphan_cancel_sent && finished,
            )
        };
        let failed = flags.prompt_failed || flags.rejected || rate_limited;

        // Original local slot settlement is independent of Native row generation.
        // A later SDK terminal epoch still prevents settling somebody else's slot.
        let claimed = shared
            .terminal_claim
            .claim_epoch(turn.terminal_epoch, failed);

        if claimed {
            clear_captured_rejections(&shared.rate_limit_rejections);
            if let Some(info) = turn.flags.rate_limit.take() {
                turn.preceding.push(Event::RateLimit { info });
            }
            if turn.result_current {
                _ = current_effect(&turn.scope, native, || {
                    shared
                        .terminal_claim
                        .with_current_epoch(turn.terminal_epoch, || {
                            if failed {
                                shared.between_prompt.deactivate();
                            }
                            shared.reset_message_dedup();
                            shared
                                .last_prompt
                                .lock()
                                .expect("last prompt mutex poisoned")
                                .1 = now_ms();
                        });
                });
            }

            // A host stop is not a Native prompt response. Only the terminal
            // can use the submitted Stop's scope; preceding events keep theirs.
            let stop_scope = if turn.flags.force_stopped || turn.flags.agent_unresponsive {
                let qualify = turn.exact_stop_submitted
                    && crate::acp::operation_effect::ControlKind::Stopped(reason)
                        .is_submitted_stop_terminal();
                match (qualify, turn.stop_scope.as_ref()) {
                    (true, Some(stop)) => {
                        let Some(terminal) = turn.scope.as_ref().and_then(|original| {
                            stop.clone().with_submitted_stop_terminal(
                                original,
                                shared.terminal_claim.clone(),
                                turn.terminal_epoch,
                            )
                        }) else {
                            return false;
                        };
                        Some(terminal)
                    }
                    (_, stop) => stop.cloned(),
                }
            } else {
                None
            };
            let prompt_response = turn.flags.prompt_response.take().filter(|_| {
                reason == "prompt_complete"
                    && !turn.flags.cancelling
                    && !turn.flags.orphan_cancel_sent
            });
            if !shared
                .publish_terminal(
                    turn.terminal_epoch,
                    (turn.sender, turn.scope.clone()),
                    stop_scope,
                    (reason.into(), prompt_response),
                    std::mem::take(&mut turn.preceding),
                    turn.flags.result_observed,
                )
                .await
            {
                return false;
            }
            shared.turns.end(Some(turn.identity));
        }
        if claimed
            && !native
            && turn.result_current
            && current_effect(&turn.scope, native, || ()).is_ok()
            && shared.subagent_working(now_ms())
        {
            shared.arm_for_subagent_activity(now_ms()).await;
        }
        info!(
            target: "acp.protocol",
            session = %shared.session_label,
            reason,
            agent_stop_reason = ?turn.flags.agent_stop_reason,
            duration_ms = now_ms() - prompt_started_at_ms,
            "turn finished; original local prompt slot settled"
        );

        if !turn.flags.shutdown {
            return false;
        }
        let stopped = (turn.flags.force_stopped || turn.flags.agent_unresponsive)
            .then_some(turn.stop_scope.as_ref())
            .flatten();
        loop {
            match shutdown_authority(stopped.or(turn.scope.as_ref()), native, stopped.is_some()) {
                ShutdownAuthority::Current => return true,
                ShutdownAuthority::Refused => return false,
                ShutdownAuthority::Busy => {
                    // Terminal publication can briefly hold the registry lock.
                    // Retry authority only, never the Cancel or Force stop write.
                    tokio::select! {
                        biased;
                        _ = shared.connection_state.wait_callback_end() => return false,
                        _ = tokio::time::sleep(AUTHORITY_RECHECK) => {}
                    }
                }
            }
        }
    }
}
