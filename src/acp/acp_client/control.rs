//! The strict private runner control channel and its SDK transport relay.

use crate::acp::control_protocol::{
    self, ControlBody, NativeChannelAvailability, NativeChannelLossCause, NativeChannelLostMarker,
    PromptCompletedMarker, SessionReplayed,
};
use crate::acp::establishment::NativeRequestScope;
use crate::acp::state::{AcpConnectionCause, AcpConnectionSource, Event};
use agent_client_protocol::v1::schema::{PromptResponse, RequestId};
use agent_client_protocol::JsonRpcMessage as _;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::{debug, info, warn};

use super::connection::ConnectionState;
use super::errors::{acp_error_from_value, acp_internal_error, prompt_runtime_error, AcpError};
use super::lifecycle::TerminalClaim;
use super::rate_limit::classify_rate_limit_error;

/// Bound completion of an admitted control frame after observed loss, using
/// the runner's existing two-second write window rather than hanging an app
/// scope behind a partial write to an unavailable peer.
const LOSS_WRITE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
use super::runner::runner_socket_deadline;
use super::session_identity::{
    ControlIngressMetadata, SessionIngress, ADAPTER_FRAMES_SHED_METHOD, CONTROL_FRAME_BYTES_FIELD,
};

/// Cancels a socket handshake abandoned mid-construction. Closing this exact
/// channel cancels only its own runner.
pub(super) struct ShutdownControlOnDrop(pub(super) Option<Arc<DaemonControlClient>>);

impl Drop for ShutdownControlOnDrop {
    fn drop(&mut self) {
        if let Some(control) = self.0.take() {
            control.shutdown();
        }
    }
}
/// The runner owns the handshake and the turn. `PromptStarted` binds the local
/// waiter to the runner's request id, and only that id's completion resolves
/// it; before any local prompt, a waiterless completion ends an adopted turn.
pub struct DaemonControlClient {
    pub ingress: Arc<SessionIngress>,
    pub connection_state: Arc<ConnectionState>,
    pub(super) projection: Arc<crate::acp::event_sender::ProjectionState>,
    establishment_context: Arc<
        std::sync::Mutex<(
            Option<crate::session::ExecutionBinding>,
            Option<crate::acp::state::NativeObservationScope>,
        )>,
    >,
    application: Arc<std::sync::Mutex<Option<ApplicationSlot>>>,
    write: Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    pub handshake_rx: Mutex<mpsc::Receiver<ControlBody>>,
    native_cache: Arc<AtomicBool>,
    native_ready: Arc<AtomicBool>,
    pub completion: Arc<std::sync::Mutex<PromptCompletion>>,
    /// Released waiters whose `PromptStarted` has not arrived. The runner
    /// starts prompts in order, so the next that many starts belong to them.
    /// Only touched under the `completion` lock.
    pub abandoned_starts: Arc<AtomicUsize>,
    /// Outcomes awaiting their ordered [`PromptCompletedMarker`].
    pub settled: Arc<std::sync::Mutex<Option<LocalOutcome>>>,
    raw_fd: RawFd,
    peer_identity: crate::acp::runner_lifecycle::RunnerIdentity,
    pub peer_process: crate::process::CapturedProcess,
    correlation: Arc<std::sync::Mutex<ShimCorrelation>>,
    reverse_changed: Arc<tokio::sync::Notify>,
    closed_locally: Arc<AtomicBool>,
    loss: Arc<std::sync::OnceLock<(Option<std::io::ErrorKind>, bool)>>,
    prompt_in_flight: Arc<AtomicBool>,
    /// The agent sent a valid proxy hello on this connection.
    proxied: Arc<AtomicBool>,
    #[cfg(test)]
    disconnected: tokio_util::sync::CancellationToken,
}

struct ApplicationSlot {
    attempt: crate::acp::establishment::AttemptId,
    context: crate::acp::state::NativeEventContext,
    completed: Option<HandshakeApplication>,
}

pub(super) struct EstablishmentApplication {
    control: Arc<DaemonControlClient>,
    attempt: Option<crate::acp::establishment::AttemptId>,
}

impl EstablishmentApplication {
    pub(super) fn new(
        control: Arc<DaemonControlClient>,
    ) -> Result<Self, agent_client_protocol::Error> {
        let attempt = control
            .expected_attempt()
            .ok_or_else(|| acp_internal_error("establishment has no captured authority".into()))?;
        let context = control
            .establishment_context
            .lock()
            .expect("native establishment context")
            .1
            .as_ref()
            .map(|scope| scope.context)
            .or_else(|| control.projection.attempt().map(|attempt| attempt.context))
            .ok_or_else(|| {
                acp_internal_error("establishment has no captured physical context".into())
            })?;
        {
            let mut slot = control
                .application
                .lock()
                .expect("native response application");
            if slot.is_some() {
                return Err(acp_internal_error(
                    "previous original result is still being applied".into(),
                ));
            }
            *slot = Some(ApplicationSlot {
                attempt,
                context,
                completed: None,
            });
        }
        Ok(Self {
            control,
            attempt: Some(attempt),
        })
    }
}

impl Drop for EstablishmentApplication {
    fn drop(&mut self) {
        self.control.finish_establishment_projection(self.attempt);
    }
}

pub struct LocalOutcome {
    pub prompt_req_id: i64,
    pub correlation: Option<crate::acp::establishment::NativeOperationCorrelation>,
    tx: oneshot::Sender<ControlPromptResult>,
    pub result: ControlPromptResult,
}
/// An unexpected transport end. The runner may still be alive and attachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlLoss {
    /// `None` when no socket I/O error was observed.
    pub io_error: Option<std::io::ErrorKind>,
    pub turn_in_flight: bool,
    /// A proxied agent was behind the channel, so its loss is the proxy's.
    /// Read from the validated hello when the loss is read, never at EOF,
    /// which can beat the hello's handoff.
    pub proxied: bool,
}

#[derive(Clone)]
pub(super) struct ControlLossHandle {
    loss: Arc<std::sync::OnceLock<(Option<std::io::ErrorKind>, bool)>>,
    proxied: Arc<AtomicBool>,
}

impl ControlLossHandle {
    pub(super) fn proxied(&self) -> bool {
        self.proxied.load(AtomicOrdering::Acquire)
    }

    pub(super) fn get(&self) -> Option<ControlLoss> {
        let &(io_error, turn_in_flight) = self.loss.get()?;
        Some(ControlLoss {
            io_error,
            turn_in_flight,
            proxied: self.proxied(),
        })
    }
}

#[derive(Debug, PartialEq)]
pub enum ControlPromptResult {
    Outcome {
        outcome: control_protocol::PromptOutcome,
        evidence: Option<Box<control_protocol::NativePromptCompletionEvidence>>,
    },
    NativeLost,
}

struct HandshakeApplication(Arc<ConnectionState>);

impl std::fmt::Debug for HandshakeApplication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HandshakeApplication")
            .finish_non_exhaustive()
    }
}

impl Drop for HandshakeApplication {
    fn drop(&mut self) {
        self.0.finish_completed_outcome();
    }
}

fn observe_native_loss(state: &ConnectionState, cause: NativeChannelLossCause) {
    state.observe(
        AcpConnectionSource::Native,
        match cause {
            NativeChannelLossCause::StdoutEof => AcpConnectionCause::StdoutEof,
            NativeChannelLossCause::ReadFailed => AcpConnectionCause::ReadFailed,
            NativeChannelLossCause::WriteFailed => AcpConnectionCause::WriteFailed,
            NativeChannelLossCause::ProtocolEnded => AcpConnectionCause::ProtocolEnded,
        },
    );
}
#[derive(serde::Serialize)]
struct CompletionMarkerLine<'a> {
    jsonrpc: &'static str,
    method: &'a str,
    params: &'a PromptCompletedMarker,
}

pub enum PromptCompletion {
    Adopted(Option<control_protocol::NativePromptHead>),
    Pending {
        // `None` until `PromptStarted`, so retained history read during send
        // cannot resolve this waiter.
        prompt_req_id: Option<i64>,
        scope: crate::acp::establishment::NativeRequestScope,
        window_id: Option<crate::acp::protocol::AcpPromptWindowId>,
        tx: oneshot::Sender<ControlPromptResult>,
    },
    // Kept after delivery: a retained completion can arrive before the prompt
    // loop receives its outcome and clears prompt_in_flight.
    LocalIdle,
}

/// The crate connection speaks over a synthetic duplex, and this maps ids at
/// the boundary (#2977). Reverse (runner to crate) calls get synthetic
/// JSON-RPC ids, forward ones get runner `call_id`s, and the two id spaces
/// must never cross.
#[derive(Default)]
struct ShimCorrelation {
    reverse: HashMap<i64, ReverseTicket>,
    forward: HashMap<ForwardKey, ForwardTicket>,
    /// Negative and descending so it never collides with a crate-minted id.
    next_synthetic: i64,
    reverse_exclusive: bool,
}

#[derive(Hash, PartialEq, Eq)]
enum ForwardKey {
    Sdk(RequestId),
    Runner(u64),
}

enum ForwardTicket {
    Sdk {
        call_id: u64,
        scope: NativeRequestScope,
    },
    Runner {
        sdk_id: RequestId,
    },
}

/// The relay owns duration until the runner settles its actual reverse write.
struct ReverseTicket {
    call_id: u64,
    _publication: Option<super::connection::CallbackDuration>,
    _parked: Option<super::session_identity::ParkedRequest>,
    admitted: bool,
    reply_started: bool,
    callback: Option<Arc<super::session_identity::CapturedCallback>>,
}

pub(super) enum ReverseCallbackAdmission {
    Admitted(Arc<super::session_identity::CapturedCallback>),
    Excluded,
    Ended,
}

pub(super) struct ReverseQuiescence {
    correlation: Arc<std::sync::Mutex<ShimCorrelation>>,
    changed: Arc<tokio::sync::Notify>,
}

impl Drop for ReverseQuiescence {
    fn drop(&mut self) {
        self.correlation
            .lock()
            .expect("shim correlation")
            .reverse_exclusive = false;
        self.changed.notify_waiters();
    }
}

/// A pump exit is a real control end, including a terminal encoding failure.
struct EndControlPump(Arc<DaemonControlClient>);

impl Drop for EndControlPump {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

/// Process-wide, so forward ids stay monotonic across attaches.
static NEXT_FORWARD_CALL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl ShimCorrelation {
    fn synthetic_id(&mut self) -> i64 {
        self.next_synthetic -= 1;
        self.next_synthetic
    }

    fn forward_id(&mut self) -> u64 {
        NEXT_FORWARD_CALL_ID.fetch_add(1, AtomicOrdering::Relaxed)
    }
}

/// `true` once the line sits in the pipe for the crate; `false` once this
/// write half is closed, by the crate hanging up or by the reader's teardown.
async fn shim_write_line<T: serde::Serialize + ?Sized>(
    duplex: &Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    value: &T,
) -> bool {
    use tokio::io::AsyncWriteExt;
    let Ok(mut bytes) = serde_json::to_vec(value) else {
        return false;
    };
    bytes.push(b'\n');
    let mut w = duplex.lock().await;
    w.write_all(&bytes).await.is_ok() && w.flush().await.is_ok()
}

/// Preserve a correlated outcome when its relay marker can no longer arrive.
fn release_settled(settled: &std::sync::Mutex<Option<LocalOutcome>>) {
    if let Some(settled) = settled.lock().expect("settled mutex poisoned").take() {
        let _ = settled.tx.send(settled.result);
    }
}

#[cfg(any(test, debug_assertions))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestRelayStage {
    Prepared,
    Relayed,
    Failed,
}

#[cfg(any(test, debug_assertions))]
#[derive(Debug)]
pub struct TestRelayObservation {
    pub stage: TestRelayStage,
    pub payload: serde_json::Value,
}

#[cfg(any(test, debug_assertions))]
fn observe_test_relay<T: serde::Serialize + ?Sized>(
    state: &ConnectionState,
    value: &T,
    stage: TestRelayStage,
) {
    let observer = state.test_relay_observer.lock().unwrap();
    if let Some(observer) = observer.as_ref() {
        let payload = serde_json::to_value(value).expect("actual relay payload serializes");
        let _ = observer.send(TestRelayObservation { stage, payload });
    }
}

fn settle_unreachable_sdk_route(
    settled: &std::sync::Mutex<Option<LocalOutcome>>,
    state: &ConnectionState,
    source: AcpConnectionSource,
    cause: AcpConnectionCause,
) {
    state.observe(source, cause);
    if let Some(control) = state.control.get().and_then(std::sync::Weak::upgrade) {
        control.record_sdk_route_loss();
    }
    release_settled(settled);
    state.mark_ordered_loss();
}

