//! The v3 runner control socket: connecting, establishing a session, and
//! routing ACP frames over it.

use crate::acp::control_protocol::{
    self, AgentErrorOrigin, ControlBody, PromptCompletedMarker, SessionReplayed,
};
use agent_client_protocol::v1::schema::PromptResponse;
use agent_client_protocol::JsonRpcMessage as _;
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tracing::{debug, info, warn};

use super::errors::{acp_error_from_value, acp_internal_error, AcpError};
use super::lifecycle::TerminalClaim;
use super::runner::runner_socket_deadline;
use super::session_identity::{
    SessionIngress, ADAPTER_FRAMES_SHED_METHOD, CONTROL_FRAME_BYTES_FIELD, PROMPT_STARTED_METHOD,
};
use crate::acp::provider_switch::{PromptCandidate, PromptValidationOrigin};
use crate::acp::state::TurnIdentity;

/// Canonical runner identity retained through both local and adopted delivery.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RunnerPromptCompletion {
    pub(super) request_id: i64,
    pub(super) outcome: control_protocol::PromptOutcome,
}

/// An admitted prompt waiting for the runner to assign its canonical id.
pub(super) struct PromptDispatch {
    pub(super) origin: PromptValidationOrigin,
    pub(super) native_session_id: String,
    pub(super) turn: TurnIdentity,
}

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
pub(super) struct DaemonControlClient {
    pub(super) ingress: Arc<SessionIngress>,
    write: Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    handshake_rx: Mutex<mpsc::Receiver<ControlBody>>,
    sessions_established: AtomicU64,
    sessions_replayed: watch::Sender<u64>,
    pub(super) completion: Arc<std::sync::Mutex<PromptCompletion>>,
    /// Released waiters whose `PromptStarted` has not arrived. The runner
    /// starts prompts in order, so the next that many starts belong to them.
    /// Only touched under the `completion` lock.
    abandoned_starts: Arc<AtomicUsize>,
    /// Outcomes awaiting their ordered [`PromptCompletedMarker`].
    settled: Arc<std::sync::Mutex<VecDeque<CompletionDelivery>>>,
    raw_fd: RawFd,
    closed_locally: Arc<AtomicBool>,
    loss: Arc<std::sync::OnceLock<(Option<std::io::ErrorKind>, bool)>>,
    /// The agent sent a valid proxy hello on this connection.
    proxied: Arc<AtomicBool>,
    /// The proxy sent a `turn_error` of kind `auth_required` before the channel closed.
    sign_in_reported: Arc<AtomicBool>,
    pub(super) disconnected: tokio_util::sync::CancellationToken,
}

/// The runner side ended a channel this daemon did not close. The runner may
/// still be alive and attachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControlLoss {
    /// `None` for a clean EOF.
    pub(crate) io_error: Option<std::io::ErrorKind>,
    pub(crate) turn_in_flight: bool,
    /// A proxied agent was behind the channel, so its loss is the proxy's.
    /// Read from the validated hello when the loss is read, never at EOF,
    /// which can beat the hello's handoff.
    pub(crate) proxied: bool,
    /// The proxy reported a missing sign-in before the channel closed.
    pub(crate) sign_in_reported: bool,
}

#[derive(Clone)]
pub(super) struct ControlLossHandle {
    loss: Arc<std::sync::OnceLock<(Option<std::io::ErrorKind>, bool)>>,
    proxied: Arc<AtomicBool>,
    sign_in_reported: Arc<AtomicBool>,
}

impl ControlLossHandle {
    pub(super) fn get(&self) -> Option<ControlLoss> {
        let &(io_error, turn_in_flight) = self.loss.get()?;
        Some(ControlLoss {
            io_error,
            turn_in_flight,
            proxied: self.proxied.load(AtomicOrdering::Acquire),
            sign_in_reported: self.sign_in_reported.load(AtomicOrdering::Acquire),
        })
    }
}

enum CompletionDelivery {
    Local(
        oneshot::Sender<RunnerPromptCompletion>,
        RunnerPromptCompletion,
    ),
    Adopted(RunnerPromptCompletion),
    /// An adopted completion this daemon has no turn for.
    Dropped,
}