/// A failed relay releases any local outcome whose marker can no longer arrive.
async fn shim_write_line_releasing<T: serde::Serialize + ?Sized>(
    duplex: &Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    value: &T,
    settled: &std::sync::Mutex<Option<LocalOutcome>>,
    state: &ConnectionState,
) -> bool {
    #[cfg(any(test, debug_assertions))]
    observe_test_relay(state, value, TestRelayStage::Prepared);
    if shim_write_line(duplex, value).await {
        #[cfg(any(test, debug_assertions))]
        observe_test_relay(state, value, TestRelayStage::Relayed);
        return true;
    }
    settle_unreachable_sdk_route(
        settled,
        state,
        AcpConnectionSource::Control,
        AcpConnectionCause::ForwardPumpEnded,
    );
    #[cfg(any(test, debug_assertions))]
    observe_test_relay(state, value, TestRelayStage::Failed);
    false
}

impl DaemonControlClient {
    /// Register the real SDK id before its output pump can consume the request.
    pub(super) fn register_forward<T>(
        &self,
        scope: NativeRequestScope,
        send: impl FnOnce() -> agent_client_protocol::v1::SentRequest<T>,
    ) -> (agent_client_protocol::v1::SentRequest<T>, u64) {
        let mut correlation = self.correlation.lock().expect("shim correlation");
        let call_id = correlation.forward_id();
        let sent = send();
        correlation.forward.insert(
            ForwardKey::Sdk(sent.id().clone()),
            ForwardTicket::Sdk { call_id, scope },
        );
        (sent, call_id)
    }

    pub(super) fn cancel_forward(&self, sdk_id: &RequestId, call_id: u64) {
        use std::collections::hash_map::Entry;

        let mut correlation = self.correlation.lock().expect("shim correlation");
        if let Entry::Occupied(entry) = correlation.forward.entry(ForwardKey::Sdk(sdk_id.clone())) {
            if matches!(entry.get(), ForwardTicket::Sdk { call_id: registered, .. } if *registered == call_id)
            {
                entry.remove();
                return;
            }
        }
        if let Entry::Occupied(entry) = correlation.forward.entry(ForwardKey::Runner(call_id)) {
            if matches!(entry.get(), ForwardTicket::Runner { sdk_id: registered } if registered == sdk_id)
            {
                entry.remove();
            }
        }
    }

    /// Move the existing ticket once; never capture permission at pump time.
    fn prepare_forward(
        &self,
        sdk_id: RequestId,
        method: String,
        params: serde_json::Value,
    ) -> Option<(RequestId, u64, ControlBody)> {
        let mut correlation = self.correlation.lock().expect("shim correlation");
        let ForwardTicket::Sdk { call_id, scope } = correlation
            .forward
            .remove(&ForwardKey::Sdk(sdk_id.clone()))?
        else {
            unreachable!("SDK keys contain only queued SDK tickets");
        };
        correlation.forward.insert(
            ForwardKey::Runner(call_id),
            ForwardTicket::Runner {
                sdk_id: sdk_id.clone(),
            },
        );
        Some((
            sdk_id,
            call_id,
            ControlBody::AgentCall {
                call_id,
                method,
                params,
                scope,
            },
        ))
    }

    pub(super) fn admit_reverse_callback(&self, id: &RequestId) -> ReverseCallbackAdmission {
        let ticket = self.connection_state.admit(|| {
            let correlation = self.correlation.lock().expect("shim correlation");
            match id {
                RequestId::Number(id) => correlation
                    .reverse
                    .get(id)
                    .map(|ticket| ticket.admitted.then(|| ticket.callback.clone()).flatten()),
                _ => None,
            }
        });
        match ticket {
            Ok(Some(Some(callback))) => ReverseCallbackAdmission::Admitted(callback),
            Ok(Some(None)) => ReverseCallbackAdmission::Excluded,
            Err(_) => ReverseCallbackAdmission::Ended,
            Ok(None) => {
                // A healthy relay must have reserved the actual ticket first.
                self.connection_state.observe(
                    AcpConnectionSource::Control,
                    AcpConnectionCause::ProtocolEnded,
                );
                self.shutdown();
                ReverseCallbackAdmission::Ended
            }
        }
    }