pub(super) enum PromptCompletion {
    Adopted,
    Pending {
        // `None` until `PromptStarted`, so retained history read during send
        // cannot resolve this waiter.
        prompt_req_id: Option<i64>,
        tx: oneshot::Sender<RunnerPromptCompletion>,
        candidate: Option<PromptDispatch>,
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
    reverse: HashMap<i64, u64>,
    forward: HashMap<u64, ShimRequest>,
    /// Negative and descending so it never collides with a crate-minted id.
    next_synthetic: i64,
}

#[derive(Clone)]
struct ShimRequest {
    id: serde_json::Value,
    is_reset: bool,
}

// The ACP SDK only carries error data across the synthetic duplex.
const RESET_UNCONFIRMED_FIELD: &str = "_aoe_reset_unconfirmed";

pub(super) fn take_reset_unconfirmed(error: &mut agent_client_protocol::Error) -> bool {
    let Some(serde_json::Value::Object(fields)) = error.data.as_mut() else {
        return false;
    };
    let Some(unconfirmed) = fields
        .remove(RESET_UNCONFIRMED_FIELD)
        .and_then(|value| value.as_bool())
    else {
        return false;
    };
    error.data = fields.remove("original");
    unconfirmed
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

/// Drop the settled outcome, so its waiter aborts instead of waiting on a
/// marker that can no longer reach the crate.
fn release_settled(settled: &std::sync::Mutex<VecDeque<CompletionDelivery>>) {
    settled.lock().expect("settled mutex poisoned").clear();
}

/// A failed relay releases any local outcome whose marker can no longer arrive.
async fn shim_write_line_releasing<T: serde::Serialize + ?Sized>(
    duplex: &Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    value: &T,
    settled: &std::sync::Mutex<VecDeque<CompletionDelivery>>,
) -> bool {
    if shim_write_line(duplex, value).await {
        return true;
    }
    release_settled(settled);
    false
}

#[derive(Debug)]
pub(super) enum PromptStartError {
    NotSent(agent_client_protocol::Error),
    TransportClosed,
}

impl DaemonControlClient {
    pub(super) fn shutdown(&self) {
        self.closed_locally.store(true, AtomicOrdering::Release);
        // SAFETY: `self` keeps this exact socket alive for the call.
        unsafe { libc::shutdown(self.raw_fd, libc::SHUT_RDWR) };
    }

    pub(super) fn mark_proxied(&self) {
        self.proxied.store(true, AtomicOrdering::Release);
    }

    pub(super) fn mark_sign_in_reported(&self) {
        self.sign_in_reported.store(true, AtomicOrdering::Release);
    }

    pub(super) fn lost(&self) -> bool {
        self.loss.get().is_some()
    }

    pub(super) fn loss_handle(&self) -> ControlLossHandle {
        ControlLossHandle {
            loss: Arc::clone(&self.loss),
            proxied: Arc::clone(&self.proxied),
            sign_in_reported: Arc::clone(&self.sign_in_reported),
        }
    }

    async fn send(&self, body: ControlBody) -> Result<(), AcpError> {
        let mut w = self.write.lock().await;
        control_protocol::write_frame(&mut *w, &body)
            .await
            .map_err(|e| AcpError::Spawn(format!("control write failed: {e}")))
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
        match self.handshake_rx.lock().await.recv().await {
            Some(ControlBody::Initialized { result }) => Ok(result),
            Some(ControlBody::HandshakeFailed { error }) => Err(acp_error_from_value(error)),
            _ => Err(acp_internal_error(
                "control channel closed during initialize".into(),
            )),
        }
    }

    async fn establish_session(
        &self,
        method: &str,
        request: serde_json::Value,
    ) -> Result<(String, serde_json::Value), agent_client_protocol::Error> {
        self.send(ControlBody::EstablishSession {
            method: method.to_string(),
            request,
        })
        .await
        .map_err(|e| acp_internal_error(format!("control write failed: {e}")))?;
        match self.handshake_rx.lock().await.recv().await {
            Some(ControlBody::SessionReady {
                acp_session_id,
                result,
                ..
            }) => {
                self.sessions_established
                    .fetch_add(1, AtomicOrdering::Relaxed);
                Ok((acp_session_id, result))
            }
            Some(ControlBody::HandshakeFailed { error }) => Err(acp_error_from_value(error)),
            _ => Err(acp_internal_error(
                "control channel closed during session establishment".into(),
            )),
        }
    }

    /// Obtain the runner's committed identity without touching agent session state,
    /// and whether the runner keeps turn signals for an adopted turn.
    pub(super) async fn resume_session(
        &self,
    ) -> Result<(String, bool), agent_client_protocol::Error> {
        self.send(ControlBody::ResumeSession)
            .await
            .map_err(|e| acp_internal_error(format!("control write failed: {e}")))?;
        match self.handshake_rx.lock().await.recv().await {
            Some(ControlBody::SessionReady {
                acp_session_id,
                turn_signals_kept,
                ..
            }) => Ok((acp_session_id, turn_signals_kept)),
            Some(ControlBody::HandshakeFailed { error }) => Err(acp_error_from_value(error)),
            _ => Err(acp_internal_error(
                "control channel closed during resume".into(),
            )),
        }
    }

    /// Wait until the crate has applied the updates the runner queued ahead of
    /// every established session's replay barrier.
    pub(super) async fn session_replayed(&self) {
        let established = self.sessions_established.load(AtomicOrdering::Relaxed);
        let _ = self
            .sessions_replayed
            .subscribe()
            .wait_for(|replayed| *replayed >= established)
            .await;
    }

    pub(super) fn mark_session_replayed(&self, _: SessionReplayed) {
        self.sessions_replayed
            .send_modify(|replayed| *replayed += 1);
    }

    pub(super) fn ordered_prompt_completion_request_id(&self) -> Option<i64> {
        match self
            .settled
            .lock()
            .expect("settled mutex poisoned")
            .front()?
        {
            CompletionDelivery::Local(_, completion) | CompletionDelivery::Adopted(completion) => {
                Some(completion.request_id)
            }
            CompletionDelivery::Dropped => None,
        }
    }

    /// Releases the oldest settled completion when the crate reaches its marker.
    /// A local outcome goes to its waiter; an adopted one is returned only
    /// while this client still owns the adopted turn. `dropped` runs for one
    /// the reader discarded, after the kept frames ahead of it.
    pub(super) fn deliver_prompt_completion(
        &self,
        _: PromptCompletedMarker,
        mut delivered: impl FnMut(bool),
        dropped: impl FnOnce(),
    ) -> Option<RunnerPromptCompletion> {
        let completion = self.completion.lock().expect("completion mutex poisoned");
        let settled = self
            .settled
            .lock()
            .expect("settled mutex poisoned")
            .pop_front();
        match settled {
            Some(CompletionDelivery::Local(tx, outcome)) => {
                delivered(true);
                if tx.send(outcome).is_err() {
                    delivered(false);
                }
                None
            }
            Some(CompletionDelivery::Adopted(outcome))
                if matches!(*completion, PromptCompletion::Adopted) =>
            {
                delivered(true);
                Some(outcome)
            }
            Some(CompletionDelivery::Dropped) => {
                dropped();
                None
            }
            _ => None,
        }
    }

    /// Transfer terminal ownership before the command loop arms a local turn.
    pub(super) fn supersede_adopted_turn(&self) {
        let mut completion = self.completion.lock().expect("completion mutex poisoned");
        if matches!(*completion, PromptCompletion::Adopted) {
            *completion = PromptCompletion::LocalIdle;
        }
    }

    /// Drop a local waiter the daemon abandons before the runner completes the
    /// turn, so the next local prompt is not refused as a duplicate. The
    /// runner's late `PromptCompleted` for the abandoned id is then ignored.
    pub(super) fn release_local_prompt(&self) {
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
    pub(super) async fn prompt(
        &self,
        request: serde_json::Value,
        candidate: Option<PromptDispatch>,
    ) -> Result<oneshot::Receiver<RunnerPromptCompletion>, PromptStartError> {
        let frame = control_protocol::encode_frame(&ControlBody::Prompt { request })
            .map_err(|error| PromptStartError::NotSent(acp_internal_error(error.to_string())))?;
        let (tx, rx) = oneshot::channel();
        {
            let mut completion = self.completion.lock().expect("completion mutex poisoned");
            if matches!(*completion, PromptCompletion::Pending { .. }) {
                return Err(PromptStartError::NotSent(acp_internal_error(
                    "a local prompt is already awaiting completion".into(),
                )));
            }
            *completion = PromptCompletion::Pending {
                prompt_req_id: None,
                tx,
                candidate,
            };
        }
        debug!(target: "acp.protocol", "prompt completion waiter installed");
        let mut writer = self.write.lock().await;
        if control_protocol::write_encoded_frame(&mut *writer, &frame)
            .await
            .is_err()
        {
            *self.completion.lock().expect("completion mutex poisoned") =
                PromptCompletion::LocalIdle;
            return Err(PromptStartError::TransportClosed);
        }
        Ok(rx)
    }

    pub(super) async fn cancel(&self) -> Result<(), AcpError> {
        self.send(ControlBody::Cancel).await
    }

    pub(super) async fn cancel_session(&self, session_id: String) -> bool {
        self.send(ControlBody::CancelSession { session_id })
            .await
            .is_ok()
    }
}

/// Dial and validate one v3 runner control socket. Retry only startup races;
/// preserve all permanent I/O, framing, identity, and version failures.
pub(super) async fn connect_runner_control_v3(
    control_path: &std::path::Path,
    session_label: String,
    terminal_claim: Arc<TerminalClaim>,
    prompt_in_flight: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<(Arc<DaemonControlClient>, tokio::io::DuplexStream)> {
    let bound = runner_socket_deadline();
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
                    return Err(anyhow::anyhow!(
                        "connect runner control socket {}: {error}",
                        control_path.display()
                    ));
                }
            }
        };
        let (mut read_half, mut write_half) = stream.into_split();
        match control_protocol::read_frame(&mut read_half).await {
            Ok(Some(ControlBody::Hello {
                control_protocol_version,
                session_id,
            })) if control_protocol_version == control_protocol::CONTROL_PROTOCOL_VERSION
                && session_id == session_label => {}
            Ok(Some(ControlBody::Hello {
                control_protocol_version,
                session_id,
            })) => {
                return Err(anyhow::anyhow!(
                    "runner Hello mismatch: expected session {session_label:?} protocol v{}, got session {session_id:?} protocol v{control_protocol_version}",
                    control_protocol::CONTROL_PROTOCOL_VERSION
                ));
            }
            Ok(Some(frame)) => {
                return Err(anyhow::anyhow!("runner sent {:?} before Hello", frame));
            }
            Ok(None) => return Err(anyhow::anyhow!("runner closed before Hello")),
            Err(error) => return Err(anyhow::anyhow!("read runner Hello: {error}")),
        }
        control_protocol::write_frame(
            &mut write_half,
            &ControlBody::Attach {
                control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("write runner Attach: {error}"))?;
        Ok((read_half, write_half))
    };
    let (mut read_half, write_half) = tokio::time::timeout(bound, dial).await.map_err(|_| {
        anyhow::anyhow!(
            "timed out attaching runner control socket {}",
            control_path.display()
        )
    })??;

    info!(
        target: "acp.protocol",
        session = %session_label,
        "runner control channel v3 attached; runner owns the ACP protocol"
    );

    // 64 KiB matches the stdio pipe size.
    let (crate_side, shim_side) = tokio::io::duplex(64 * 1024);
    let (shim_read, shim_write) = tokio::io::split(shim_side);
    let shim_write = Arc::new(Mutex::new(shim_write));
    let correlation = Arc::new(Mutex::new(ShimCorrelation::default()));

    let raw_fd = write_half.as_ref().as_raw_fd();
    let write_half = Arc::new(Mutex::new(write_half));

    let reader_prompt_in_flight = prompt_in_flight.clone();
    let attached_in_flight = prompt_in_flight.load(AtomicOrdering::Relaxed);
    let (hs_tx, hs_rx) = mpsc::channel::<ControlBody>(8);
    let completion = Arc::new(std::sync::Mutex::new(PromptCompletion::Adopted));
    let reader_completion = completion.clone();
    let abandoned_starts = Arc::new(AtomicUsize::new(0));
    let reader_abandoned_starts = abandoned_starts.clone();
    let settled = Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let reader_settled = settled.clone();
    let reader_session = session_label.clone();
    let reader_shim_write = shim_write.clone();
    let reader_correlation = correlation.clone();
    let ingress = Arc::new(SessionIngress::default());
    let reader_ingress = ingress.clone();
    let closed_locally = Arc::new(AtomicBool::new(false));
    let loss = Arc::new(std::sync::OnceLock::new());
    let (reader_closed_locally, reader_loss) = (closed_locally.clone(), loss.clone());
    let proxied = Arc::new(AtomicBool::new(false));
    let sign_in_reported = Arc::new(AtomicBool::new(false));
    let disconnected = tokio_util::sync::CancellationToken::new();
    let reader_disconnected = disconnected.clone();
    tokio::spawn(async move {
        let _disconnected = reader_disconnected.drop_guard();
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
            loop {
                match control_protocol::read_frame_with_size(&mut read_half).await {
                    Ok(Some((
                        frame @ (ControlBody::Initialized { .. }
                        | ControlBody::SessionReady { .. }
                        | ControlBody::HandshakeFailed { .. }),
                        _,
                    ))) => {
                        if let ControlBody::SessionReady {
                            acp_session_id,
                            adapter_frames,
                            ..
                        } = &frame
                        {
                            reader_ingress.resolve(None, acp_session_id.clone().into());
                            reader_ingress.skip_adapter_frames(*adapter_frames);
                        }
                        if hs_tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                    // Relayed in stream position: crediting it here would run ahead
                    // of earlier frames still buffered for the crate.
                    Ok(Some((ControlBody::AdapterFramesShed { count }, _))) => {
                        let line = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": ADAPTER_FRAMES_SHED_METHOD,
                            "params": { "count": count },
                        });
                        if !shim_write_line_releasing(&reader_shim_write, &line, &reader_settled)
                            .await
                        {
                            return;
                        }
                    }
                    Ok(Some((ControlBody::PromptStarted { prompt_req_id }, _))) => {
                        let candidate = {
                            let mut completion =
                                reader_completion.lock().expect("completion mutex poisoned");
                            let abandoned = reader_abandoned_starts.load(AtomicOrdering::Relaxed);
                            if abandoned > 0 {
                                reader_abandoned_starts
                                    .store(abandoned - 1, AtomicOrdering::Relaxed);
                                None
                            } else if let PromptCompletion::Pending {
                                prompt_req_id: id @ None,
                                candidate,
                                ..
                            } = &mut *completion
                            {
                                *id = Some(prompt_req_id);
                                candidate.take().map(|dispatch| PromptCandidate {
                                    request_id: prompt_req_id,
                                    origin: dispatch.origin,
                                    native_session_id: dispatch.native_session_id,
                                    turn: dispatch.turn,
                                })
                            } else {
                                None
                            }
                        };
                        if let Some(candidate) = candidate {
                            let marker = serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": PROMPT_STARTED_METHOD,
                                "params": candidate,
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &marker,
                                &reader_settled,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                    Ok(Some((
                        ControlBody::PromptCompleted {
                            prompt_req_id,
                            outcome,
                        },
                        _,
                    ))) => {
                        let delivery = {
                            let mut completion =
                                reader_completion.lock().expect("completion mutex poisoned");
                            match &*completion {
                                PromptCompletion::Pending {
                                    prompt_req_id: Some(id),
                                    ..
                                } if *id == prompt_req_id => {
                                    match std::mem::replace(
                                        &mut *completion,
                                        PromptCompletion::LocalIdle,
                                    ) {
                                        PromptCompletion::Pending { tx, .. } => {
                                            CompletionDelivery::Local(
                                                tx,
                                                RunnerPromptCompletion {
                                                    request_id: prompt_req_id,
                                                    outcome,
                                                },
                                            )
                                        }
                                        _ => unreachable!(),
                                    }
                                }
                                PromptCompletion::Adopted => {
                                    if !reader_prompt_in_flight.load(AtomicOrdering::Relaxed) {
                                        // The adopted turn already closed here; the kept
                                        // windows may belong to a newer unprompted turn.
                                        if attached_in_flight {
                                            continue;
                                        }
                                        CompletionDelivery::Dropped
                                    } else if terminal_claim.claimed() {
                                        // The claimer already cleared the kept windows.
                                        reader_prompt_in_flight
                                            .store(false, AtomicOrdering::Relaxed);
                                        continue;
                                    } else {
                                        CompletionDelivery::Adopted(RunnerPromptCompletion {
                                            request_id: prompt_req_id,
                                            outcome,
                                        })
                                    }
                                }
                                _ => continue,
                            }
                        };
                        reader_settled
                            .lock()
                            .expect("settled mutex poisoned")
                            .push_back(delivery);
                        let marker = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": PromptCompletedMarker::default().method(),
                            "params": {},
                        });
                        if !shim_write_line_releasing(&reader_shim_write, &marker, &reader_settled)
                            .await
                        {
                            return;
                        }
                    }

                    // Reverse lane: served by the crate's request handlers. The
                    // ordered dispatcher starts each handler before reading the
                    // next frame, so SessionReady must publish its candidate first.
                    Ok(Some((
                        ControlBody::ServerCall {
                            call_id,
                            method,
                            params,
                        },
                        _,
                    ))) => {
                        let synthetic = {
                            let mut c = reader_correlation.lock().await;
                            let id = c.synthetic_id();
                            c.reverse.insert(id, call_id);
                            id
                        };
                        let line = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": synthetic,
                            "method": method,
                            "params": params,
                        });
                        if !shim_write_line_releasing(&reader_shim_write, &line, &reader_settled)
                            .await
                        {
                            return;
                        }
                    }
                    // Preserve producer bytes across the private SDK transport
                    // without nesting or trusting any native accounting claim.
                    Ok(Some((ControlBody::Notify { method, mut params }, wire_bytes))) => {
                        if PromptCompletedMarker::matches_method(&method)
                            || method == PROMPT_STARTED_METHOD
                        {
                            continue;
                        }
                        if method == "session/update" {
                            match &mut params {
                                serde_json::Value::Object(fields) => {
                                    fields.insert(
                                        CONTROL_FRAME_BYTES_FIELD.into(),
                                        wire_bytes.into(),
                                    );
                                }
                                serde_json::Value::Array(fields) => fields.push(wire_bytes.into()),
                                _ => {}
                            }
                        }
                        let mut line = serde_json::json!({"jsonrpc": "2.0"});
                        line["method"] = method.into();
                        line["params"] = params;
                        if !shim_write_line_releasing(&reader_shim_write, &line, &reader_settled)
                            .await
                        {
                            return;
                        }
                    }
                    // Forward lane: resolve the crate's own pending request.
                    Ok(Some((ControlBody::AgentResult { call_id, result }, _))) => {
                        let request = reader_correlation.lock().await.forward.remove(&call_id);
                        if let Some(ShimRequest { id, .. }) = request {
                            let line = serde_json::json!({
                                "jsonrpc": "2.0", "id": id, "result": result,
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &line,
                                &reader_settled,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                    Ok(Some((
                        ControlBody::AgentError {
                            call_id,
                            mut error,
                            origin,
                        },
                        _,
                    ))) => {
                        let request = reader_correlation.lock().await.forward.remove(&call_id);
                        if let Some(ShimRequest { id, is_reset }) = request {
                            if is_reset {
                                let unconfirmed = match origin {
                                    Some(AgentErrorOrigin::Adapter) => false,
                                    Some(AgentErrorOrigin::Runner) => true,
                                    // A detached runner from before the origin field can reattach.
                                    None => error.code == control_protocol::DAEMON_GONE,
                                };
                                let mut data =
                                    serde_json::json!({ RESET_UNCONFIRMED_FIELD: unconfirmed });
                                if let Some(original) = error.data.take() {
                                    data["original"] = original;
                                }
                                error.data = Some(data);
                            }
                            let line = serde_json::json!({
                                "jsonrpc": "2.0", "id": id, "error": error,
                            });
                            if !shim_write_line_releasing(
                                &reader_shim_write,
                                &line,
                                &reader_settled,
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
                        return;
                    }
                    Err(e) => match e.downcast_ref::<std::io::Error>() {
                        Some(io) => {
                            record_loss(Some(io.kind()));
                            return;
                        }
                        None => {
                            warn!(
                                target: "acp.protocol",
                                session = %reader_session,
                                "undecodable runner control frame: {e}"
                            );
                            return;
                        }
                    },
                }
            }
        }
        .await;
        {
            let mut completion = reader_completion.lock().expect("completion mutex poisoned");
            // EOF aborts a pending waiter, not an already queued completion.
            if matches!(*completion, PromptCompletion::Pending { .. }) {
                *completion = PromptCompletion::LocalIdle;
            }
        }
        let mut shim_write = reader_shim_write.lock().await;
        let _ = shim_write.shutdown().await;
    });

    // Crate output: a line with `method` is a forward request, anything else
    // answers a reverse call.
    let pump_write = write_half.clone();
    let pump_shim_write = shim_write.clone();
    let pump_correlation = correlation.clone();
    let pump_session = session_label.clone();
    tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(shim_read);
        let mut line = String::new();
        loop {
            line.clear();
            match tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line).await {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) => {
                    debug!(
                        target: "acp.protocol",
                        session = %pump_session,
                        "shim transport read ended: {error}"
                    );
                    return;
                }
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            let mut forward = None;
            let frame = if let Some(method) = value.get("method").and_then(|method| method.as_str())
            {
                let Some(id) = value.get("id").cloned() else {
                    continue;
                };
                let call_id = pump_correlation.lock().await.forward_id();
                forward = Some((
                    call_id,
                    ShimRequest {
                        id,
                        is_reset: method == "session/new",
                    },
                ));
                ControlBody::AgentCall {
                    call_id,
                    method: method.to_string(),
                    params: value
                        .get("params")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                }
            } else {
                let Some(synthetic) = value.get("id").and_then(|id| id.as_i64()) else {
                    continue;
                };
                let Some(call_id) = pump_correlation.lock().await.reverse.remove(&synthetic) else {
                    continue;
                };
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
                    if let Some((_, ShimRequest { id, .. })) = forward.take() {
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

            if let Some((call_id, request)) = forward.as_ref() {
                pump_correlation
                    .lock()
                    .await
                    .forward
                    .insert(*call_id, request.clone());
            }
            let write_failed = {
                let mut writer = pump_write.lock().await;
                if control_protocol::write_encoded_frame(&mut *writer, &wire)
                    .await
                    .is_err()
                {
                    let _ = writer.shutdown().await;
                    true
                } else {
                    false
                }
            };
            if write_failed {
                if let Some((call_id, ShimRequest { id, is_reset })) = forward {
                    pump_correlation.lock().await.forward.remove(&call_id);
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": control_protocol::DAEMON_GONE,
                            "message": "runner control transport closed",
                            "data": { RESET_UNCONFIRMED_FIELD: is_reset },
                        },
                    });
                    let _ = shim_write_line(&pump_shim_write, &response).await;
                }
                return;
            }
        }
    });

    Ok((
        Arc::new(DaemonControlClient {
            ingress,
            write: write_half,
            handshake_rx: Mutex::new(hs_rx),
            sessions_established: AtomicU64::new(0),
            sessions_replayed: watch::Sender::new(0),
            completion,
            abandoned_starts,
            settled,
            raw_fd,
            closed_locally,
            loss,
            proxied,
            sign_in_reported,
            disconnected,
        }),
        crate_side,
    ))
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

/// Same result shape as the crate `send_request` it replaces.
pub(super) async fn establish_session_v3<Resp: serde::de::DeserializeOwned>(
    control: &DaemonControlClient,
    method: &str,
    request: &impl serde::Serialize,
) -> Result<Resp, agent_client_protocol::Error> {
    let params = serde_json::to_value(request)
        .map_err(|e| acp_internal_error(format!("serialize {method} params: {e}")))?;
    let (_id, result) = control.establish_session(method, params).await?;
    serde_json::from_value(result)
        .map_err(|e| acp_internal_error(format!("deserialize {method} result: {e}")))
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
    use crate::acp::control_protocol::PromptOutcome;
    use crate::acp::state::Event;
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
        };
        let _ = control_protocol::write_frame(&mut peer, &hello).await;
        peer
    }

    async fn connect(
        control: &std::path::Path,
        session: &str,
        terminal: Arc<TerminalClaim>,
        in_flight: bool,
    ) -> anyhow::Result<(Arc<DaemonControlClient>, tokio::io::DuplexStream)> {
        let in_flight = Arc::new(AtomicBool::new(in_flight));
        connect_runner_control_v3(control, session.into(), terminal, in_flight).await
    }

    struct PromptControlPeer {
        client: Arc<DaemonControlClient>,
        peer: UnixStream,
        transport: BufReader<tokio::io::DuplexStream>,
        events: mpsc::Receiver<Event>,
        event_tx: mpsc::Sender<Event>,
        terminal: Arc<TerminalClaim>,
        in_flight: Arc<AtomicBool>,
        state: Arc<super::super::SessionState>,
        consumer: Option<super::super::connection::PromptTestSession>,
    }

    impl Drop for PromptControlPeer {
        fn drop(&mut self) {
            self.client.shutdown();
        }
    }

    impl PromptControlPeer {
        async fn new() -> Self {
            Self::attached(true).await
        }

        async fn attached(turn_in_flight: bool) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let (socket, listener) = bind(&tmp);
            let state = Arc::new(super::super::SessionState::default());
            let terminal = state.terminal_claim.clone();
            let (event_tx, events) = mpsc::channel(64);
            let in_flight = Arc::new(AtomicBool::new(turn_in_flight));
            let (client, peer) = tokio::join!(
                connect_runner_control_v3(
                    &socket,
                    "prompt".into(),
                    terminal.clone(),
                    in_flight.clone(),
                ),
                async {
                    let mut peer = accept_hello(
                        &listener,
                        "prompt",
                        control_protocol::CONTROL_PROTOCOL_VERSION,
                    )
                    .await;
                    assert!(matches!(
                        control_protocol::read_frame(&mut peer).await.unwrap(),
                        Some(ControlBody::Attach { .. })
                    ));
                    peer
                }
            );
            let (client, transport) = client.unwrap();
            Self {
                client,
                peer,
                transport: BufReader::new(transport),
                events,
                event_tx,
                terminal,
                in_flight,
                state,
                consumer: None,
            }
        }

        async fn consumer(&mut self) -> &super::super::connection::PromptTestSession {
            if self.consumer.is_none() {
                self.consumer = Some(
                    super::super::connection::PromptTestSession::new(
                        self.client.clone(),
                        self.state.clone(),
                        self.in_flight.clone(),
                        self.event_tx.clone(),
                    )
                    .await,
                );
            }
            self.consumer.as_ref().unwrap()
        }

        async fn take_consumer(&mut self) -> super::super::connection::PromptTestSession {
            self.consumer().await;
            self.consumer.take().unwrap()
        }

        async fn send(&mut self, frame: ControlBody) {
            control_protocol::write_frame(&mut self.peer, &frame)
                .await
                .unwrap();
        }

        async fn prompt(&mut self) -> oneshot::Receiver<RunnerPromptCompletion> {
            let rx = self
                .client
                .prompt(serde_json::json!({}), None)
                .await
                .unwrap();
            assert!(matches!(
                control_protocol::read_frame(&mut self.peer).await.unwrap(),
                Some(ControlBody::Prompt { .. })
            ));
            rx
        }

        async fn completed(&mut self, prompt_req_id: i64, reason: &str) {
            let outcome = end(reason);
            self.send(ControlBody::PromptCompleted {
                prompt_req_id,
                outcome,
            })
            .await;
        }

        /// The reader forwards Notify only after handling every earlier frame,
        /// so this is a deterministic barrier. Completion markers ahead of it
        /// are handled as the crate would.
        async fn drain(&mut self) -> usize {
            let mut markers = 0;
            self.send(ControlBody::Notify {
                method: "test/barrier".into(),
                params: serde_json::json!({}),
            })
            .await;
            loop {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(2), self.transport.read_line(&mut line))
                    .await
                    .expect("control reader must reach the notification barrier")
                    .unwrap();
                let notification: serde_json::Value = serde_json::from_str(&line).unwrap();
                if notification["method"] == "test/barrier" {
                    return markers;
                }
                assert_eq!(notification["method"], "_aoe/prompt_completed");
                markers += 1;
                let marker: PromptCompletedMarker =
                    serde_json::from_value(notification["params"].clone()).unwrap();
                let consumer = &self.consumer;
                let dropped = || {
                    if let Some(consumer) = consumer {
                        consumer.drop_kept_captures();
                    }
                };
                if let Some(outcome) =
                    self.client
                        .deliver_prompt_completion(marker, |_| {}, dropped)
                {
                    self.consumer().await.finish(outcome).await;
                }
            }
        }

        /// Drop the crate side so a reader relay fails as it would for a dead
        /// transport. The replacement only keeps the field typed.
        fn close_crate_side(&mut self) {
            let (dead, peer) = tokio::io::duplex(64);
            drop(peer);
            self.transport = BufReader::new(dead);
        }

        fn assert_local_terminal_ownership(&mut self) {
            assert!(self.in_flight.load(AtomicOrdering::Relaxed));
            assert!(!self.terminal.claimed());
        }
    }

    fn end(reason: &str) -> PromptOutcome {
        PromptOutcome::Completed {
            stop_reason: Some(reason.into()),
        }
    }

    #[tokio::test]
    async fn remote_turn_starts_after_a_backpressured_adopted_failure() {
        let mut peer = PromptControlPeer::new().await;
        let consumer = peer.take_consumer().await;
        let slots = peer
            .event_tx
            .reserve_many(peer.event_tx.max_capacity())
            .await
            .unwrap();
        let finish = consumer.finish(RunnerPromptCompletion {
            request_id: 7,
            outcome: PromptOutcome::Error {
                code: -32603,
                message: "request failed".into(),
                data: None,
            },
        });
        tokio::pin!(finish);
        let remote = consumer.remote_message(serde_json::json!({
            "sessionId": "sid-adopted",
            "update": {"sessionUpdate":"user_message_chunk",
                       "content":{"type":"text","text":"follow up"}}
        }));
        tokio::pin!(remote);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut finish => panic!("the failure must wait for event capacity"),
                _ = peer.state.terminal_publication_waiting.notified() => {}
            }
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(remote.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            drop(slots);
            tokio::join!(&mut finish, &mut remote);
        })
        .await
        .unwrap();
        assert!(matches!(
            peer.events.try_recv().unwrap(),
            Event::PromptRuntimeError { .. }
        ));
        assert!(matches!(
            peer.events.try_recv().unwrap(),
            Event::Stopped { reason, .. } if reason == "prompt_failed"
        ));
        assert!(matches!(
            peer.events.try_recv().unwrap(),
            Event::TurnStarted { .. }
        ));
        assert!(matches!(
            peer.events.try_recv().unwrap(),
            Event::UserPromptSent { text, .. } if text == "follow up"
        ));
    }

    #[tokio::test]
    async fn historical_completions_preserve_local_terminal_ownership() {
        let mut peer = PromptControlPeer::new().await;
        let mut completion = peer.prompt().await;
        // History read before and after the runner assigns the new id must
        // resolve neither the waiter nor an adopted terminal.
        peer.completed(7, "cancelled").await;
        peer.drain().await;
        assert_eq!(
            completion.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        peer.assert_local_terminal_ownership();
        peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
            .await;
        peer.completed(7, "cancelled").await;
        peer.drain().await;
        assert_eq!(
            completion.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        peer.assert_local_terminal_ownership();
        peer.completed(9, "end_turn").await;
        peer.drain().await;
        assert_eq!(completion.await.unwrap().outcome, end("end_turn"));
        peer.assert_local_terminal_ownership();

        {
            let mut peer = PromptControlPeer::new().await;
            let completion = peer.prompt().await;
            peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
                .await;
            peer.completed(9, "end_turn").await;
            peer.completed(7, "cancelled").await;
            peer.drain().await;
            peer.assert_local_terminal_ownership();
            assert_eq!(completion.await.unwrap().outcome, end("end_turn"));
        }

        {
            let mut peer = PromptControlPeer::new().await;
            peer.client.supersede_adopted_turn();
            peer.completed(7, "cancelled").await;
            peer.drain().await;
            peer.assert_local_terminal_ownership();
        }
    }

    #[tokio::test]
    async fn adopted_error_waiting_for_capacity_cannot_close_a_new_local_turn() {
        tokio::time::timeout(Duration::from_secs(10), async {
            use crate::acp::acp_client::commands::ClientCmd;
            use futures_util::FutureExt as _;
            let mut peer = PromptControlPeer::new().await;
            let (events, received) = mpsc::channel(1);
            peer.event_tx = events;
            peer.events = received;
            peer.event_tx.send(Event::ThinkingStarted).await.unwrap();
            let consumer = peer.take_consumer().await;
            let commands = consumer.commands();
            consumer.queue(PromptOutcome::Error {
                code: -32603,
                message: "old failure".into(),
                data: None,
            });
            let running = tokio::spawn(consumer.run());
            tokio::time::timeout(Duration::from_secs(2), async {
                while !peer.terminal.claimed() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(peer.terminal.failed());
            let old_turn = peer.terminal.current_turn();
            commands
                .send(ClientCmd::Prompt(Vec::new().into()))
                .await
                .unwrap();
            let (flushed, mut flush) = oneshot::channel();
            commands
                .send(ClientCmd::FlushForTest(flushed))
                .await
                .unwrap();
            assert!((&mut flush).now_or_never().is_none());
            assert_eq!(peer.terminal.current_turn(), old_turn);
            assert!(matches!(
                *peer.client.completion.lock().unwrap(),
                PromptCompletion::Adopted
            ));
            assert!(matches!(
                peer.events.recv().await,
                Some(Event::ThinkingStarted)
            ));
            assert!(matches!(peer.events.recv().await,
                Some(Event::PromptRuntimeError { message, .. }) if message == "old failure"));
            assert!(matches!(peer.events.recv().await,
                Some(Event::Stopped { reason, .. }) if reason == "prompt_failed"));
            assert!(matches!(
                control_protocol::read_frame(&mut peer.peer).await.unwrap(),
                Some(ControlBody::Prompt { .. })
            ));
            flush.await.unwrap();
            assert!(peer.terminal.current_turn() > old_turn);
            peer.assert_local_terminal_ownership();
            assert!(!peer.terminal.failed());
            assert!(matches!(
                peer.events.try_recv(),
                Ok(Event::TurnStarted { .. })
            ));
            assert!(peer.events.try_recv().is_err());
            peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
                .await;
            peer.completed(9, "end_turn").await;
            peer.drain().await;
            assert!(matches!(peer.events.recv().await,
                Some(Event::Stopped { reason, .. }) if reason == "prompt_complete"));
            assert!(peer.events.try_recv().is_err());
            commands.send(ClientCmd::Shutdown).await.unwrap();
            running.await.unwrap().unwrap();
        })
        .await
        .expect("adopted completion must settle under event backpressure");
    }

    /// Only a daemon that attached with no turn in flight drops, and only the windows
    /// with no reset that no turn owns. One whose adopted turn closed early keeps all.
    #[tokio::test]
    async fn a_dropped_completion_drops_the_kept_windows() {
        for attached_in_flight in [false, true] {
            let mut peer = PromptControlPeer::attached(attached_in_flight).await;
            peer.in_flight.store(false, AtomicOrdering::Relaxed);
            peer.consumer().await;
            let captures = peer.state.rate_limit_rejections.clone();
            captures.lock().unwrap().extend([
                ("owned".to_string(), None),
                ("dated".to_string(), Some(4_070_905_200)),
                ("unowned".to_string(), None),
            ]);
            let unowned = peer.state.unowned_windows.clone();
            unowned
                .lock()
                .unwrap()
                .insert("unowned".into(), i64::MAX / 2);
            peer.completed(7, "end_turn").await;
            assert_eq!(peer.drain().await, usize::from(!attached_in_flight));
            let kept = captures.lock().unwrap();
            assert_eq!(kept.contains_key("unowned"), attached_in_flight);
            assert!(kept.contains_key("owned") && kept.contains_key("dated"));
        }
    }

    /// An adopted turn that fails on a missing login ends the connection, as a local one does.
    #[tokio::test]
    async fn an_adopted_sign_in_failure_ends_the_connection() {
        let mut peer = PromptControlPeer::new().await;
        let consumer = peer.take_consumer().await;
        consumer.queue(PromptOutcome::Error {
            code: -32000,
            message: "Authentication required".into(),
            data: None,
        });
        let error = tokio::time::timeout(Duration::from_secs(5), consumer.run())
            .await
            .expect("the connection ends")
            .unwrap_err();
        assert!(crate::acp::acp_client::is_authentication_failure(
            &error.message
        ));
        assert!(!peer.terminal.claimed());
    }

    #[tokio::test]
    async fn an_oversized_local_prompt_is_not_sent_and_the_same_control_accepts_the_next_prompt() {
        let mut peer = PromptControlPeer::new().await;
        let oversized = "x".repeat(control_protocol::MAX_CONTROL_FRAME_BYTES as usize);
        assert!(matches!(
            peer.client.prompt(serde_json::json!({"input": oversized}), None).await,
            Err(PromptStartError::NotSent(error)) if error.message.contains("exceeds cap")
        ));
        let next = peer.prompt().await;
        peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
            .await;
        peer.completed(9, "end_turn").await;
        peer.drain().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), next)
                .await
                .unwrap()
                .unwrap()
                .outcome,
            end("end_turn")
        );
    }

    #[tokio::test]
    async fn duplicate_local_prompt_preserves_first_waiter_and_sends_no_prompt() {
        let mut peer = PromptControlPeer::new().await;
        let completion = peer.prompt().await;
        let duplicate = peer
            .client
            .prompt(serde_json::json!({"duplicate": true}), None)
            .await;
        assert!(duplicate.is_err());
        // Cancel arriving next proves the duplicate sent no Prompt frame.
        peer.client.cancel().await.unwrap();
        assert!(matches!(
            control_protocol::read_frame(&mut peer.peer).await.unwrap(),
            Some(ControlBody::Cancel)
        ));
        peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
            .await;
        peer.completed(9, "cancelled").await;
        peer.drain().await;
        assert_eq!(completion.await.unwrap().outcome, end("cancelled"));
        peer.assert_local_terminal_ownership();
    }

    #[tokio::test]
    async fn released_local_prompt_lets_the_next_prompt_through_and_ignores_the_late_completion() {
        let mut peer = PromptControlPeer::new().await;
        let abandoned = peer.prompt().await;
        peer.send(ControlBody::PromptStarted { prompt_req_id: 5 })
            .await;
        peer.drain().await;
        peer.client.release_local_prompt();
        assert!(abandoned.await.is_err(), "released waiter aborts");

        let mut next = peer.prompt().await;
        assert_eq!(next.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        peer.send(ControlBody::PromptStarted { prompt_req_id: 6 })
            .await;
        // The abandoned turn's completion must not resolve the new waiter.
        peer.completed(5, "end_turn").await;
        peer.drain().await;
        assert_eq!(next.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        peer.completed(6, "end_turn").await;
        peer.drain().await;
        assert_eq!(next.await.unwrap().outcome, end("end_turn"));
        peer.assert_local_terminal_ownership();
    }

    /// The sender is settled before the marker is relayed, so a failed relay
    /// drops it and aborts the waiter while the client still commands the runner.
    #[tokio::test]
    async fn failed_marker_relay_aborts_the_waiter_without_dropping_the_client() {
        let mut peer = PromptControlPeer::new().await;
        let completion = peer.prompt().await;
        peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
            .await;
        peer.close_crate_side();
        peer.completed(9, "end_turn").await;
        assert!(tokio::time::timeout(Duration::from_secs(2), completion)
            .await
            .expect("a completion the crate never receives must abort the waiter")
            .is_err());
        // The waiter aborted, not the handle: the client still commands the
        // runner.
        peer.client.cancel().await.unwrap();
        assert!(matches!(
            control_protocol::read_frame(&mut peer.peer).await.unwrap(),
            Some(ControlBody::Cancel)
        ));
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
        let completion = client.prompt(serde_json::json!({}), None).await.unwrap();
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

    #[tokio::test]
    async fn attached_session_prompt_errors_reset_tear_down_or_end_the_turn() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::state::AcpSessionId;

        // -32000 alone is not a login: some adapters use it for any failure.
        for adopted in [false, true] {
            for (message, code, want) in [
                ("Unsupported ACP session", -32603, &["reset", "stopped"][..]),
                ("Unsupported session mode", -32603, &["rejected"]),
                ("Authentication required", -32000, &["startup_error"]),
                ("model overloaded", -32000, &["rejected"]),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let socket = tmp.path().join("s.sock");
                let (_, listener) = bind(&tmp);
                let runner = async {
                    let mut peer = accept_hello(
                        &listener,
                        "resume",
                        control_protocol::CONTROL_PROTOCOL_VERSION,
                    )
                    .await;
                    while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                        let reply = match frame {
                            ControlBody::Attach { .. } => continue,
                            ControlBody::Initialize { .. } => ControlBody::Initialized {
                                result: serde_json::json!({
                                    "protocolVersion": 1, "agentCapabilities": {}
                                }),
                            },
                            ControlBody::ResumeSession => {
                                let ready = ControlBody::SessionReady {
                                    acp_session_id: "sid-stored".into(),
                                    result: serde_json::json!({}),
                                    adapter_frames: 0,
                                    turn_signals_kept: true,
                                };
                                if !adopted {
                                    ready
                                } else {
                                    control_protocol::write_frame(&mut peer, &ready)
                                        .await
                                        .unwrap();
                                    ControlBody::PromptCompleted {
                                        prompt_req_id: 77,
                                        outcome: PromptOutcome::Error {
                                            code,
                                            message: message.into(),
                                            data: None,
                                        },
                                    }
                                }
                            }
                            ControlBody::Prompt { request } => {
                                assert_eq!(request["sessionId"], "sid-stored");
                                let started = ControlBody::PromptStarted { prompt_req_id: 1 };
                                control_protocol::write_frame(&mut peer, &started)
                                    .await
                                    .unwrap();
                                ControlBody::PromptCompleted {
                                    prompt_req_id: 1,
                                    outcome: PromptOutcome::Error {
                                        code,
                                        message: message.into(),
                                        data: None,
                                    },
                                }
                            }
                            // Sent after a plain rejection (#5662).
                            ControlBody::Cancel => continue,
                            frame => panic!("unexpected resumed-session request: {frame:?}"),
                        };
                        control_protocol::write_frame(&mut peer, &reply)
                            .await
                            .unwrap();
                    }
                };
                let daemon = async {
                    let mut client = AcpClient::attach(
                        socket,
                        tmp.path().into(),
                        vec![],
                        "sid-stored".into(),
                        adopted,
                        AcpSessionId("resume".into()),
                        None,
                        "codex".into(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                    if !adopted {
                        client.send_prompt("continue", &[]).await.unwrap();
                    }
                    let mut recovery = Vec::new();
                    while let Some(event) = client.next_event().await {
                        match event {
                            Event::SessionContextReset { .. } => recovery.push("reset"),
                            Event::Stopped { reason, .. }
                                if reason == "stored_session_rejected" =>
                            {
                                recovery.push("stopped");
                                break;
                            }
                            // Any other rejection ends only the turn (#5662).
                            Event::Stopped {
                                reason,
                                prompt_response,
                                ..
                            } if reason == "prompt_rejected"
                                || (adopted && reason == "prompt_failed") =>
                            {
                                assert!(prompt_response.is_none());
                                recovery.push("rejected");
                                break;
                            }
                            Event::Stopped { reason, .. } => {
                                panic!("{message}: stopped as {reason}")
                            }
                            Event::AgentStartupError { message: error, .. } => {
                                assert!(error.contains(message), "{error}");
                                recovery.push("startup_error");
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(recovery, want, "{message}");
                    let _ = client.shutdown().await;
                };
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::join!(runner, daemon);
                })
                .await
                .expect("attach recovery must finish and close its control socket");
            }
        }
    }

    /// Run real dispatched or retained canonical completions through the ordered SDK relay.
    #[tokio::test]
    async fn only_ordered_raw_end_turn_carries_prompt_validation_evidence() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::provider_switch::{
            PromptCandidate, PromptValidationKind, PromptValidationOrigin,
        };
        use crate::acp::state::{AcpSessionId, TurnIdentity};
        for adopted in [false, true] {
            for kind in [
                PromptValidationKind::User,
                PromptValidationKind::DiffComments,
            ] {
                for (raw, signal, valid) in [
                    (Some("end_turn"), None, true),
                    (None, None, false),
                    (Some("cancelled"), None, false),
                    (Some("max_tokens"), None, false),
                    (Some("refusal"), None, false),
                    (Some("end_turn"), Some("rate_limit"), false),
                    (Some("end_turn"), Some("window"), false),
                    (Some("end_turn"), Some("recovered_window"), false),
                    (Some("end_turn"), Some("auth_required"), false),
                    (Some("end_turn"), Some("cancel"), false),
                    (Some("end_turn"), Some("signals_lost"), true),
                ] {
                    let valid = valid && !(adopted && signal == Some("signals_lost"));
                    let tmp = tempfile::tempdir().unwrap();
                    let socket = tmp.path().join("s.sock");
                    let (_, listener) = bind(&tmp);
                    let (release, released) = oneshot::channel();
                    let origin = PromptValidationOrigin { seq: 42, kind };
                    let restored = PromptCandidate {
                        request_id: 77,
                        origin,
                        native_session_id: "native".into(),
                        turn: TurnIdentity {
                            generation: 19,
                            ordinal: 3,
                        },
                    };
                    let expected = restored.clone();
                    let runner = async {
                        let mut peer = accept_hello(
                            &listener,
                            "evidence",
                            control_protocol::CONTROL_PROTOCOL_VERSION,
                        )
                        .await;
                        while let Some(frame) =
                            control_protocol::read_frame(&mut peer).await.unwrap()
                        {
                            let reply = match frame {
                                ControlBody::Attach { .. } => continue,
                                ControlBody::Initialize { .. } => ControlBody::Initialized {
                                    result: serde_json::json!({
                                        "protocolVersion": 1, "agentCapabilities": {},
                                        "_meta": {"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2,
                                            "primitive_schema_version": 5, "handles": ["turn_error", "rate_limit"]}}}
                                    }),
                                },
                                ControlBody::ResumeSession => ControlBody::SessionReady {
                                    acp_session_id: "native".into(),
                                    result: serde_json::json!({}),
                                    adapter_frames: 0,
                                    turn_signals_kept: signal != Some("signals_lost"),
                                },
                                ControlBody::Prompt { .. } => {
                                    ControlBody::PromptStarted { prompt_req_id: 77 }
                                }
                                other => panic!("unexpected evidence frame: {other:?}"),
                            };
                            control_protocol::write_frame(&mut peer, &reply)
                                .await
                                .unwrap();
                            if (adopted && matches!(reply, ControlBody::SessionReady { .. }))
                                || (!adopted && matches!(reply, ControlBody::PromptStarted { .. }))
                            {
                                break;
                            }
                        }
                        released.await.unwrap();
                        if signal == Some("cancel") {
                            assert!(matches!(
                                control_protocol::read_frame(&mut peer).await.unwrap(),
                                Some(ControlBody::Cancel)
                            ));
                        } else if let Some(kind) = signal.filter(|kind| *kind != "signals_lost") {
                            let detail = if matches!(kind, "window" | "recovered_window") {
                                serde_json::json!({"v": 5, "key": "evidence", "rate_limit": {"status": "rejected"}})
                            } else {
                                serde_json::json!({"v": 5, "key": "evidence", "turn_error": {"kind": kind}})
                            };
                            control_protocol::write_frame(&mut peer, &ControlBody::Notify {
                                method: "session/update".into(), params: serde_json::json!({
                                    "sessionId": "native", "update": {"sessionUpdate": "agent_message_chunk",
                                        "content": {"type": "text", "text": ""}, "_meta": {"aoe": detail}}
                                }),
                            }).await.unwrap();
                            if kind == "recovered_window" {
                                control_protocol::write_frame(&mut peer, &ControlBody::Notify {
                                    method: "session/update".into(), params: serde_json::json!({
                                        "sessionId": "native", "update": {"sessionUpdate": "agent_message_chunk",
                                            "content": {"type": "text", "text": ""}, "_meta": {"aoe": {
                                                "v": 5, "key": "recovered", "rate_limit": {"status": "allowed"}}}}
                                    }),
                                }).await.unwrap();
                            }
                        }
                        // An unmatched retained id can end neither the local nor the adopted turn.
                        control_protocol::write_frame(
                            &mut peer,
                            &ControlBody::PromptCompleted {
                                prompt_req_id: 76,
                                outcome: end("end_turn"),
                            },
                        )
                        .await
                        .unwrap();
                        control_protocol::write_frame(
                            &mut peer,
                            &ControlBody::PromptCompleted {
                                prompt_req_id: 77,
                                outcome: PromptOutcome::Completed {
                                    stop_reason: raw.map(str::to_string),
                                },
                            },
                        )
                        .await
                        .unwrap();
                        while control_protocol::read_frame(&mut peer)
                            .await
                            .unwrap()
                            .is_some()
                        {}
                    };
                    let daemon = async {
                        let mut client = AcpClient::attach(
                            socket,
                            tmp.path().into(),
                            vec![],
                            "native".into(),
                            adopted,
                            AcpSessionId("evidence".into()),
                            None,
                            "codex".into(),
                            None,
                            None,
                            None,
                            None,
                            None,
                            false,
                            None,
                            None,
                            adopted.then_some(restored),
                        )
                        .await
                        .unwrap();
                        if !adopted {
                            client
                                .send_prompt_observing(
                                    "real message",
                                    "real message",
                                    &[],
                                    Some(origin),
                                )
                                .await
                                .unwrap();
                        }
                        if signal == Some("cancel") {
                            if !adopted {
                                loop {
                                    if matches!(
                                        client.next_event().await.expect("turn starts"),
                                        Event::TurnStarted { .. }
                                    ) {
                                        break;
                                    }
                                }
                            }
                            client.cancel_prompt(None).await.unwrap();
                        }
                        release.send(()).unwrap();
                        let mut candidate = None;
                        let mut completed = false;
                        let mut invalidated = false;
                        let mut stopped = false;
                        while let Some(event) = client.next_event().await {
                            match event {
                                Event::ProviderPromptStarted { candidate: started } => {
                                    candidate = Some(started)
                                }
                                Event::ProviderPromptInvalidated { request_id: 77 } => {
                                    assert!(!completed, "disqualifying signal precedes raw reply");
                                    invalidated = true;
                                }
                                Event::ProviderPromptCompleted { request_id: 77 } => {
                                    assert!(
                                        adopted || candidate.is_some(),
                                        "ordered receipt follows actual start"
                                    );
                                    completed = true;
                                }
                                Event::Stopped {
                                    reason,
                                    prompt_response,
                                    ..
                                } => {
                                    assert!(
                                        completed,
                                        "canonical completion must precede its terminal"
                                    );
                                    if signal == Some("recovered_window") {
                                        assert!(invalidated, "latest allowed report must not erase the attempt's negative evidence");
                                        assert_eq!(
                                            reason, "prompt_complete",
                                            "cleared quota does not park the turn"
                                        );
                                    }
                                    stopped = true;
                                    assert_eq!(
                                        prompt_response.is_some(),
                                        valid,
                                        "{adopted} {raw:?} {signal:?}"
                                    );
                                    assert_eq!(
                                        candidate.is_some(),
                                        !adopted,
                                        "only the newly dispatched prompt registers a candidate"
                                    );
                                    if let Some(evidence) = prompt_response {
                                        assert_eq!(evidence.request_id, 77);
                                        assert_eq!(evidence.native_session_id, "native");
                                        assert_eq!(evidence.origin, origin);
                                        assert_eq!(evidence.raw_stop_reason, "end_turn");
                                        assert_eq!(
                                            evidence.original_turn_identity,
                                            if adopted {
                                                expected.turn
                                            } else {
                                                candidate
                                                    .as_ref()
                                                    .expect("actual start precedes completion")
                                                    .turn
                                            }
                                        );
                                    }
                                    break;
                                }
                                _ => {}
                            }
                        }
                        assert!(stopped, "canonical reply must reach a terminal");
                        client.shutdown().await.unwrap();
                    };
                    tokio::time::timeout(Duration::from_secs(5), async {
                        tokio::join!(runner, daemon);
                    })
                    .await
                    .unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn native_identity_reattach_uses_runner_id_and_drains_adopted_updates() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::state::AcpSessionId;
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("native.sock");
        let control = crate::process::worker::control_socket_sibling(&socket);
        let listener = tokio::net::UnixListener::bind(control).unwrap();
        let own_file = temp.path().join("own");
        let foreign_file = temp.path().join("foreign");
        let (callbacks_done, callbacks_ready) = oneshot::channel();
        let runner = async {
            let (mut peer, _) = listener.accept().await.unwrap();
            control_protocol::write_frame(
                &mut peer,
                &ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: "native-resume".into(),
                },
            )
            .await
            .unwrap();
            let mut callbacks_done = Some(callbacks_done);
            let mut replies = 0;
            while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                match frame {
                    ControlBody::Attach { .. } => {}
                    ControlBody::Initialize { .. } => {
                        control_protocol::write_frame(&mut peer, &ControlBody::Initialized {
                            result: serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        }).await.unwrap();
                    }
                    ControlBody::ResumeSession => {
                        for index in 0..200 {
                            control_protocol::write_frame(&mut peer, &ControlBody::Notify {
                                method: "session/update".into(),
                                params: serde_json::json!({"sessionId":"actual","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":format!("own-{index}")}}}),
                            }).await.unwrap();
                        }
                        control_protocol::write_frame(&mut peer, &ControlBody::Notify {
                            method: "session/update".into(),
                            params: serde_json::json!({"sessionId":"stale","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"FOREIGN"}}}),
                        }).await.unwrap();
                        let update = |text: &str| {
                            serde_json::json!({
                                "sessionUpdate":"agent_message_chunk",
                                "content":{"type":"text","text":text}
                            })
                        };
                        // Invalid native shapes must not become valid by mistaking
                        // a native field/tail for the shim-owned accounting marker.
                        for params in [
                            serde_json::Value::Null,
                            serde_json::json!(7),
                            serde_json::json!([]),
                            serde_json::json!({"update":update("INVALID")}),
                            serde_json::json!({"notification":{"sessionId":"actual","update":update("INVALID")},"__aoe_control_frame_bytes":0}),
                            serde_json::json!(["actual", update("INVALID"), null, 0]),
                        ] {
                            control_protocol::write_frame(
                                &mut peer,
                                &ControlBody::Notify {
                                    method: "session/update".into(),
                                    params,
                                },
                            )
                            .await
                            .unwrap();
                        }
                        // Positional params and the existing JSON nesting ceiling
                        // survive the private accounting transport unchanged.
                        let deep = (0..124).fold(serde_json::Value::Null, |value, _| {
                            serde_json::Value::Array(vec![value])
                        });
                        for params in [
                            serde_json::json!(["actual",update("own-200"),{"deep":deep}]),
                            serde_json::json!({"sessionId":"actual","update":update("own-201"),"__aoe_control_frame_bytes":{"untrusted":true}}),
                            serde_json::json!({"sessionId":"actual","update":update("own-202"),"__aoe_control_frame_bytes":u64::MAX}),
                            serde_json::json!(["actual", update("own-203")]),
                        ] {
                            control_protocol::write_frame(
                                &mut peer,
                                &ControlBody::Notify {
                                    method: "session/update".into(),
                                    params,
                                },
                            )
                            .await
                            .unwrap();
                        }
                        control_protocol::write_frame(
                            &mut peer,
                            &ControlBody::SessionReady {
                                acp_session_id: "actual".into(),
                                result: serde_json::json!({}),
                                adapter_frames: 0,
                                turn_signals_kept: true,
                            },
                        )
                        .await
                        .unwrap();
                        for (call_id, session_id, path) in
                            [(1, "actual", &own_file), (2, "stale", &foreign_file)]
                        {
                            control_protocol::write_frame(&mut peer, &ControlBody::ServerCall {
                                call_id, method: "fs/write_text_file".into(),
                                params: serde_json::json!({"sessionId":session_id,"path":path,"content":"owned"}),
                            }).await.unwrap();
                        }
                    }
                    ControlBody::ServerResult { call_id, .. } => {
                        assert_eq!(call_id, 1);
                        replies += 1;
                    }
                    ControlBody::ServerError { call_id, error } => {
                        assert_eq!(call_id, 2);
                        assert_eq!(error.code, -32602);
                        replies += 1;
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
                if replies == 2 {
                    if let Some(done) = callbacks_done.take() {
                        done.send(()).unwrap();
                    }
                }
            }
        };
        let daemon = async {
            let mut client = AcpClient::attach(
                socket,
                temp.path().into(),
                vec![],
                "stale".into(),
                true,
                AcpSessionId("native-resume".into()),
                None,
                "codex".into(),
                None,
                None,
                None,
                None,
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            let mut chunks = Vec::new();
            let mut resets = 0;
            let mut assigned = false;
            while chunks.len() < 204 || !assigned {
                match client.next_event().await.unwrap() {
                    Event::AgentMessageChunk { text, .. } => chunks.push(text),
                    Event::SessionContextReset { .. } => resets += 1,
                    Event::AcpSessionAssigned { .. } => assigned = true,
                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
            callbacks_ready.await.unwrap();
            client.shutdown().await.unwrap();
            assert_eq!(resets, 1, "a different runner id announces one reset");
            assert_eq!(
                chunks,
                (0..204)
                    .map(|index| format!("own-{index}"))
                    .collect::<Vec<_>>()
            );
            assert_eq!(std::fs::read_to_string(&own_file).unwrap(), "owned");
            assert!(!foreign_file.exists());
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(runner, daemon);
        })
        .await
        .unwrap();
    }

    /// A waiterless completion for an adopted turn publishes its terminal,
    /// in order after any rate-limit metadata, and hands idle ownership back.
    #[tokio::test]
    async fn adopted_completion_publishes_terminal() {
        for (outcome, want) in [
            (end("end_turn"), vec!["stopped:prompt_complete"]),
            (
                PromptOutcome::Error {
                    code: -32000,
                    message: "rate limit exceeded".into(),
                    data: Some(serde_json::json!({"errorKind": "rate_limit"})),
                },
                vec!["rate_limit", "stopped:rate_limited"],
            ),
        ] {
            let mut peer = PromptControlPeer::new().await;
            peer.send(ControlBody::PromptCompleted {
                prompt_req_id: 5,
                outcome,
            })
            .await;
            peer.drain().await;
            let mut got = Vec::new();
            while let Ok(event) = peer.events.try_recv() {
                got.push(match event {
                    Event::RateLimit { .. } => "rate_limit".to_string(),
                    Event::Stopped { reason, .. } => format!("stopped:{reason}"),
                    other => panic!("unexpected event {other:?}"),
                });
            }
            assert_eq!(got, want);
            assert!(peer.terminal.claimed());
            assert!(!peer.in_flight.load(AtomicOrdering::Relaxed));
        }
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
        let tmp = tempfile::tempdir().unwrap();
        let (mismatch, listener) = bind(&tmp);
        let fake = tokio::spawn(async move { accept_hello(&listener, "s", 999).await });
        let absent =
            crate::process::worker::control_socket_sibling(&tmp.path().join("absent.sock"));
        let overlong = tmp.path().join("x".repeat(200));
        for (path, expected, unexpected) in [
            (&mismatch, "runner Hello mismatch", None),
            (&absent, "timed out attaching runner control socket", None),
            (
                &overlong,
                "connect runner control socket",
                Some("timed out attaching"),
            ),
        ] {
            let guard = Arc::new(TerminalClaim::new());
            let Err(error) = connect(path, "s", guard.clone(), false).await else {
                panic!("attach to {} must fail", path.display());
            };
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{message}");
            assert!(unexpected.is_none_or(|u| !message.contains(u)), "{message}");
            assert!(!guard.claimed());
        }
        let _ = fake.await;
    }

    /// A load must not count as replayed until the crate has applied the replay
    /// sent after the session reply (#4016), and a prompt must not resolve
    /// before the updates sent ahead of its completion, such as a rate-limit
    /// reset, have been applied.
    #[tokio::test]
    async fn barriers_wait_for_updates_applied_by_the_crate() {
        use super::super::session_identity::SessionIngressNotification;
        use agent_client_protocol::{ByteStreams, Client};
        use futures_util::FutureExt as _;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

        let tmp = tempfile::tempdir().unwrap();
        let control =
            crate::process::worker::control_socket_sibling(&tmp.path().join("replayed.sock"));
        let listener = tokio::net::UnixListener::bind(&control).unwrap();
        let runner = async {
            let (mut peer, _) = listener.accept().await.unwrap();
            control_protocol::write_frame(
                &mut peer,
                &ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: "replayed".into(),
                },
            )
            .await
            .unwrap();
            while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                match frame {
                    ControlBody::Attach { .. } => {}
                    ControlBody::Prompt { .. } => {
                        for body in [
                            ControlBody::PromptStarted { prompt_req_id: 1 },
                            ControlBody::Notify {
                                method: "session/update".into(),
                                params: serde_json::json!({
                                    "sessionId": "s",
                                    "update": {
                                        "sessionUpdate": "usage_update",
                                        "used": 100,
                                        "size": 200,
                                        "_meta": {
                                            "_claude/rateLimit": {
                                                "status": "rejected",
                                                "rateLimitType": "five_hour",
                                                "resetsAt": 4_102_444_800_i64
                                            }
                                        }
                                    }
                                }),
                            },
                            ControlBody::PromptCompleted {
                                prompt_req_id: 1,
                                outcome: end("end_turn"),
                            },
                        ] {
                            control_protocol::write_frame(&mut peer, &body)
                                .await
                                .unwrap();
                        }
                    }
                    ControlBody::EstablishSession { .. } => {
                        for body in [
                            ControlBody::SessionReady {
                                acp_session_id: "s".into(),
                                result: serde_json::json!({}),
                                adapter_frames: 0,
                                turn_signals_kept: true,
                            },
                            ControlBody::Notify {
                                method: "session/update".into(),
                                params: serde_json::json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed"}}}),
                            },
                            ControlBody::Notify {
                                method: "_aoe/session_replayed".into(),
                                params: serde_json::json!({}),
                            },
                            ControlBody::PromptCompleted {
                                prompt_req_id: 0,
                                outcome: end("end_turn"),
                            },
                        ] {
                            control_protocol::write_frame(&mut peer, &body)
                                .await
                                .unwrap();
                        }
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
            }
        };
        let daemon = async {
            let (client, crate_side) = connect_runner_control_v3(
                &control,
                "replayed".into(),
                Arc::new(TerminalClaim::new()),
                Arc::new(AtomicBool::new(true)),
            )
            .await
            .unwrap();
            // Each update blocks its handler until the test releases it.
            let (gate_tx, gate_rx) =
                mpsc::unbounded_channel::<(oneshot::Sender<()>, oneshot::Receiver<()>)>();
            let gate = Arc::new(Mutex::new(gate_rx));
            let arm = || {
                let (entered_tx, entered_rx) = oneshot::channel::<()>();
                let (release_tx, release_rx) = oneshot::channel::<()>();
                gate_tx.send((entered_tx, release_rx)).unwrap();
                (entered_rx, release_tx)
            };
            let applied = Arc::new(AtomicUsize::new(0));
            let (adopted_tx, mut adopted_rx) = mpsc::unbounded_channel();
            let marker_client = client.clone();
            let (read, write) = tokio::io::split(crate_side);
            Client
                .v1()
                // One handler for both, as the connection registers them.
                .on_receive_notification(
                    {
                        let applied = applied.clone();
                        move |notification: SessionIngressNotification, _cx| {
                            let gate = gate.clone();
                            let applied = applied.clone();
                            let control = marker_client.clone();
                            let adopted_tx = adopted_tx.clone();
                            async move {
                                match notification {
                                    SessionIngressNotification::Replayed(marker) => {
                                        control.mark_session_replayed(marker);
                                    }
                                    SessionIngressNotification::PromptCompleted(marker) => {
                                        if let Some(outcome) =
                                            control.deliver_prompt_completion(marker, |_| {}, || {})
                                        {
                                            adopted_tx.send(outcome).unwrap();
                                        }
                                    }
                                    SessionIngressNotification::AuthStatus(_)
                                    | SessionIngressNotification::PromptStarted(_)
                                    | SessionIngressNotification::AdapterFramesShed(_) => {}
                                    SessionIngressNotification::Update(_) => {
                                        let (entered, release) =
                                            gate.lock().await.recv().await.unwrap();
                                        entered.send(()).unwrap();
                                        release.await.unwrap();
                                        applied.fetch_add(1, AtomicOrdering::Relaxed);
                                    }
                                }
                                Ok(())
                            }
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_with(
                    ByteStreams::new(write.compat_write(), read.compat()),
                    |_connection| async move {
                        let (entered_rx, release_tx) = arm();
                        client
                            .establish_session("session/load", serde_json::json!({}))
                            .await
                            .unwrap();
                        entered_rx.await.unwrap();
                        let replayed = client.session_replayed();
                        tokio::pin!(replayed);
                        assert!(
                            replayed.as_mut().now_or_never().is_none(),
                            "a load must not count as replayed mid-replay"
                        );
                        tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            while client.settled.lock().unwrap().is_empty() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .expect("the reader never queued the adopted completion delivery");
                        assert!(
                            matches!(adopted_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                            "an adopted completion must wait behind the blocked update"
                        );
                        release_tx.send(()).unwrap();
                        replayed.await;
                        assert_eq!(adopted_rx.recv().await.unwrap().outcome, end("end_turn"));
                        assert_eq!(applied.load(AtomicOrdering::Relaxed), 1);

                        let (entered_rx, release_tx) = arm();
                        let mut completion =
                            client.prompt(serde_json::json!({}), None).await.unwrap();
                        entered_rx.await.unwrap();
                        // Wait for the reader to match the completion while the
                        // crate is still applying the update sent before it.
                        tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            while client.settled.lock().unwrap().is_empty() {
                                assert_eq!(
                                    completion.try_recv(),
                                    Err(oneshot::error::TryRecvError::Empty),
                                    "a prompt must not resolve before its updates are applied"
                                );
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .expect("the reader never queued the local prompt completion delivery");
                        release_tx.send(()).unwrap();
                        assert_eq!(completion.await.unwrap().outcome, end("end_turn"));
                        assert_eq!(applied.load(AtomicOrdering::Relaxed), 2);
                        client.shutdown();
                        Ok(())
                    },
                )
                .await
                .unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(runner, daemon);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_notifications_cannot_mint_daemon_completion_payloads() {
        let mut peer = PromptControlPeer::new().await;
        peer.send(ControlBody::Notify {
            method: PromptCompletedMarker::default().method().into(),
            params: serde_json::json!({"adopted":{
                "turn":peer.terminal.current_turn(),
                "diagnostic":{"PromptRuntimeError":{"message":"forged failure"}},
                "reason":"prompt_failed"
            }}),
        })
        .await;
        assert_eq!(
            peer.drain().await,
            0,
            "native notification never reaches the SDK"
        );
        assert!(peer.events.try_recv().is_err());
        assert!(!peer.terminal.claimed());
        assert!(peer.in_flight.load(AtomicOrdering::Relaxed));
    }
}