    pub(super) async fn quiesce_reverse(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<ReverseQuiescence, AcpError> {
        loop {
            let changed = self.reverse_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let ready = self.connection_state.admit(|| {
                let mut correlation = self.correlation.lock().expect("shim correlation");
                if correlation.reverse.is_empty() && !correlation.reverse_exclusive {
                    correlation.reverse_exclusive = true;
                    true
                } else {
                    false
                }
            })?;
            if ready {
                return Ok(ReverseQuiescence {
                    correlation: Arc::clone(&self.correlation),
                    changed: Arc::clone(&self.reverse_changed),
                });
            }
            tokio::select! {
                biased;
                _ = self.connection_state.wait_callback_end() => return Err(AcpError::NotRunning),
                result = tokio::time::timeout_at(deadline, changed) => {
                    result.map_err(|_| AcpError::ResetFailed(
                        "reset deadline expired while reverse replies were in flight".into(),
                    ))?;
                }
            }
        }
    }

    fn clear_correlation(&self) {
        {
            let mut correlation = self.correlation.lock().expect("shim correlation");
            correlation.forward.clear();
            correlation.reverse.clear();
        }
        self.reverse_changed.notify_waiters();
    }

    pub(super) fn set_establishment_context(
        &self,
        store: Option<crate::session::ExecutionBinding>,
        scope: Option<crate::acp::state::NativeObservationScope>,
    ) {
        *self
            .establishment_context
            .lock()
            .expect("native establishment context") = (store, scope);
    }

    pub(super) fn install_original_ingress(&self) -> agent_client_protocol::Result<()> {
        // A read-only canonical attempt may have been generation-rebased.
        // Only the actual Original invocation or receipt identifies its physical source.
        let Some(attempt) = self
            .projection
            .original_window()
            .map(|(attempt, _)| attempt)
            .or_else(|| {
                self.projection
                    .receipt_snapshot()
                    .map(|receipt| Arc::clone(&receipt.attempt))
            })
        else {
            return Ok(());
        };
        let (store, constructor) = {
            let context = self
                .establishment_context
                .lock()
                .expect("native establishment context");
            (
                context.0.clone(),
                context
                    .1
                    .as_ref()
                    .map(|scope| (scope.context, Arc::clone(&scope.fence))),
            )
        };
        let postimage = self
            .projection
            .receipt_snapshot()
            .filter(|receipt| receipt.attempt.same_source(&attempt))
            .map(|receipt| receipt.postimage(attempt.context).map(Arc::new))
            .transpose()
            .map_err(|error| acp_internal_error(error.to_string()))?;
        if !self.ingress.authorize_original(
            Arc::clone(&attempt),
            self.peer_identity,
            store,
            postimage,
        ) {
            return Err(acp_internal_error(
                "original ingress custody is unavailable".into(),
            ));
        }
        match constructor {
            Some((context, fence)) if context == attempt.context => {
                if !self.ingress.authorize_constructor(&attempt, context, fence) {
                    return Err(acp_internal_error(
                        "original constructor custody is unavailable".into(),
                    ));
                }
            }
            // A rebased canonical destination is not this physical constructor.
            // Keep its authenticated Original/replay custody, without granting Current.
            Some(_) => {}
            None if self.projection.original_window().is_some() => {
                return Err(acp_internal_error(
                    "original constructor has no retained native fence".into(),
                ));
            }
            None => {}
        }
        Ok(())
    }

    pub(super) fn original_receipt(
        &self,
    ) -> Option<Arc<crate::acp::establishment::NativeEstablishmentReceipt>> {
        self.projection.receipt_snapshot()
    }

    pub(super) fn original_request_context(
        &self,
    ) -> Option<crate::acp::establishment::NativeRequestContext> {
        let receipt = self.projection.receipt_snapshot()?;
        let attempt = self.projection.attempt()?;
        if !receipt.attempt.same_source(&attempt) {
            return None;
        }
        let store = self
            .establishment_context
            .lock()
            .expect("native establishment context")
            .0
            .clone()
            .map(Arc::new);
        crate::acp::establishment::NativeRequestContext::new(
            crate::acp::establishment::NativeRequestScope::Original {
                attempt,
                owner: receipt.owner,
                store,
                operation: None,
            },
            None,
        )
        .with_original_evidence(receipt)
        .ok()
    }

    fn expected_attempt(&self) -> Option<crate::acp::establishment::AttemptId> {
        let context = self
            .establishment_context
            .lock()
            .expect("native establishment context");
        context
            .1
            .as_ref()
            .and_then(|scope| scope.choice.as_ref())
            .and_then(|choice| choice.authority.map(|key| key.id))
            .or_else(|| self.projection.attempt().map(|attempt| attempt.id))
    }

    fn finish_establishment_projection(
        &self,
        expected: Option<crate::acp::establishment::AttemptId>,
    ) {
        let mut application = self
            .application
            .lock()
            .expect("native response application");
        if application
            .as_ref()
            .is_some_and(|slot| Some(slot.attempt) == expected)
        {
            application.take();
        }
    }

    pub(super) fn applying_attempt(
        &self,
    ) -> Option<(
        crate::acp::establishment::AttemptId,
        crate::acp::state::NativeEventContext,
    )> {
        self.application
            .lock()
            .expect("native response application")
            .as_ref()
            .map(|slot| (slot.attempt, slot.context))
    }

    fn record_sdk_route_loss(&self) {
        use crate::acp::state::AcpConnectionPhase;

        if !self.closed_locally.load(AtomicOrdering::Acquire)
            && !self.connection_state.is_stopping()
            && !self.connection_state.driver_finished()
            && self.connection_state.loss().is_some_and(|loss| {
                loss.phase == AcpConnectionPhase::Established
                    && loss.source != AcpConnectionSource::Native
            })
        {
            let in_flight = self.prompt_in_flight.load(AtomicOrdering::Acquire);
            let _ = self.loss.set((None, in_flight));
        }
    }

    pub(super) fn close_sdk_route(&self, source: AcpConnectionSource, cause: AcpConnectionCause) {
        // Only an already-correlated outcome may precede the ordered loss wakeup.
        settle_unreachable_sdk_route(&self.settled, &self.connection_state, source, cause);
        self.shutdown();
    }
    pub(super) fn shutdown(&self) {
        self.closed_locally.store(true, AtomicOrdering::Release);
        // SAFETY: `self` keeps this exact socket alive for the call.
        unsafe { libc::shutdown(self.raw_fd, libc::SHUT_RDWR) };
        self.clear_correlation();
    }

    pub(super) fn mark_proxied(&self) {
        self.projection.observe_verified_proxy();
        self.proxied.store(true, AtomicOrdering::Release);
    }

    pub(super) fn loss_handle(&self) -> ControlLossHandle {
        ControlLossHandle {
            loss: Arc::clone(&self.loss),
            proxied: Arc::clone(&self.proxied),
        }
    }

    async fn send(&self, body: ControlBody) -> Result<(), AcpError> {
        let cached_management = matches!(
            &body,
            ControlBody::Initialize { .. }
                | ControlBody::EstablishSession { .. }
                | ControlBody::ResumeSession
        );
        let wire = control_protocol::encode_frame(&body).map_err(|error| {
            warn!(target: "acp.protocol", ?error, "control request encoding refused");
            AcpError::Protocol("request exceeds runner control capacity".into())
        })?;
        let result = self.send_encoded(&wire, cached_management, None).await;
        #[cfg(any(test, debug_assertions))]
        if result.is_ok() {
            if let Some(observer) = self
                .connection_state
                .test_control_output
                .lock()
                .unwrap()
                .as_ref()
            {
                let _ = observer.send(body);
            }
        }
        result
    }

    fn may_report_cache(&self, cached_management: bool) -> bool {
        cached_management
            && self.native_cache.load(AtomicOrdering::Acquire)
            && self
                .connection_state
                .loss()
                .is_some_and(|loss| loss.source == AcpConnectionSource::Native)
    }

    async fn send_encoded(
        &self,
        wire: &[u8],
        cached_management: bool,
        prompt: Option<crate::acp::establishment::NativeOperationCorrelation>,
    ) -> Result<(), AcpError> {
        let cancellation = self.connection_state.initial_prompt_cancellation(prompt);
        let lock = self.write.lock();
        tokio::pin!(lock);
        let mut writer = tokio::select! {
            biased;
            _ = async {
                match cancellation.as_ref() {
                    Some(cancellation) => cancellation.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => return Err(AcpError::NotRunning),
            writer = &mut lock => writer,
            loss = self.connection_state.wait_unavailable() => {
                if !self.may_report_cache(cached_management) {
                    return Err(AcpError::ConnectionUnavailable(loss));
                }
                match tokio::time::timeout(LOSS_WRITE_GRACE, &mut lock).await {
                    Ok(writer) => writer,
                    Err(_) => return Err(AcpError::ConnectionUnavailable(loss)),
                }
            }
        };
        let write = control_protocol::write_encoded_frame(&mut *writer, wire);
        tokio::pin!(write);
        let mut started = false;
        let write = std::future::poll_fn(|cx| {
            let _admission = self
                .connection_state
                .admission
                .lock()
                .expect("connection admission lock");
            if !started {
                if self.connection_state.is_stopping() {
                    return std::task::Poll::Ready(Err(AcpError::NotRunning));
                }
                if let Some(observation) = self.connection_state.loss() {
                    if !self.may_report_cache(cached_management) {
                        return std::task::Poll::Ready(Err(AcpError::ConnectionUnavailable(
                            observation,
                        )));
                    }
                }
                if prompt.is_some() && !self.connection_state.begin_initial_prompt_write(prompt) {
                    return std::task::Poll::Ready(Err(AcpError::NotRunning));
                }
                // Finish an admitted control frame rather than corrupting its
                // length framing on partial writes. The runner separately
                // rejects all native effects once its own channel is lost.
                started = true;
            }
            match std::future::Future::poll(write.as_mut(), cx) {
                std::task::Poll::Pending => std::task::Poll::Pending,
                std::task::Poll::Ready(Ok(())) => std::task::Poll::Ready(Ok(())),
                std::task::Poll::Ready(Err(error)) => {
                    self.connection_state.record_loss(
                        AcpConnectionSource::Control,
                        AcpConnectionCause::WriteFailed,
                    );
                    drop(_admission);
                    warn!(target: "acp.protocol", ?error, "runner control write failed");
                    self.shutdown();
                    std::task::Poll::Ready(Err(AcpError::ConnectionUnavailable(
                        self.connection_state
                            .loss()
                            .expect("write failure recorded"),
                    )))
                }
            }
        });
        tokio::pin!(write);
        tokio::select! {
            biased;
            result = &mut write => result,
            loss = self.connection_state.wait_unavailable() => {
                match tokio::time::timeout(LOSS_WRITE_GRACE, &mut write).await {
                    Ok(result) => result,
                    Err(_) => {
                        // A genuinely stalled partial control write cannot be
                        // reused. Close that exact management stream, not the
                        // retained native process or its ownership record.
                        self.shutdown();
                        Err(AcpError::ConnectionUnavailable(loss))
                    }
                }
            }
        }
    }

    async fn receive_handshake(&self) -> Option<ControlBody> {
        let mut replies = self.handshake_rx.lock().await;
        tokio::select! {
            biased;
            reply = replies.recv() => reply,
            _ = async {
                let loss = self.connection_state.wait_unavailable().await;
                if loss.source == AcpConnectionSource::Native
                    && self.native_cache.load(AtomicOrdering::Acquire)
                {
                    // Genuine cached management replies require no native I/O.
                    // Actual management EOF closes `replies` and still settles us.
                    std::future::pending::<()>().await;
                }
            } => None,
        }
    }

    pub(super) fn native_session_ready(&self) -> bool {
        self.native_ready.load(AtomicOrdering::Acquire) && self.connection_state.loss().is_none()
    }

    pub fn peer_identity(&self) -> crate::acp::runner_lifecycle::RunnerIdentity {
        self.peer_identity
    }

    /// A lost connection does not assert process death or authorize a signal.
    pub(super) async fn wait_peer_exit(&self) {
        loop {
            match self.peer_process.exited() {
                Ok(true) => return,
                Ok(false) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                Err(error) => {
                    warn!(target: "acp.protocol", ?error, "retained runner exit observation is unavailable");
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    /// A `HandshakeFailed` reconstructs the agent's own error, as direct stdio
    /// would.
    pub async fn initialize(
        &self,
        request: serde_json::Value,
    ) -> Result<serde_json::Value, agent_client_protocol::Error> {
        self.send(ControlBody::Initialize { request })
            .await
            .map_err(|e| acp_internal_error(format!("control write failed: {e}")))?;
        match self.receive_handshake().await {
            Some(ControlBody::Initialized { result }) => Ok(result),
            Some(ControlBody::HandshakeFailed { method, error, .. }) if method == "initialize" => {
                Err(acp_error_from_value(error))
            }
            _ => Err(acp_internal_error(
                "control channel closed during initialize".into(),
            )),
        }
    }

    async fn establish_session(
        &self,
        method: &str,
        request: serde_json::Value,
    ) -> agent_client_protocol::Result<(String, Arc<serde_json::Value>)> {
        let attempt = self
            .projection
            .attempt()
            .filter(|attempt| attempt.target.accepts_request(method, &request))
            .ok_or_else(|| {
                acp_internal_error("native establishment has no matching durable attempt".into())
            })?;
        let store = self
            .establishment_context
            .lock()
            .expect("native establishment context")
            .0
            .clone();
        let expected_id = attempt.id;
        if !self.projection.rpc_may_be_issued(attempt.id) {
            return Err(acp_internal_error(
                "native establishment custody is sealed".into(),
            ));
        }
        if !self.ingress.authorize_original(
            Arc::clone(&attempt),
            self.peer_identity,
            store.clone(),
            None,
        ) {
            return Err(acp_internal_error(
                "original callback custody is unavailable".into(),
            ));
        }
        self.send(ControlBody::EstablishSession {
            method: method.to_string(),
            request,
            attempt: Arc::clone(&attempt),
            store: store.clone(),
        })
        .await
        .map_err(|e| acp_internal_error(format!("control write failed: {e}")))?;
        let Some(body) = self.receive_handshake().await else {
            return Err(acp_internal_error(
                "control channel closed during session establishment".into(),
            ));
        };
        match body {
            ControlBody::SessionReady {
                acp_session_id,
                result,
                receipt,
                ..
            } if receipt.attempt.id == expected_id
                && receipt.owner == self.peer_identity
                && native_stores_match(&receipt.store, &store)
                && receipt.attempt.same_source(&attempt) =>
            {
                Ok((acp_session_id, result))
            }
            ControlBody::EstablishmentFailed { receipt, error, .. }
                if receipt.attempt.id == expected_id
                    && receipt.owner == self.peer_identity
                    && native_stores_match(&receipt.store, &store)
                    && receipt.attempt.same_source(&attempt) =>
            {
                Err(acp_error_from_value(Arc::unwrap_or_clone(error)))
            }
            ControlBody::HandshakeFailed {
                method: failed,
                error,
                ..
            } if failed == method => Err(acp_error_from_value(error)),
            _ => Err(acp_internal_error(
                "control handshake did not match session establishment".into(),
            )),
        }
    }

    /// Obtain the runner's committed identity without touching agent session state.
    pub(super) async fn resume_session(&self) -> Result<String, agent_client_protocol::Error> {
        // Capture admission authority before requesting the immutable cached result.
        let expected = self
            .expected_attempt()
            .ok_or_else(|| acp_internal_error("resume has no captured native authority".into()))?;
        let store = self
            .establishment_context
            .lock()
            .expect("native establishment context")
            .0
            .clone();
        self.send(ControlBody::ResumeSession)
            .await
            .map_err(|e| acp_internal_error(format!("control write failed: {e}")))?;
        match self.receive_handshake().await {
            Some(ControlBody::SessionReady {
                acp_session_id,
                receipt,
                ..
            }) if receipt.attempt.id == expected
                && receipt.owner == self.peer_identity
                && native_stores_match(&receipt.store, &store) =>
            {
                Ok(acp_session_id)
            }
            Some(ControlBody::EstablishmentFailed { error, receipt, .. })
                if receipt.attempt.id == expected
                    && receipt.owner == self.peer_identity
                    && native_stores_match(&receipt.store, &store) =>
            {
                Err(acp_error_from_value(Arc::unwrap_or_clone(error)))
            }
            Some(ControlBody::HandshakeFailed { method, error, .. })
                if method == "resume_session" =>
            {
                Err(acp_error_from_value(error))
            }
            _ => Err(acp_internal_error(
                "control channel closed during resume".into(),
            )),
        }
    }

    pub async fn session_replayed(&self) -> bool {
        self.projection.wait_wire().await
    }

    pub(super) fn mark_session_replayed(&self, marker: SessionReplayed) {
        self.projection
            .close_wire(marker.attempt_id, marker.closure, marker.delivery);
    }

    pub fn deliver_prompt_completion(&self, marker: PromptCompletedMarker) {
        let mut settled = self.settled.lock().expect("settled mutex poisoned");
        if settled.as_ref().is_some_and(|outcome| {
            marker.prompt_req_id == Some(outcome.prompt_req_id)
                && marker.correlation == outcome.correlation
        }) {
            let outcome = settled.take().expect("matching original completion");
            let _ = outcome.tx.send(outcome.result);
        }
    }

    pub(super) fn deliver_native_lost(&self) {
        let mut completion = self.completion.lock().expect("completion mutex poisoned");
        if matches!(*completion, PromptCompletion::Pending { .. }) {
            if let PromptCompletion::Pending { tx, .. } =
                std::mem::replace(&mut *completion, PromptCompletion::LocalIdle)
            {
                let _ = tx.send(ControlPromptResult::NativeLost);
            }
        }
    }

    /// Transfer terminal ownership before the command loop arms a local turn.
    pub(super) fn supersede_adopted_turn(&self) {
        let mut completion = self.completion.lock().expect("completion mutex poisoned");
        if matches!(*completion, PromptCompletion::Adopted(_)) {
            *completion = PromptCompletion::LocalIdle;
        }
    }

    /// Drop a local waiter the daemon abandons before the runner completes the
    /// turn, so the next local prompt is not refused as a duplicate. The
    /// runner's late `PromptCompleted` for the abandoned id is then ignored.
    #[cfg(test)]
    pub fn release_local_prompt(&self) {
        let mut completion = self.completion.lock().expect("completion mutex poisoned");
        if let PromptCompletion::Pending { prompt_req_id, .. } = &*completion {
            if prompt_req_id.is_none() {
                self.abandoned_starts.fetch_add(1, AtomicOrdering::Relaxed);
            }
            *completion = PromptCompletion::LocalIdle;
        }
    }

    /// Registers the completion waiter before sending the `Prompt` frame. A
    /// waiter already pending is refused locally, without a frame.
    pub async fn prompt(
        &self,
        request: serde_json::Value,
        scope: crate::acp::establishment::NativeRequestScope,
    ) -> Result<oneshot::Receiver<ControlPromptResult>, AcpError> {
        self.connection_state.admit(|| ())?;
        let correlation = scope.correlation();
        let pending_scope = scope.clone();
        let wire = control_protocol::encode_frame(&ControlBody::Prompt { request, scope })
            .map_err(|error| {
                warn!(target: "acp.protocol", ?error, "prompt encoding refused");
                AcpError::Protocol("prompt exceeds runner control capacity".into())
            })?;
        let rx = self.connection_state.admit(|| {
            let mut completion = self.completion.lock().expect("completion mutex poisoned");
            if matches!(*completion, PromptCompletion::Pending { .. }) {
                return Err(AcpError::Protocol(
                    "a local prompt is already awaiting completion".into(),
                ));
            }
            let (tx, rx) = oneshot::channel();
            *completion = PromptCompletion::Pending {
                prompt_req_id: None,
                scope: pending_scope,
                window_id: None,
                tx,
            };
            Ok(rx)
        })??;
        debug!(target: "acp.protocol", "prompt completion waiter installed");
        if self.send_encoded(&wire, false, correlation).await.is_err() {
            let mut completion = self.completion.lock().expect("completion mutex poisoned");
            if matches!(*completion, PromptCompletion::Pending { .. }) {
                *completion = PromptCompletion::LocalIdle;
            }
        }
        Ok(rx)
    }

    pub async fn cancel(
        &self,
        scope: crate::acp::establishment::NativeRequestScope,
    ) -> Result<(), AcpError> {
        self.send(ControlBody::Cancel { scope }).await
    }

    pub(super) async fn cancel_session(
        &self,
        parent_session_id: String,
        session_id: String,
        scope: crate::acp::establishment::NativeRequestScope,
    ) -> bool {
        self.send(ControlBody::CancelSession {
            parent_session_id,
            session_id,
            scope,
        })
        .await
        .is_ok()
    }
}

/// A newborn must publish its own declaration; never retrofit a retained record.
pub(super) async fn wait_runner_registration(
    session_id: &str,
    expected_owner: crate::acp::runner_lifecycle::RunnerIdentity,
    newborn: bool,
    deadline: Option<tokio::time::Instant>,
) -> Result<(), AcpError> {
    let deadline =
        deadline.unwrap_or_else(|| tokio::time::Instant::now() + runner_socket_deadline());
    let unconfirmed = || {
        AcpError::RetainedRuntimeUnavailable(Box::new(
            crate::process::worker_registry::ControlAdmissionRefusal::unconfirmed(Some(
                expected_owner,
            )),
        ))
    };
    loop {
        let observed = {
            let registry =
                crate::process::worker_registry::registry_lock_until(session_id, deadline)
                    .await
                    .map_err(|error| {
                        if error.is::<crate::process::worker_registry::RegistryBusy>() {
                            AcpError::RegistryBusy
                        } else {
                            unconfirmed()
                        }
                    })?;
            registry.record()
        };
        match observed {
            Ok(Some(record)) if expected_owner.owns_record(&record) => {
                if let Some(refusal) =
                    crate::process::worker_registry::control_protocol_refusal(&record)
                {
                    return Err(AcpError::RetainedRuntimeUnavailable(Box::new(refusal)));
                }
                return Ok(());
            }
            Ok(Some(record))
                if !newborn
                    || crate::process::worker_registry::retained_process_may_be_alive(&record) =>
            {
                return Err(unconfirmed());
            }
            Ok(None) if !newborn => return Err(unconfirmed()),
            Err(error) => {
                warn!(target: "acp.protocol", ?error, "runner registration observation failed");
                return Err(unconfirmed());
            }
            Ok(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(unconfirmed());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Dial one protocol6 socket and bind its actual peer before trusting Hello.
pub(super) async fn connect_runner_control(
    control_path: &std::path::Path,
    session_label: String,
    state: Arc<super::SessionState>,
    prompt_in_flight: Arc<std::sync::atomic::AtomicBool>,
    expected_owner: crate::acp::runner_lifecycle::RunnerIdentity,
    projection: Arc<crate::acp::event_sender::ProjectionState>,
) -> Result<(Arc<DaemonControlClient>, tokio::io::DuplexStream), AcpError> {
    let terminal_claim = Arc::clone(&state.terminal_claim);
    let bound = runner_socket_deadline();
    let refused = |reason, observed_protocol| {
        AcpError::RetainedRuntimeUnavailable(Box::new(
            crate::process::worker_registry::ControlAdmissionRefusal {
                reason,
                owner: Some(expected_owner),
                declared_protocol: Some(control_protocol::CONTROL_PROTOCOL_VERSION),
                observed_protocol,
                route_fingerprint: Some(
                    crate::process::worker_registry::control_route_fingerprint(control_path),
                ),
            },
        ))
    };
    let unconfirmed = || {
        refused(
            crate::process::worker_registry::ControlRefusalReason::OwnershipUnconfirmed,
            None,
        )
    };
    let dial = async {
        let stream = loop {
            match tokio::net::UnixStream::connect(control_path).await {
                Ok(stream) => break stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await
                }
                Err(error) => {
                    warn!(target: "acp.protocol", ?error, "runner control connection failed");
                    return Err(unconfirmed());
                }
            }
        };
        if crate::process::worker::connected_peer_pid(&stream) != Some(expected_owner.pid) {
            return Err(unconfirmed());
        }
        let birth = crate::process::process_birth_identity(expected_owner.pid)
            .map_err(|error| {
                warn!(target: "acp.protocol", ?error, "runner peer birth observation failed");
                unconfirmed()
            })?
            .ok_or_else(unconfirmed)?;
        if Some(crate::process::process_birth_fingerprint(&birth))
            != expected_owner.birth_fingerprint
        {
            return Err(unconfirmed());
        }
        let peer_process = crate::process::CapturedProcess::capture(expected_owner.pid, &birth)
            .map_err(|error| {
                warn!(target: "acp.protocol", ?error, "runner peer capture failed");
                unconfirmed()
            })?
            .ok_or_else(unconfirmed)?;
        let (mut read_half, mut write_half) = stream.into_split();
        let (prompt_head, native_autonomous) = match control_protocol::read_frame(&mut read_half)
            .await
        {
            Ok(Some(ControlBody::Hello {
                control_protocol_version,
                session_id,
                prompt_head,
                native_autonomous,
            })) if control_protocol_version == control_protocol::CONTROL_PROTOCOL_VERSION
                && session_id == session_label =>
            {
                if let Some(snapshot) = &native_autonomous {
                    snapshot.validate().map_err(|_| unconfirmed())?;
                    if snapshot
                        .started
                        .evidence
                        .physical_source
                        .and_then(|source| source.witness.owner)
                        != Some(expected_owner)
                    {
                        return Err(unconfirmed());
                    }
                }
                (
                    prompt_head.filter(|head| {
                        head.scope.owner() == Some(expected_owner)
                            && head.scope.correlation().is_some()
                    }),
                    native_autonomous,
                )
            }
            Ok(Some(ControlBody::Hello {
                control_protocol_version,
                ..
            })) => {
                warn!(target: "acp.protocol", session = %session_label, protocol = control_protocol_version, "runner Hello identity or protocol mismatch");
                let reason =
                    if control_protocol_version != control_protocol::CONTROL_PROTOCOL_VERSION {
                        crate::process::worker_registry::ControlRefusalReason::ProtocolIncompatible
                    } else {
                        crate::process::worker_registry::ControlRefusalReason::OwnershipUnconfirmed
                    };
                return Err(refused(reason, Some(control_protocol_version)));
            }
            Ok(Some(frame)) => {
                warn!(target: "acp.protocol", frame_kind = ?std::mem::discriminant(&frame), "runner sent a non-Hello frame before admission");
                return Err(unconfirmed());
            }
            Ok(None) => return Err(AcpError::AttachInterrupted),
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                    )
                }) =>
            {
                return Err(AcpError::AttachInterrupted);
            }
            Err(error) => {
                warn!(target: "acp.protocol", ?error, "runner Hello decoding failed");
                return Err(unconfirmed());
            }
        };
        control_protocol::write_frame(
            &mut write_half,
            &ControlBody::Attach {
                control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
            },
        )
        .await
        .map_err(|error| {
            warn!(target: "acp.protocol", ?error, "runner Attach write failed");
            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                )
            }) {
                AcpError::AttachInterrupted
            } else {
                unconfirmed()
            }
        })?;
        Ok((
            read_half,
            write_half,
            peer_process,
            prompt_head,
            native_autonomous,
        ))
    };
    let (mut read_half, write_half, peer_process, prompt_head, mut native_autonomous) =
        tokio::time::timeout(bound, dial)
            .await
            .map_err(|_| AcpError::AttachTimedOut)??;

    info!(
        target: "acp.protocol",
        session = %session_label,
        "runner control channel6 attached; runner owns the ACP protocol"
    );

    // 64 KiB matches the stdio pipe size.
    let (crate_side, shim_side) = tokio::io::duplex(64 * 1024);
    let (shim_read, shim_write) = tokio::io::split(shim_side);
    let shim_write = Arc::new(Mutex::new(shim_write));
    let correlation = Arc::new(std::sync::Mutex::new(ShimCorrelation::default()));
    let reverse_changed = Arc::new(tokio::sync::Notify::new());

    let raw_fd = write_half.as_ref().as_raw_fd();
    let write_half = Arc::new(Mutex::new(write_half));

    let reader_prompt_in_flight = prompt_in_flight.clone();
    let (hs_tx, hs_rx) = mpsc::channel::<ControlBody>(8);
    let completion = Arc::new(std::sync::Mutex::new(PromptCompletion::Adopted(
        prompt_head,
    )));
    let reader_completion = completion.clone();
    let abandoned_starts = Arc::new(AtomicUsize::new(0));
    let reader_abandoned_starts = abandoned_starts.clone();
    let settled = Arc::new(std::sync::Mutex::new(None));
    let reader_settled = settled.clone();
    let reader_session = session_label.clone();
    let reader_shim_write = shim_write.clone();
    let reader_correlation = correlation.clone();
    let reader_reverse_changed = Arc::clone(&reverse_changed);
    let ingress = Arc::new(SessionIngress::with_original_quota(Arc::clone(
        &state.original_quota,
    )));
    let connection_state = Arc::new(ConnectionState::default());
    #[cfg(any(test, debug_assertions))]
    let _ = connection_state.test_shim.set(shim_write.clone());
    let reader_ingress = ingress.clone();
    let reader_connection_state = connection_state.clone();
    let native_cache = Arc::new(AtomicBool::new(false));
    let native_ready = Arc::new(AtomicBool::new(false));
    let reader_native_cache = native_cache.clone();
    let reader_native_ready = native_ready.clone();
    let reader_projection = Arc::clone(&projection);
    let application = Arc::new(std::sync::Mutex::new(None));
    let reader_application = Arc::clone(&application);
    let establishment_context = Arc::new(std::sync::Mutex::new((None, None)));
    let reader_establishment_context = Arc::clone(&establishment_context);
    let closed_locally = Arc::new(AtomicBool::new(false));
    let loss = Arc::new(std::sync::OnceLock::new());
    let (reader_closed_locally, reader_loss) = (closed_locally.clone(), loss.clone());
    let proxied = Arc::new(AtomicBool::new(false));
    #[cfg(test)]
    let disconnected = tokio_util::sync::CancellationToken::new();
    #[cfg(test)]
    let reader_disconnected = disconnected.clone();
    let client = Arc::new(DaemonControlClient {
        correlation: Arc::clone(&correlation),
        reverse_changed,
        ingress,
        connection_state,
        projection,
        establishment_context,
        application,
        write: write_half,
        handshake_rx: Mutex::new(hs_rx),
        native_cache,
        native_ready,
        completion,
        abandoned_starts,
        settled,
        raw_fd,
        peer_identity: expected_owner,
        peer_process,
        closed_locally,
        loss,
        prompt_in_flight,
        proxied,
        #[cfg(test)]
        disconnected,
    });
    let _ = client.connection_state.control.set(Arc::downgrade(&client));
    #[cfg(any(test, debug_assertions))]
    let _ = client
        .connection_state
        .test_terminal
        .set(Arc::clone(&terminal_claim));
    #[cfg(any(test, debug_assertions))]
    let _ = client
        .connection_state
        .test_in_flight
        .set(Arc::clone(&client.prompt_in_flight));
    let reader_control = Arc::downgrade(&client);
    tokio::spawn(async move {
        let record_loss = |io_error| {
            if reader_closed_locally.load(AtomicOrdering::Acquire) {
                return;
            }
            let turn_in_flight = reader_prompt_in_flight.load(AtomicOrdering::Relaxed);
            warn!(
                target: "acp.protocol",
                session = %reader_session,
                io_error = ?io_error,
                turn_in_flight,
                "runner closed the control channel"
            );
            let _ = reader_loss.set((io_error, turn_in_flight));
        };
        async {
            let mut native_loss_relayed = false;
            let mut adapter_baseline_applied = false;
            loop {
                match control_protocol::read_frame_with_size(&mut read_half).await {
                    Ok(Some((ControlBody::OriginalEstablishment { invocation }, _))) => {
                        let context = reader_establishment_context.lock()
                            .expect("native establishment context").clone();
                        let expected_attempt = reader_projection.attempt();
                        let expected = context.1.as_ref()
                            .and_then(|scope: &crate::acp::state::NativeObservationScope| scope.choice.as_ref())
                            .and_then(|choice| choice.authority.map(|key| key.id))
                            .or_else(|| expected_attempt.as_ref().map(|attempt| attempt.id));
                        if expected != Some(invocation.attempt.id) {
                            continue;
                        }
                        // Original source survives rebase; this grants no Current permission.
                        if invocation.owner != expected_owner
                            || invocation.owner.birth_fingerprint.is_none()
                            || invocation.attempt.session_id != reader_session
                            || invocation.attempt.producer.is_none()
                            || expected_attempt.as_deref().is_none_or(|expected| {
                                !expected.same_source(&invocation.attempt)
                                    || expected.destination != invocation.attempt.destination
                            })
                            || !native_stores_match(&invocation.store, &context.0)
                            || invocation.replay.closed
                            || invocation.replay.lost
                            || !matches!(invocation.outcome,
                                crate::acp::establishment::NativeEstablishmentOutcome::Failed {
                                    reason: crate::acp::establishment::EstablishmentBlockReason::OutcomeUnknown,
                                })
                            || !reader_projection.observe_original_invocation(Arc::clone(&invocation.attempt))
                            || !reader_ingress.authorize_original(
                                Arc::clone(&invocation.attempt), invocation.owner,
                                invocation.store.clone(), None,
                            )
                        {
                            reader_projection.lost();
                            return;
                        }
                    }
                    // The SDK credits this only after earlier queued frames.
                    Ok(Some((ControlBody::AdapterFramesShed { count }, _))) => {
                        let line = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": ADAPTER_FRAMES_SHED_METHOD,
                            "params": { "count": count },
                        });
                        if !shim_write_line_releasing(
                            &reader_shim_write, &line, &reader_settled, &reader_connection_state,
                        ).await { return; }
                    }
                    Ok(Some((
                        frame @ (ControlBody::Initialized { .. }
                        | ControlBody::SessionReady { .. }
                        | ControlBody::HandshakeFailed { .. }
                        | ControlBody::EstablishmentFailed { .. }),
                        _,
                    ))) => {
                        if matches!(&frame, ControlBody::Initialized { .. }) {
                            reader_connection_state.received_managed_initialize();
                        }
                        let captured = match &frame {
                            ControlBody::SessionReady {
                                receipt, original_delivery, delivery,
                                acp_session_id, result, postimage, ..
                            } => {
                                let expected = receipt.postimage(receipt.attempt.context).ok();
                                if receipt.session_id() != Some(acp_session_id.as_str())
                                    || receipt.attempt.target.resulting_session_id(result).ok() != Some(acp_session_id.as_str())
                                    || postimage.as_deref() != expected.as_ref()
                                {
                                    reader_projection.lost();
                                    return;
                                }
                                Some((receipt, *original_delivery, *delivery))
                            }
                            ControlBody::EstablishmentFailed {
                                receipt, original_delivery, delivery, ..
                            } => Some((receipt, *original_delivery, *delivery)),
                            _ => None,
                        };
                        if let Some((receipt, original, delivery)) = captured {
                            let context = reader_establishment_context.lock()
                                .expect("native establishment context").clone();
                            let expected = context.1.as_ref().and_then(|scope| scope.choice.as_ref())
                                .and_then(|choice| choice.authority.map(|key| key.id))
                                .or_else(|| reader_projection.attempt().map(|attempt| attempt.id));
                            if expected != Some(receipt.attempt.id) {
                                // A delayed old frame cannot release or resolve the new attempt.
                                continue;
                            }
                            if receipt.owner != expected_owner
                                || receipt.owner.birth_fingerprint.is_none()
                                || receipt.attempt.session_id != reader_session
                                || receipt.attempt.producer.is_none()
                                || !native_stores_match(&receipt.store, &context.0)
                                || !reader_projection.receipt(Arc::clone(receipt), original, delivery)
                            {
                                reader_projection.lost();
                                return;
                            }
                            if receipt.replay.closed && !reader_connection_state.sdk_is_closing() {
                                let mut application = reader_application.lock()
                                    .expect("native response application");
                                if let Some(slot) = application.as_mut() {
                                    if slot.attempt == receipt.attempt.id && slot.completed.is_none() {
                                        reader_connection_state.begin_completed_outcome();
                                        slot.completed = Some(HandshakeApplication(Arc::clone(&reader_connection_state)));
                                    }
                                }
                            }
                        }
                        match &frame {
                            ControlBody::SessionReady { receipt, postimage, .. } => {
                                let authorized = reader_ingress.authorize_original(
                                    Arc::clone(&receipt.attempt), receipt.owner,
                                    receipt.store.clone(), postimage.clone(),
                                );
                                if !authorized && !reader_ingress.failed_original_matches(
                                    &receipt.attempt, receipt.owner, receipt.store.as_ref(),
                                ) {
                                    reader_projection.lost();
                                    return;
                                }
                                if authorized {
                                    let constructor = {
                                        let context = reader_establishment_context.lock()
                                            .expect("native establishment context");
                                        context.1.as_ref()
                                            .map(|scope| (scope.context, Arc::clone(&scope.fence)))
                                    };
                                    if let Some((context, fence)) = constructor
                                        .filter(|(context, _)| *context == receipt.attempt.context)
                                    {
                                        if !reader_ingress.authorize_constructor(
                                            &receipt.attempt, context, fence,
                                        ) {
                                            reader_projection.lost();
                                            return;
                                        }
                                    }
                                }
                            }
                            ControlBody::EstablishmentFailed {
                                receipt,
                                error,
                                origin: control_protocol::HandshakeFailureOrigin::NativeResponse,
                                original_delivery: true,
                                ..
                            } => {
                                *reader_connection_state.original_establishment_rejection
                                    .lock().expect("original establishment rejection") =
                                    Some((receipt.attempt.id, Arc::clone(error)));
                                reader_ingress.revoke_requests();
                                reader_connection_state.decline_establishment();
                            }
                            ControlBody::EstablishmentFailed { .. } => {
                                reader_ingress.revoke_requests();
                                reader_connection_state.decline_establishment();
                            }
                            _ => {}
                        }
                        if let ControlBody::SessionReady {
                            acp_session_id,
                            native_channel,
                            adapter_frames,
                            ..
                        } = &frame
                        {
                            reader_native_cache.store(true, AtomicOrdering::Release);
                            if let NativeChannelAvailability::Unavailable { cause } = native_channel
                            {
                                observe_native_loss(&reader_connection_state, *cause);
                            }
                            reader_native_ready.store(
                                matches!(native_channel, NativeChannelAvailability::Available)
                                    && !reader_ingress.has_failed()
                                    && reader_connection_state.loss().is_none(),
                                AtomicOrdering::Release,
                            );
                            if !adapter_baseline_applied {
                                reader_ingress.skip_adapter_frames(*adapter_frames);
                                adapter_baseline_applied = true;
                            }
                            reader_ingress.resolve(None, acp_session_id.clone().into());
                            #[cfg(any(test, debug_assertions))]
                            if reader_native_ready.load(AtomicOrdering::Acquire) {
                                if let Some(observer) = reader_connection_state.test_native_session_seen.lock().unwrap().take() {
                                    let _ = observer.send(());
                                }
                            }
                        }
                        let replay_autonomous = if let ControlBody::SessionReady { receipt, .. } = &frame {
                            native_autonomous.take().filter(|snapshot| {
                                receipt.session_id() == Some(snapshot.started.notification.session_id.as_str())
                                    && snapshot.started.evidence.physical_source.map(|physical| physical.witness)
                                        == crate::acp::state::NativeEventOrigin::owned_attempt(
                                            &receipt.attempt, Some(receipt.owner),
                                        )
                            })
                        } else { None };
                        if hs_tx.send(frame).await.is_err() {
                            return;
                        }
                        if let Some(snapshot) = replay_autonomous {
                            let Ok(wire_bytes) = snapshot.encoded_bytes() else {
                                reader_projection.lost();
                                return;
                            };
                            let envelope = control_protocol::NativeAutonomousSnapshotEnvelope { snapshot, wire_bytes };
                            let line = serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": control_protocol::NATIVE_AUTONOMOUS_SNAPSHOT_METHOD,
                                "params": envelope,
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write, &line, &reader_settled, &reader_connection_state,
                            ).await { return; }
                        }
                    }
                    Ok(Some((
                        ControlBody::NativeChannelLost {
                            cause,
                            cached_session,
                        },
                        _,
                    ))) => {
                        reader_native_cache.store(cached_session, AtomicOrdering::Release);
                        reader_native_ready.store(false, AtomicOrdering::Release);
                        observe_native_loss(&reader_connection_state, cause);
                        {
                            let mut correlation = reader_correlation.lock().expect("shim correlation");
                            correlation.forward.clear();
                            correlation.reverse.clear();
                        }
                        reader_reverse_changed.notify_waiters();
                        if !native_loss_relayed {
                            native_loss_relayed = true;
                            let marker = NativeChannelLostMarker::default();
                            let line = serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": marker.method(),
                                "params": {},
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &line,
                                &reader_settled,
                                &reader_connection_state,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                    Ok(Some((ControlBody::PromptStarted { prompt_req_id, correlation, window_id }, _))) => {
                        let mut completion =
                            reader_completion.lock().expect("completion mutex poisoned");
                        let abandoned = reader_abandoned_starts.load(AtomicOrdering::Relaxed);
                        if abandoned > 0 {
                            reader_abandoned_starts.store(abandoned - 1, AtomicOrdering::Relaxed);
                        } else if let PromptCompletion::Pending {
                            prompt_req_id: id @ None,
                            scope,
                            window_id: window,
                            ..
                        } = &mut *completion {
                            if scope.correlation() == correlation {
                                *id = Some(prompt_req_id);
                                *window = Some(window_id);
                                if let Some(local) = reader_connection_state
                                    .native_prompt_window.lock().unwrap().as_mut()
                                    .filter(|local| Some(local.correlation) == correlation)
                                {
                                    local.id = Some(window_id);
                                }
                            }
                        }
                    }
                    Ok(Some((
                        ControlBody::PromptCompleted {
                            prompt_req_id,
                            outcome,
                            evidence,
                        },
                        _,
                    ))) => {
                        #[cfg(any(test, debug_assertions))]
                        {
                            let gate = reader_connection_state.test_prompt_completed.lock().unwrap().take();
                            if let Some((entered, release)) = gate {
                                let _ = entered.send(());
                                tokio::select! {
                                    biased;
                                    _ = reader_connection_state.wait_callback_end() => return,
                                    released = release => if released.is_err() { return; },
                                }
                            }
                        }
                        let evidence = if matches!(outcome, control_protocol::PromptOutcome::Aborted) {
                            None
                        } else { evidence };
                        let waiter = {
                            let mut completion =
                                reader_completion.lock().expect("completion mutex poisoned");
                            match &*completion {
                                PromptCompletion::Pending {
                                    prompt_req_id: Some(id),
                                    scope,
                                    window_id,
                                    ..
                                } if *id == prompt_req_id && evidence.as_ref().is_none_or(|evidence| {
                                    evidence.prompt_req_id == prompt_req_id
                                        && evidence.scope == *scope && Some(evidence.window_id) == *window_id
                                }) => {
                                    match std::mem::replace(
                                        &mut *completion,
                                        PromptCompletion::LocalIdle,
                                    ) {
                                        PromptCompletion::Pending { tx, scope, .. } => Some((tx, scope.correlation())),
                                        _ => unreachable!(),
                                    }
                                }
                                _ => None,
                            }
                        };
                        if let Some((tx, correlation)) = waiter {
                            *reader_settled.lock().expect("settled mutex poisoned") = Some(LocalOutcome {
                                prompt_req_id,
                                correlation,
                                tx,
                                result: ControlPromptResult::Outcome { outcome, evidence },
                            });
                            let params = PromptCompletedMarker {
                                prompt_req_id: Some(prompt_req_id),
                                correlation,
                                ..PromptCompletedMarker::default()
                            };
                            let marker = CompletionMarkerLine {
                                jsonrpc: "2.0",
                                method: params.method(),
                                params: &params,
                            };
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &marker,
                                &reader_settled,
                                &reader_connection_state,
                            )
                            .await
                        {
                            return;
                        }
                        }
                        else if let Some(adopted) = prepare_adopted_completion(
                            prompt_req_id, outcome, evidence, &reader_completion,
                            &reader_prompt_in_flight, &terminal_claim,
                        ) {
                            let params = PromptCompletedMarker {
                                adopted: Some(Box::new(adopted)),
                                ..PromptCompletedMarker::default()
                            };
                            let marker = CompletionMarkerLine {
                                jsonrpc: "2.0",
                                method: params.method(),
                                params: &params,
                            };
                            if !shim_write_line_releasing(
                                &reader_shim_write, &marker, &reader_settled,
                                &reader_connection_state,
                            ).await {
                                return;
                            }
                        }
                    }
                    // Refuse invalid scopes without waiting behind Fresh or
                    // blocked SDK publication; duration capture never waits.
                    Ok(Some((
                        ControlBody::ServerCall {
                            call_id,
                            method,
                            params,
                            evidence,
                        },
                        _,
                    ))) => {
                        let callback = reader_ingress.capture_native_callback(
                            evidence,
                            params.get("sessionId").or_else(|| params.get(0))
                                .and_then(serde_json::Value::as_str),
                            &reader_connection_state,
                        );
                        if callback.is_none()
                            && (control_protocol::session_scoped_callback(&method, &params)
                                || method == "elicitation/create")
                        {
                            let Some(control) = reader_control.upgrade() else {
                                return;
                            };
                            if control.send(ControlBody::ServerError {
                                call_id,
                                error: control_protocol::JsonRpcError {
                                    code: control_protocol::INVALID_PARAMS,
                                    message: SessionIngress::request_refused().message,
                                    data: None,
                                },
                            }).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let synthetic = reader_connection_state.admit(|| {
                            let mut c = reader_correlation.lock().expect("shim correlation");
                            let id = c.synthetic_id();
                            let publication = if !c.reverse_exclusive && callback.is_some() {
                                reader_connection_state.callback_publication()
                            } else {
                                None
                            };
                            let admitted = publication.is_some();
                            c.reverse.insert(id, ReverseTicket {
                                call_id,
                                _publication: publication,
                                _parked: (admitted && (method == "session/request_permission"
                                    || (method == "elicitation/create"
                                        && control_protocol::session_scoped_callback(&method, &params))))
                                    .then(|| reader_ingress.park()),
                                admitted,
                                reply_started: false,
                                callback,
                            });
                            id
                        });
                        let Ok(synthetic) = synthetic else {
                            continue;
                        };
                        let line = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": synthetic,
                            "method": method,
                            "params": params,
                        });
                        if !shim_write_line_releasing(
                            &reader_shim_write,
                            &line,
                            &reader_settled,
                            &reader_connection_state,
                        )
                        .await
                        {
                            return;
                        }
                    }
                    // Preserve producer bytes across the private SDK transport
                    // without nesting or trusting any native accounting claim.
                    Ok(Some((ControlBody::Notify { method, mut params, replay, evidence }, wire_bytes))) => {
                        if let Some(replay) = &replay {
                            // Account for rejected replay too, but never expose a
                            // known-incomplete prefix as committed Native history.
                            if !reader_projection.frame(replay) {
                                continue;
                            }
                        }
                        // Only this daemon mints completion barriers and their classified payload.
                        if PromptCompletedMarker::matches_method(&method)
                            || NativeChannelLostMarker::matches_method(&method)
                            || method == control_protocol::NATIVE_AUTONOMOUS_SNAPSHOT_METHOD
                            || method == ADAPTER_FRAMES_SHED_METHOD
                        {
                            continue;
                        }
                        let replay_closed: Option<SessionReplayed> =
                            if SessionReplayed::matches_method(&method) {
                                if replay.is_some() {
                                    reader_projection.lost();
                                    continue;
                                }
                                match serde::Deserialize::deserialize(&params) {
                                    Ok(marker) => Some(marker),
                                    Err(_) => {
                                        reader_projection.lost();
                                        return;
                                    }
                                }
                            } else {
                                None
                            };
                        if method == "session/update" || method == crate::acp::state::AUTH_STATUS_UPDATE_METHOD
                            || crate::acp::control_protocol::NativeAutonomousPhase::from_method(&method).is_some() {
                            let metadata = serde_json::to_value(ControlIngressMetadata { wire_bytes, evidence })
                                .expect("private ingress metadata serializes");
                            match &mut params {
                                serde_json::Value::Object(fields) => {
                                    fields.insert(CONTROL_FRAME_BYTES_FIELD.into(), metadata);
                                }
                                serde_json::Value::Array(fields) => fields.push(metadata),
                                _ => {}
                            }
                        }
                        let mut line = serde_json::json!({"jsonrpc": "2.0"});
                        line["method"] = method.into();
                        line["params"] = params;
                        if !shim_write_line_releasing(
                            &reader_shim_write,
                            &line,
                            &reader_settled,
                            &reader_connection_state,
                        )
                        .await
                        {
                            return;
                        }
                        if let Some(marker) = replay_closed {
                            reader_projection.wire_forwarded(&marker);
                        }
                    }
                    Ok(Some((ControlBody::ServerCallSettled { call_id }, _))) => {
                        let removed = {
                            let mut correlation = reader_correlation.lock().expect("shim correlation");
                            let synthetic = correlation.reverse.iter().find_map(|(id, ticket)| {
                                (ticket.call_id == call_id && ticket.reply_started).then_some(*id)
                            });
                            synthetic.and_then(|id| correlation.reverse.remove(&id))
                        };
                        if removed.is_some() {
                            // Socket send alone cannot release Fresh's duration fence:
                            // the runner must finish its per-write source check first.
                            drop(removed);
                            if let Some(control) = reader_control.upgrade() {
                                control.reverse_changed.notify_waiters();
                            }
                        }
                    }
                    // Forward lane: resolve the crate's own pending request.
                    Ok(Some((ControlBody::AgentResult { call_id, result }, _))) => {
                        let ticket = reader_correlation.lock().expect("shim correlation")
                            .forward.remove(&ForwardKey::Runner(call_id));
                        if let Some(ForwardTicket::Runner { sdk_id }) = ticket {
                            let line = serde_json::json!({
                                "jsonrpc": "2.0", "id": sdk_id, "result": result,
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &line,
                                &reader_settled,
                                &reader_connection_state,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                    Ok(Some((ControlBody::AgentError { call_id, error, origin }, _))) => {
                        debug!(target: "acp.protocol", session = %reader_session, call_id, ?origin, code = error.code, "agent call failed");
                        let ticket = reader_correlation.lock().expect("shim correlation")
                            .forward.remove(&ForwardKey::Runner(call_id));
                        if let Some(ForwardTicket::Runner { sdk_id }) = ticket {
                            let line = serde_json::json!({
                                "jsonrpc": "2.0", "id": sdk_id, "error": error,
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &line,
                                &reader_settled,
                                &reader_connection_state,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        record_loss(None);
                        reader_connection_state.observe(
                            AcpConnectionSource::Control,
                            AcpConnectionCause::IncomingEnded,
                        );
                        return;
                    }
                    Err(error) => {
                        let cause = if let Some(io) = error.downcast_ref::<std::io::Error>() {
                            record_loss(Some(io.kind()));
                            AcpConnectionCause::ReadFailed
                        } else {
                            AcpConnectionCause::ProtocolEnded
                        };
                        reader_connection_state.observe(AcpConnectionSource::Control, cause);
                        debug!(target: "acp.protocol", session = %reader_session, %error, "runner control read ended");
                        return;
                    }
                }
            }
        }
        .await;
        reader_projection.control_ended();
        reader_connection_state.observe(
            crate::acp::state::AcpConnectionSource::Control,
            crate::acp::state::AcpConnectionCause::ForwardPumpEnded,
        );
        {
            let mut correlation = reader_correlation.lock().expect("shim correlation");
            correlation.forward.clear();
            correlation.reverse.clear();
        }
        reader_reverse_changed.notify_waiters();
        {
            let mut completion = reader_completion.lock().expect("completion mutex poisoned");
            // EOF aborts a pending waiter, not an already queued completion.
            if matches!(*completion, PromptCompletion::Pending { .. }) {
                *completion = PromptCompletion::LocalIdle;
            }
        }
        #[cfg(test)]
        reader_disconnected.cancel();
        let mut shim_write = reader_shim_write.lock().await;
        let _ = shim_write.shutdown().await;
    });

    // Crate output: a line with `method` is a forward request, anything else
    // answers a reverse call.
    let pump_control = client.clone();
    let pump_shim_write = shim_write.clone();
    let pump_correlation = correlation.clone();
    let pump_session = session_label.clone();
    let pump_connection_state = client.connection_state.clone();
    tokio::spawn(async move {
        let _end = EndControlPump(Arc::clone(&pump_control));
        let mut reader = tokio::io::BufReader::new(shim_read);
        let mut line = String::new();
        loop {
            line.clear();
            match tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line).await {
                Ok(0) => {
                    pump_control.close_sdk_route(
                        AcpConnectionSource::Control,
                        AcpConnectionCause::ForwardPumpEnded,
                    );
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    pump_control.close_sdk_route(
                        AcpConnectionSource::Control,
                        AcpConnectionCause::ForwardPumpEnded,
                    );
                    debug!(
                        target: "acp.protocol",
                        session = %pump_session,
                        "shim transport read ended: {error}"
                    );
                    return;
                }
            }
            // The native-loss receipt settled application scopes. SDK-private
            // pre-loss callbacks may finish/drop later, but cannot allocate a
            // forwarded ID or re-enter native I/O after observed loss.
            if pump_connection_state.loss().is_some()
                || pump_connection_state.driver_finished()
                || pump_connection_state.is_stopping()
            {
                continue;
            }
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            #[cfg(any(test, debug_assertions))]
            if let Some(observer) = pump_connection_state
                .test_sdk_output
                .lock()
                .unwrap()
                .as_ref()
            {
                let _ = observer.send(value.clone());
            }
            let mut forward = None;
            #[cfg(any(test, debug_assertions))]
            let mut reverse_reply = false;
            let frame = if let Some(method) = value
                .get("method")
                .and_then(|method| method.as_str())
                .map(str::to_owned)
            {
                let Some(id) = value.get_mut("id").map(std::mem::take) else {
                    continue;
                };
                let Ok(sdk_id) = serde_json::from_value::<RequestId>(id) else {
                    continue;
                };
                let params = value
                    .get_mut("params")
                    .map(std::mem::take)
                    .unwrap_or(serde_json::Value::Null);
                let prepared = pump_connection_state
                    .admit(|| pump_control.prepare_forward(sdk_id, method, params));
                let Ok(Some((sdk_id, call_id, frame))) = prepared else {
                    continue;
                };
                forward = Some((sdk_id, call_id));
                frame
            } else {
                let Some(synthetic) = value.get("id").and_then(|id| id.as_i64()) else {
                    continue;
                };
                let Some(call_id) = ({
                    let mut correlation = pump_correlation.lock().expect("shim correlation");
                    correlation.reverse.get_mut(&synthetic).and_then(|ticket| {
                        if ticket.reply_started {
                            None
                        } else {
                            ticket.reply_started = true;
                            Some(ticket.call_id)
                        }
                    })
                }) else {
                    continue;
                };
                #[cfg(any(test, debug_assertions))]
                {
                    reverse_reply = true;
                }
                match value.get("error") {
                    Some(error) if !error.is_null() => ControlBody::ServerError {
                        call_id,
                        error: serde_json::from_value(error.clone()).unwrap_or_else(|_| {
                            control_protocol::JsonRpcError::new(
                                control_protocol::INTERNAL_ERROR,
                                "handler produced a malformed error",
                            )
                        }),
                    },
                    _ => ControlBody::ServerResult {
                        call_id,
                        result: value
                            .get("result")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                    },
                }
            };

            let wire = match control_protocol::encode_frame(&frame) {
                Ok(wire) => wire,
                Err(error) => {
                    if let Some((id, call_id)) = forward.take() {
                        pump_control.cancel_forward(&id, call_id);
                        let response = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": control_protocol::INTERNAL_ERROR,
                                "message": format!("request exceeds control transport capacity: {error}"),
                            },
                        });
                        // The reader's teardown closes this half too, so a
                        // failure here does not mean the crate is gone.
                        if !shim_write_line(&pump_shim_write, &response).await {
                            pump_connection_state.observe(
                                crate::acp::state::AcpConnectionSource::Control,
                                crate::acp::state::AcpConnectionCause::ForwardPumpEnded,
                            );
                            // SAFETY: pump_write retains this exact socket.
                            unsafe { libc::shutdown(raw_fd, libc::SHUT_RDWR) };
                            return;
                        }
                        continue;
                    }
                    let call_id = match frame {
                        ControlBody::ServerResult { call_id, .. }
                        | ControlBody::ServerError { call_id, .. } => call_id,
                        _ => unreachable!("only server replies reach the reverse fallback"),
                    };
                    let fallback = ControlBody::ServerError {
                        call_id,
                        error: control_protocol::JsonRpcError::new(
                            control_protocol::INTERNAL_ERROR,
                            format!("daemon response exceeds control transport capacity: {error}"),
                        ),
                    };
                    match control_protocol::encode_frame(&fallback) {
                        Ok(wire) => wire,
                        Err(_) => return,
                    }
                }
            };

            drop(frame);
            drop(value);
            if let Some((_, call_id)) = &forward {
                let registered = pump_connection_state.admit(|| {
                    pump_correlation
                        .lock()
                        .expect("shim correlation")
                        .forward
                        .contains_key(&ForwardKey::Runner(*call_id))
                });
                if !matches!(registered, Ok(true)) {
                    continue;
                }
            }
            #[cfg(any(test, debug_assertions))]
            if reverse_reply {
                let gate = pump_connection_state
                    .test_reverse_send
                    .lock()
                    .unwrap()
                    .take();
                if let Some((entered, release)) = gate {
                    let _ = entered.send(());
                    tokio::select! {
                        biased;
                        _ = pump_connection_state.wait_callback_end() => return,
                        released = release => if released.is_err() { return; },
                    }
                }
            }
            if pump_control.send_encoded(&wire, false, None).await.is_err() {
                if let Some((sdk_id, call_id)) = forward {
                    pump_control.cancel_forward(&sdk_id, call_id);
                }
                if pump_connection_state
                    .loss()
                    .is_some_and(|loss| loss.source == AcpConnectionSource::Native)
                {
                    continue;
                }
                return;
            }
        }
    });

    Ok((client, crate_side))
}

/// Unknown successful stop reasons retain the existing completion fallback.
pub(super) fn control_outcome_reason(
    outcome: &crate::acp::control_protocol::PromptOutcome,
) -> &'static str {
    use crate::acp::control_protocol::PromptOutcome;
    match outcome {
        PromptOutcome::Completed {
            stop_reason: Some(r),
        } => match r.as_str() {
            // The adapter spells it both ways.
            "rate_limited" | "rate_limit" => "rate_limited",
            "cancelled" => "cancelled",
            "max_tokens" => "max_tokens",
            "refusal" => "refusal",
            "max_turn_requests" => "max_turn_requests",
            _ => "prompt_complete",
        },
        PromptOutcome::Completed { stop_reason: None } => "prompt_complete",
        PromptOutcome::Error { .. } | PromptOutcome::Aborted => "prompt_failed",
    }
}

fn adopted_prompt_completion(
    outcome: control_protocol::PromptOutcome,
) -> (Option<control_protocol::AdoptedPromptDiagnostic>, String) {
    let reason = control_outcome_reason(&outcome);
    match prompt_outcome_to_response(outcome) {
        Ok(_) => (None, reason.into()),
        Err(error) => {
            if error.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED
                && super::is_authentication_failure(&error.message)
            {
                (
                    control_protocol::AdoptedPromptDiagnostic::new(Event::auth_required(
                        super::errors::public_error_message(&error),
                    )),
                    reason.into(),
                )
            } else if let Some(info) =
                classify_rate_limit_error(&error, None, crate::time::Timestamp::now())
            {
                (
                    control_protocol::AdoptedPromptDiagnostic::new(Event::RateLimit { info }),
                    "rate_limited".into(),
                )
            } else {
                warn!(target: "acp.protocol", error = ?error, "adopted prompt failed; preserving runner and conversation");
                (
                    control_protocol::AdoptedPromptDiagnostic::new(prompt_runtime_error(
                        &error,
                        crate::session::ErrorEvidenceSource::RunnerCompletion,
                    )),
                    "prompt_failed".into(),
                )
            }
        }
    }
}

fn matches_adopted_head(
    head: &control_protocol::NativePromptHead,
    prompt_req_id: i64,
    evidence: Option<&control_protocol::NativePromptCompletionEvidence>,
) -> bool {
    head.prompt_req_id == prompt_req_id
        && evidence.is_none_or(|evidence| {
            evidence.scope == head.scope && evidence.window_id == head.window_id
        })
}

fn completion_correlation(
    evidence: &control_protocol::NativePromptCompletionEvidence,
    peer: crate::acp::runner_lifecycle::RunnerIdentity,
) -> Option<crate::acp::establishment::NativeOperationCorrelation> {
    use crate::acp::establishment::NativeRequestScope;
    let receipt = &evidence.receipt;
    if receipt.owner != peer
        || peer.birth_fingerprint.is_none()
        || receipt.attempt.producer.is_none()
        || !receipt.replay.closed
        || receipt.replay.lost
        || !receipt.session_id().is_some_and(|sid| !sid.is_empty())
        || evidence.scope.owner() != Some(peer)
        || evidence.scope.origin(Some(receipt)) != Some(evidence.origin)
    {
        return None;
    }
    match &evidence.scope {
        NativeRequestScope::Operation { permission } => {
            if receipt
                .postimage(permission.session.postimage.context)
                .ok()?
                != permission.session.postimage
            {
                return None;
            }
        }
        NativeRequestScope::Original {
            attempt,
            owner,
            store,
            ..
        } => {
            if attempt.as_ref() != receipt.attempt.as_ref()
                || *owner != receipt.owner
                || !receipt.same_store(store.as_deref())
            {
                return None;
            }
        }
        _ => return None,
    }
    evidence.scope.correlation()
}

fn prepare_adopted_completion(
    prompt_req_id: i64,
    outcome: control_protocol::PromptOutcome,
    evidence: Option<Box<control_protocol::NativePromptCompletionEvidence>>,
    completion: &std::sync::Mutex<PromptCompletion>,
    in_flight: &std::sync::atomic::AtomicBool,
    terminal: &TerminalClaim,
) -> Option<control_protocol::AdoptedPromptCompletion> {
    use control_protocol::AdoptedPromptOutcomeKind;
    let outcome_kind = match &outcome {
        control_protocol::PromptOutcome::Completed { .. } => AdoptedPromptOutcomeKind::Completed,
        control_protocol::PromptOutcome::Error { .. } => AdoptedPromptOutcomeKind::Error,
        control_protocol::PromptOutcome::Aborted => AdoptedPromptOutcomeKind::Aborted,
    };
    let turn = {
        let completion = completion.lock().expect("completion mutex poisoned");
        match &*completion {
            PromptCompletion::Adopted(Some(head))
                if matches_adopted_head(head, prompt_req_id, evidence.as_deref())
                    && in_flight.load(AtomicOrdering::Acquire) =>
            {
                Some(terminal.current_turn())
            }
            _ => None,
        }
    };
    if turn.is_none()
        && (evidence.is_none() || matches!(outcome_kind, AdoptedPromptOutcomeKind::Aborted))
    {
        return None;
    }
    let (diagnostic, reason) = adopted_prompt_completion(outcome);
    Some(control_protocol::AdoptedPromptCompletion {
        turn,
        prompt_req_id,
        outcome_kind,
        diagnostic,
        reason,
        evidence,
    })
}

pub enum AdoptedCompletionPublication {
    Rejected,
    Historical,
    Settled(u64),
}

pub async fn publish_adopted_completion(
    adopted: control_protocol::AdoptedPromptCompletion,
    events: &crate::acp::event_sender::EventSender,
    control: &DaemonControlClient,
    in_flight: &std::sync::atomic::AtomicBool,
    terminal: &TerminalClaim,
    signals: impl FnOnce(
        &control_protocol::NativePromptCompletionEvidence,
    ) -> super::session_identity::OriginalTurnSignals,
    publication: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> AdoptedCompletionPublication {
    use crate::acp::event_sender::EventMetadata;
    use crate::acp::protocol::{
        AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation,
    };
    use control_protocol::AdoptedPromptOutcomeKind;
    let control_protocol::AdoptedPromptCompletion {
        turn,
        prompt_req_id,
        outcome_kind,
        mut diagnostic,
        mut reason,
        evidence,
    } = adopted;
    let correlation = evidence
        .as_deref()
        .and_then(|evidence| completion_correlation(evidence, control.peer_identity));
    if evidence
        .as_ref()
        .is_some_and(|evidence| evidence.prompt_req_id != prompt_req_id)
        || (evidence.is_some() && correlation.is_none())
    {
        return AdoptedCompletionPublication::Rejected;
    }
    let signals = evidence.as_deref().map(signals).unwrap_or_default();
    if matches!(outcome_kind, AdoptedPromptOutcomeKind::Error) {
        if let Some(error) = &signals.error {
            let previous = diagnostic.take().map(|diagnostic| diagnostic.into_event());
            let message = match previous.as_ref() {
                Some(
                    Event::PromptRuntimeError { message, .. }
                    | Event::AgentStartupError { message, .. },
                ) => message.as_str(),
                Some(Event::RateLimit { info }) => info.status.as_str(),
                _ => "Prompt failed",
            };
            let event = if let Some(info) =
                super::rate_limit::turn_error_limit(error, message, signals.reset.as_ref())
            {
                reason = "rate_limited".into();
                Event::RateLimit { info }
            } else {
                reason = "prompt_failed".into();
                if error.kind == crate::acp::aoe_meta::TurnErrorKind::AuthRequired {
                    Event::auth_required(message)
                } else {
                    prompt_runtime_error(
                        &acp_internal_error(message.into()),
                        crate::session::ErrorEvidenceSource::RunnerCompletion,
                    )
                }
            };
            diagnostic = control_protocol::AdoptedPromptDiagnostic::new(event);
        }
    }
    if signals.proxy_reset
        && signals.error.is_none()
        && matches!(outcome_kind, AdoptedPromptOutcomeKind::Completed)
        && reason == "prompt_complete"
    {
        if let Some(reset) = &signals.reset {
            reason = "rate_limited".into();
            diagnostic = control_protocol::AdoptedPromptDiagnostic::new(Event::RateLimit {
                info: reset.to_limit(),
            });
        }
    }
    let native_outcome = match (evidence.as_ref(), outcome_kind) {
        (Some(_), AdoptedPromptOutcomeKind::Completed) => Some(AcpOriginalRequestResult::Succeeded),
        (Some(_), AdoptedPromptOutcomeKind::Error) => Some(AcpOriginalRequestResult::Failed),
        _ => None,
    };
    let local_correlation = {
        let completion = control
            .completion
            .lock()
            .expect("completion mutex poisoned");
        match &*completion {
            PromptCompletion::Adopted(Some(head))
                if turn.is_some()
                    && matches_adopted_head(head, prompt_req_id, evidence.as_deref()) =>
            {
                head.scope.correlation()
            }
            _ => None,
        }
    };
    let mut metadata = EventMetadata::history();
    if let Some(outcome) = native_outcome {
        let evidence = evidence.as_ref().expect("qualified Native result");
        metadata.native_origin = Some(evidence.origin);
        metadata.native_prompt_id = Some(evidence.prompt_req_id);
        metadata.operation = Some(AcpOperationMetadata {
            correlation: correlation.expect("validated original correlation"),
            outcome: Some(outcome),
        });
        metadata.prompt_observation = Some(AcpPromptObservation::Written {
            window_id: evidence.window_id,
        });
        metadata.output_uncertainty = evidence.uncertain_output.then_some(evidence.window_id);
    } else if let Some(correlation) = local_correlation {
        metadata.operation = Some(AcpOperationMetadata {
            correlation,
            outcome: None,
        });
    } else {
        return AdoptedCompletionPublication::Rejected;
    }
    let sender = events.with_metadata(metadata);
    let failed = matches!(reason.as_str(), "prompt_failed" | "rate_limited");
    let local_turn = {
        let completion = control
            .completion
            .lock()
            .expect("completion mutex poisoned");
        let local_match = matches!(&*completion, PromptCompletion::Adopted(Some(head))
            if matches_adopted_head(head, prompt_req_id, evidence.as_deref()))
            && in_flight.load(AtomicOrdering::Acquire);
        turn.filter(|_| local_match)
            .filter(|turn| terminal.claim_epoch(*turn, failed))
    };
    if local_turn.is_none() && native_outcome.is_none() {
        return AdoptedCompletionPublication::Rejected;
    }
    let _publication = if local_turn.is_some() {
        publication
    } else {
        None
    };
    if let Some(diagnostic) = &mut diagnostic {
        diagnostic
            .inherit_rate_limit_hint(|| signals.reset.map(|reset| (reset.window, reset.resets_at)));
    }
    if let Some(event) = diagnostic {
        if sender.send(event.into_event()).await.is_err() {
            return AdoptedCompletionPublication::Rejected;
        }
    }
    if sender
        .send(Event::Stopped {
            reason,
            initiator: None,
        })
        .await
        .is_err()
    {
        return AdoptedCompletionPublication::Rejected;
    }
    if let Some(turn) = local_turn {
        if terminal.publish_claimed(turn, failed, || {
            in_flight.store(false, AtomicOrdering::Release);
        }) {
            return AdoptedCompletionPublication::Settled(turn);
        }
    }
    if native_outcome.is_some() {
        AdoptedCompletionPublication::Historical
    } else {
        AdoptedCompletionPublication::Rejected
    }
}

/// Same result shape as the crate `send_request` it replaces.
pub(super) async fn establish_session<Resp: serde::de::DeserializeOwned>(
    control: &DaemonControlClient,
    method: &str,
    request: &impl serde::Serialize,
) -> agent_client_protocol::Result<Resp> {
    let params = serde_json::to_value(request)
        .map_err(|e| acp_internal_error(format!("serialize {method} params: {e}")))?;
    let (id, result) = control.establish_session(method, params).await?;
    serde::Deserialize::deserialize(result.as_ref()).or_else(|error| {
        // A bad picker description cannot undo a confirmed session/new.
        if method == "session/new"
            && !id.is_empty()
            && result.get("sessionId").and_then(serde_json::Value::as_str) == Some(id.as_str())
            && (result.get("configOptions").is_some() || result.get("modes").is_some())
        {
            let mut response = Arc::unwrap_or_clone(result);
            if let Some(fields) = response.as_object_mut() {
                fields.remove("configOptions");
                fields.remove("modes");
            }
            if let Ok(response) = serde_json::from_value(response) {
                warn!(target: "acp.protocol", %error, "ignoring invalid session/new picker descriptions");
                return Ok(response);
            }
        }
        Err(acp_internal_error(format!("deserialize {method} result: {error}")))
    })
}

fn native_stores_match(
    left: &Option<crate::session::ExecutionBinding>,
    right: &Option<crate::session::ExecutionBinding>,
) -> bool {
    left == right
        && left.as_ref().map(|store| store.exported_default_store)
            == right.as_ref().map(|store| store.exported_default_store)
}

/// Preserve private error code/data for structured classifiers. An abort is
/// an unsuccessful operation, not a synthetic successful `end_turn`.
pub(super) fn prompt_outcome_to_response(
    outcome: control_protocol::PromptOutcome,
) -> Result<PromptResponse, agent_client_protocol::Error> {
    use control_protocol::PromptOutcome;
    // `PromptResponse` is `#[non_exhaustive]`, so it is deserialized.
    let build = |stop: &str| {
        serde_json::from_value::<PromptResponse>(serde_json::json!({ "stopReason": stop }))
            .map_err(|e| acp_internal_error(format!("build prompt response: {e}")))
    };
    match outcome {
        PromptOutcome::Completed { stop_reason } => {
            build(stop_reason.as_deref().unwrap_or("end_turn"))
        }
        PromptOutcome::Aborted => Err(acp_internal_error(
            "prompt aborted before completion".into(),
        )),
        PromptOutcome::Error {
            code,
            message,
            data,
        } => {
            let mut error = agent_client_protocol::Error::new(code, message);
            error.data = data;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};

    fn bind(tmp: &tempfile::TempDir) -> (std::path::PathBuf, UnixListener) {
        let control = crate::process::worker::control_socket_sibling(&tmp.path().join("s.sock"));
        let listener = UnixListener::bind(&control).unwrap();
        (control, listener)
    }

    /// Accept one daemon and greet it as runner `session`.
    async fn accept_hello(listener: &UnixListener, session: &str, version: u32) -> UnixStream {
        let (mut peer, _) = listener.accept().await.unwrap();
        let hello = ControlBody::Hello {
            control_protocol_version: version,
            session_id: session.into(),
            prompt_head: None,
            native_autonomous: None,
        };
        let _ = control_protocol::write_frame(&mut peer, &hello).await;
        peer
    }

    fn fixture_owner() -> crate::acp::runner_lifecycle::RunnerIdentity {
        let pid = std::process::id();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .unwrap();
        crate::acp::runner_lifecycle::RunnerIdentity {
            pid,
            generation: 1,
            birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
        }
    }

    async fn connect(
        control: &std::path::Path,
        session: &str,
        terminal: Arc<TerminalClaim>,
        in_flight: bool,
    ) -> Result<(Arc<DaemonControlClient>, tokio::io::DuplexStream), AcpError> {
        let in_flight = Arc::new(AtomicBool::new(in_flight));
        connect_runner_control(
            control,
            session.into(),
            Arc::new(super::super::SessionState {
                terminal_claim: terminal,
                ..Default::default()
            }),
            in_flight,
            fixture_owner(),
            Arc::new(crate::acp::event_sender::ProjectionState::read_only(None)),
        )
        .await
    }

    #[tokio::test]
    async fn oversized_reverse_reply_becomes_error_without_poisoning_connection() {
        use tokio::io::AsyncWriteExt;
        let tmp = tempfile::Builder::new()
            .prefix("aoe-ctl-")
            .tempdir_in("/tmp")
            .unwrap();
        let (control, listener) = bind(&tmp);
        let fake = tokio::spawn(async move {
            let stream = accept_hello(
                &listener,
                "oversize",
                control_protocol::CONTROL_PROTOCOL_VERSION,
            )
            .await;
            let (mut read, mut write) = stream.into_split();
            let _ = control_protocol::read_frame(&mut read).await.unwrap();
            for call_id in [41, 42] {
                let call = ControlBody::ServerCall {
                    call_id,
                    method: "fs/read_text_file".into(),
                    params: serde_json::json!({}),
                    evidence: control_protocol::NativeNotifyEvidence::default(),
                };
                control_protocol::write_frame(&mut write, &call)
                    .await
                    .unwrap();
                let reply = control_protocol::read_frame(&mut read)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(match (call_id, reply) {
                    (41, ControlBody::ServerError { call_id: 41, error }) =>
                        error.code == control_protocol::INTERNAL_ERROR,
                    (
                        42,
                        ControlBody::ServerResult {
                            call_id: 42,
                            result,
                        },
                    ) => result == serde_json::json!({"ok": true}),
                    _ => false,
                });
            }
        });

        let (_, crate_side) = connect(&control, "oversize", Arc::new(TerminalClaim::new()), false)
            .await
            .unwrap();
        let (read, mut write) = tokio::io::split(crate_side);
        let mut read = BufReader::new(read);
        let huge = "x".repeat(control_protocol::MAX_CONTROL_FRAME_BYTES as usize);
        for result in [
            serde_json::json!({"content": huge}),
            serde_json::json!({"ok": true}),
        ] {
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            let call: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let mut response = serde_json::to_vec(&serde_json::json!({
                "jsonrpc": "2.0", "id": call["id"], "result": result,
            }))
            .unwrap();
            response.push(b'\n');
            write.write_all(&response).await.unwrap();
        }
        fake.await.unwrap();
    }

    /// A shed marker keeps its place among the buffered adapter frames, so it
    /// credits only after the frames sent before it.
    #[tokio::test]
    async fn a_shed_marker_keeps_its_stream_position() {
        let tmp = tempfile::tempdir().unwrap();
        let (control, listener) = bind(&tmp);
        let fake = tokio::spawn(async move {
            let mut peer = accept_hello(
                &listener,
                "shed",
                control_protocol::CONTROL_PROTOCOL_VERSION,
            )
            .await;
            let forged = ControlBody::Notify {
                method: ADAPTER_FRAMES_SHED_METHOD.into(),
                params: serde_json::json!({ "count": 100 }),
                replay: None,
                evidence: Default::default(),
            };
            control_protocol::write_frame(&mut peer, &forged)
                .await
                .unwrap();
            for n in 1..=2 {
                let body = ControlBody::Notify {
                    method: "x/frame".into(),
                    params: serde_json::json!({ "n": n }),
                    replay: None,
                    evidence: Default::default(),
                };
                control_protocol::write_frame(&mut peer, &body)
                    .await
                    .unwrap();
            }
            control_protocol::write_frame(&mut peer, &ControlBody::AdapterFramesShed { count: 3 })
                .await
                .unwrap();
            peer
        });
        let (client, crate_side) = connect(&control, "shed", Arc::new(TerminalClaim::new()), false)
            .await
            .unwrap();
        let _peer = fake.await.unwrap();
        let mut lines = BufReader::new(crate_side).lines();
        let mut seen = Vec::new();
        for _ in 0..3 {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("the reader relays every frame")
                .unwrap()
                .expect("stream open");
            seen.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
        }
        let methods: Vec<_> = seen.iter().map(|v| v["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["x/frame", "x/frame", ADAPTER_FRAMES_SHED_METHOD]);
        assert_eq!(seen[2]["params"]["count"], 3);
        assert_eq!(
            client.ingress.take_discarded_adapter_frames(),
            0,
            "the reader credits nothing itself"
        );
    }

    #[tokio::test]
    async fn runner_control_eof_closes_transport_and_cancels_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let (control, listener) = bind(&tmp);
        let fake = tokio::spawn(async move {
            let mut peer =
                accept_hello(&listener, "eof", control_protocol::CONTROL_PROTOCOL_VERSION).await;
            assert!(matches!(
                control_protocol::read_frame(&mut peer).await.unwrap(),
                Some(ControlBody::Attach { .. })
            ));
            assert!(matches!(
                control_protocol::read_frame(&mut peer).await.unwrap(),
                Some(ControlBody::Prompt { .. })
            ));
        });
        let (client, crate_side) = connect(&control, "eof", Arc::new(TerminalClaim::new()), false)
            .await
            .unwrap();
        let completion = client
            .prompt(
                serde_json::json!({}),
                crate::acp::establishment::NativeRequestScope::Observation,
            )
            .await
            .unwrap();
        fake.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), completion)
            .await
            .expect("prompt completion must resolve after control EOF")
            .is_err());
        let (mut crate_read, _crate_write) = tokio::io::split(crate_side);
        let mut byte = [0_u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(1), crate_read.read(&mut byte))
            .await
            .expect("crate transport must observe control EOF");
        assert_eq!(read.unwrap(), 0);
    }

    /// EOF can be read before `establish` marks the validated proxy hello. The
    /// loss still reports the proxy, so the order is forced here: the reader
    /// records the loss first, the mark lands after.
    #[tokio::test]
    async fn control_loss_reports_a_proxy_hello_validated_after_eof() {
        let tmp = tempfile::tempdir().unwrap();
        let (control, listener) = bind(&tmp);
        let fake = tokio::spawn(async move {
            let mut peer = accept_hello(
                &listener,
                "late",
                control_protocol::CONTROL_PROTOCOL_VERSION,
            )
            .await;
            assert!(matches!(
                control_protocol::read_frame(&mut peer).await.unwrap(),
                Some(ControlBody::Attach { .. })
            ));
        });
        let (client, _crate_side) =
            connect(&control, "late", Arc::new(TerminalClaim::new()), false)
                .await
                .unwrap();
        fake.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), client.disconnected.cancelled())
            .await
            .expect("reader must observe control EOF");
        let handle = client.loss_handle();
        assert!(!handle.get().expect("loss recorded").proxied);
        client.mark_proxied();
        assert!(handle.get().expect("loss recorded").proxied);
    }

    /// An untrusted Hello, an absent socket, or a hard dial error yields no
    /// client, no terminal claim, and no event.
    #[tokio::test]
    #[serial_test::serial]
    async fn failed_attach_leaves_guard_unclaimed() {
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "AOE_ACP_RUNNER_SOCKET_TIMEOUT_MS",
            "150",
        )]);
        let tmp = tempfile::Builder::new()
            .prefix("aoe-ctl-")
            .tempdir_in("/tmp")
            .unwrap();
        let (mismatch, listener) = bind(&tmp);
        let fake = tokio::spawn(async move { accept_hello(&listener, "s", 999).await });
        let absent =
            crate::process::worker::control_socket_sibling(&tmp.path().join("absent.sock"));
        let overlong = tmp.path().join("x".repeat(200));
        use crate::process::worker_registry::ControlRefusalReason;
        for (path, expected) in [
            (&mismatch, ControlRefusalReason::ProtocolIncompatible),
            (&absent, ControlRefusalReason::OwnershipUnconfirmed),
            (&overlong, ControlRefusalReason::OwnershipUnconfirmed),
        ] {
            let guard = Arc::new(TerminalClaim::new());
            let Err(error) = connect(path, "s", guard.clone(), false).await else {
                panic!("attach to {} must fail", path.display());
            };
            let AcpError::RetainedRuntimeUnavailable(refusal) = error else {
                panic!("attach failures must preserve typed non-destructive refusal");
            };
            assert_eq!(refusal.reason, expected);
            assert_eq!(refusal.owner, Some(fixture_owner()));
            assert!(!guard.claimed());
        }
        let _ = fake.await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_runner_on_another_protocol_version_fails_with_a_mismatch_error() {
        use crate::process::worker_registry::ControlRefusalReason;
        for version in [5, 6, control_protocol::CONTROL_PROTOCOL_VERSION + 1] {
            let tmp = tempfile::Builder::new()
                .prefix("aoe-protocol-refusal-")
                .tempdir_in("/tmp")
                .unwrap();
            let (socket, listener) = bind(&tmp);
            let peer = tokio::spawn(async move {
                let mut stream = accept_hello(&listener, "s", version).await;
                assert!(
                    matches!(control_protocol::read_frame(&mut stream).await, Ok(None)),
                    "an incompatible Hello cannot receive Attach or a Native mutation"
                );
            });
            let terminal = Arc::new(TerminalClaim::new());
            let error = match connect(&socket, "s", terminal.clone(), false).await {
                Err(error) => error,
                Ok(_) => panic!("protocol {version} must be refused before attachment"),
            };
            let AcpError::RetainedRuntimeUnavailable(refusal) = error else {
                panic!("protocol mismatch must preserve typed non-destructive refusal");
            };
            assert_eq!(refusal.reason, ControlRefusalReason::ProtocolIncompatible);
            assert_eq!(refusal.owner, Some(fixture_owner()));
            assert!(!terminal.claimed());
            peer.await.unwrap();
        }
    }
}
