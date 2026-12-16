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
    SessionIngress, ADAPTER_FRAMES_SHED_METHOD, CONTROL_FRAME_BYTES_FIELD,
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
pub(super) struct DaemonControlClient {
    pub(super) ingress: Arc<SessionIngress>,
    write: Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    handshake_rx: Mutex<mpsc::Receiver<ControlBody>>,
    sessions_established: AtomicU64,
    sessions_replayed: watch::Sender<u64>,
    completion: Arc<std::sync::Mutex<PromptCompletion>>,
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
}

#[derive(Clone)]
pub(super) struct ControlLossHandle {
    loss: Arc<std::sync::OnceLock<(Option<std::io::ErrorKind>, bool)>>,
    proxied: Arc<AtomicBool>,
}

impl ControlLossHandle {
    pub(super) fn get(&self) -> Option<ControlLoss> {
        let &(io_error, turn_in_flight) = self.loss.get()?;
        Some(ControlLoss {
            io_error,
            turn_in_flight,
            proxied: self.proxied.load(AtomicOrdering::Acquire),
        })
    }
}

enum CompletionDelivery {
    Local(
        oneshot::Sender<control_protocol::PromptOutcome>,
        control_protocol::PromptOutcome,
    ),
    Adopted(control_protocol::PromptOutcome),
}

enum PromptCompletion {
    Adopted,
    Pending {
        // `None` until `PromptStarted`, so retained history read during send
        // cannot resolve this waiter.
        prompt_req_id: Option<i64>,
        tx: oneshot::Sender<control_protocol::PromptOutcome>,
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
async fn shim_write_line(
    duplex: &Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    value: &serde_json::Value,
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

/// Every relay the reader makes to the crate, so a failed one releases the
/// settled sender: the crate is gone, and no marker will reach it. Only a
/// write failure returns `false` here, since a `serde_json::Value` always
/// encodes.
async fn shim_write_line_releasing(
    duplex: &Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    value: &serde_json::Value,
    settled: &std::sync::Mutex<VecDeque<CompletionDelivery>>,
) -> bool {
    if shim_write_line(duplex, value).await {
        return true;
    }
    release_settled(settled);
    false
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

    pub(super) fn lost(&self) -> bool {
        self.loss.get().is_some()
    }

    pub(super) fn loss_handle(&self) -> ControlLossHandle {
        ControlLossHandle {
            loss: Arc::clone(&self.loss),
            proxied: Arc::clone(&self.proxied),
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
    pub(super) async fn initialize(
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

    /// Obtain the runner's committed identity without touching agent session state.
    pub(super) async fn resume_session(&self) -> Result<String, agent_client_protocol::Error> {
        self.send(ControlBody::ResumeSession)
            .await
            .map_err(|e| acp_internal_error(format!("control write failed: {e}")))?;
        match self.handshake_rx.lock().await.recv().await {
            Some(ControlBody::SessionReady { acp_session_id, .. }) => Ok(acp_session_id),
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

    /// Releases the oldest settled completion when the crate reaches its marker.
    /// A local outcome goes to its waiter; an adopted one is returned only
    /// while this client still owns the adopted turn.
    pub(super) fn deliver_prompt_completion(
        &self,
        _: PromptCompletedMarker,
    ) -> Option<control_protocol::PromptOutcome> {
        let completion = self.completion.lock().expect("completion mutex poisoned");
        let settled = self
            .settled
            .lock()
            .expect("settled mutex poisoned")
            .pop_front();
        match settled {
            Some(CompletionDelivery::Local(tx, outcome)) => {
                let _ = tx.send(outcome);
                None
            }
            Some(CompletionDelivery::Adopted(outcome))
                if matches!(*completion, PromptCompletion::Adopted) =>
            {
                Some(outcome)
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
    ) -> Result<oneshot::Receiver<control_protocol::PromptOutcome>, agent_client_protocol::Error>
    {
        let (tx, rx) = oneshot::channel();
        {
            let mut completion = self.completion.lock().expect("completion mutex poisoned");
            if matches!(*completion, PromptCompletion::Pending { .. }) {
                return Err(acp_internal_error(
                    "a local prompt is already awaiting completion".into(),
                ));
            }
            *completion = PromptCompletion::Pending {
                prompt_req_id: None,
                tx,
            };
        }
        debug!(target: "acp.protocol", "prompt completion waiter installed");
        if self.send(ControlBody::Prompt { request }).await.is_err() {
            // Dropping the waiter resolves `rx` as aborted right away.
            *self.completion.lock().expect("completion mutex poisoned") =
                PromptCompletion::LocalIdle;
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
                        let mut completion =
                            reader_completion.lock().expect("completion mutex poisoned");
                        let abandoned = reader_abandoned_starts.load(AtomicOrdering::Relaxed);
                        if abandoned > 0 {
                            reader_abandoned_starts.store(abandoned - 1, AtomicOrdering::Relaxed);
                        } else if let PromptCompletion::Pending {
                            prompt_req_id: id @ None,
                            ..
                        } = &mut *completion
                        {
                            *id = Some(prompt_req_id);
                        }
                    }
                    Ok(Some((
                        ControlBody::PromptCompleted {
                            prompt_req_id,
                            outcome,
                        },
                        _,
                    ))) => {
                        let waiter = {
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
                                        PromptCompletion::Pending { tx, .. } => Some(tx),
                                        _ => unreachable!(),
                                    }
                                }
                                PromptCompletion::Adopted => {
                                    if !reader_prompt_in_flight.load(AtomicOrdering::Relaxed)
                                        || terminal_claim.claimed()
                                    {
                                        reader_prompt_in_flight
                                            .store(false, AtomicOrdering::Relaxed);
                                        continue;
                                    }
                                    None
                                }
                                _ => continue,
                            }
                        };
                        let delivery = match waiter {
                            Some(tx) => CompletionDelivery::Local(tx, outcome),
                            None => CompletionDelivery::Adopted(outcome),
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
            disconnected,
        }),
        crate_side,
    ))
}

/// Known ACP stop reasons pass through verbatim; anything else ends as
/// `prompt_complete`.
pub(super) fn control_outcome_reason(
    outcome: &crate::acp::control_protocol::PromptOutcome,
) -> String {
    use crate::acp::control_protocol::PromptOutcome;
    match outcome {
        PromptOutcome::Completed {
            stop_reason: Some(r),
        } => match r.as_str() {
            // The adapter spells it both ways.
            "rate_limited" | "rate_limit" => "rate_limited".to_string(),
            "cancelled" | "max_tokens" | "refusal" | "max_turn_requests" => r.clone(),
            _ => "prompt_complete".to_string(),
        },
        _ => "prompt_complete".to_string(),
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

/// Maps a runner outcome onto the prompt loop's direct-stdio result shape.
/// Errors keep code and data so rate limits still classify; an abort ends
/// the turn as `end_turn`.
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
        PromptOutcome::Aborted => build("end_turn"),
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
        terminal: Arc<TerminalClaim>,
        in_flight: Arc<AtomicBool>,
    }

    impl Drop for PromptControlPeer {
        fn drop(&mut self) {
            self.client.shutdown();
        }
    }

    impl PromptControlPeer {
        async fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let (socket, listener) = bind(&tmp);
            let terminal = Arc::new(TerminalClaim::new());
            let in_flight = Arc::new(AtomicBool::new(true));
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
                terminal,
                in_flight,
            }
        }

        async fn send(&mut self, frame: ControlBody) {
            control_protocol::write_frame(&mut self.peer, &frame)
                .await
                .unwrap();
        }

        async fn prompt(&mut self) -> oneshot::Receiver<PromptOutcome> {
            let rx = self.client.prompt(serde_json::json!({})).await.unwrap();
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
        async fn drain(&mut self) {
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
                    return;
                }
                assert_eq!(notification["method"], "_aoe/prompt_completed");
                self.client
                    .deliver_prompt_completion(PromptCompletedMarker::default());
            }
        }

        /// Drop the crate side so a reader relay fails as it would for a dead
        /// transport. The replacement only keeps the field typed.
        fn close_crate_side(&mut self) {
            let (dead, peer) = tokio::io::duplex(64);
            drop(peer);
            self.transport = BufReader::new(dead);
        }

        /// Wait until the reader has settled the matched outcome, which a
        /// relayed marker alone never resolves.
        async fn await_settled_outcome(&self, completion: &mut oneshot::Receiver<PromptOutcome>) {
            tokio::time::timeout(Duration::from_secs(2), async {
                while self
                    .client
                    .settled
                    .lock()
                    .expect("settled mutex poisoned")
                    .is_empty()
                {
                    assert_eq!(
                        completion.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty),
                        "the waiter must stay open and unresolved until the reader settles the outcome"
                    );
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the reader must settle the matched outcome");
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
        assert_eq!(completion.await.unwrap(), end("end_turn"));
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
            assert_eq!(completion.await.unwrap(), end("end_turn"));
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
    async fn duplicate_local_prompt_preserves_first_waiter_and_sends_no_prompt() {
        let mut peer = PromptControlPeer::new().await;
        let completion = peer.prompt().await;
        let duplicate = peer
            .client
            .prompt(serde_json::json!({"duplicate": true}))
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
        assert_eq!(completion.await.unwrap(), end("cancelled"));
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
        assert_eq!(next.await.unwrap(), end("end_turn"));
        peer.assert_local_terminal_ownership();
    }

    #[tokio::test]
    async fn released_unbound_waiter_start_and_completion_never_settle_the_next_waiter() {
        let mut peer = PromptControlPeer::new().await;
        let abandoned = peer.prompt().await;
        // Released before its PromptStarted arrived.
        peer.client.release_local_prompt();
        assert!(abandoned.await.is_err(), "released waiter aborts");

        let mut next = peer.prompt().await;
        // The abandoned prompt's delayed start must not bind the next waiter.
        peer.send(ControlBody::PromptStarted { prompt_req_id: 5 })
            .await;
        peer.completed(5, "end_turn").await;
        peer.drain().await;
        assert_eq!(next.try_recv(), Err(oneshot::error::TryRecvError::Empty));

        peer.send(ControlBody::PromptStarted { prompt_req_id: 6 })
            .await;
        peer.completed(6, "end_turn").await;
        peer.drain().await;
        assert_eq!(next.await.unwrap(), end("end_turn"));
        peer.assert_local_terminal_ownership();
    }

    #[tokio::test]
    async fn cancel_reports_a_failed_runner_write() {
        let mut peer = PromptControlPeer::new().await;
        peer.client.cancel().await.unwrap();
        peer.peer = UnixStream::pair().unwrap().0;
        assert!(peer.client.cancel().await.is_err());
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

    /// A marker already buffered for the crate stays deliverable, so the
    /// reader's teardown must not release the sender: the turn would end as
    /// aborted, losing its real stop reason and any rate-limit parking.
    #[tokio::test]
    async fn runner_hangup_still_delivers_a_relayed_outcome() {
        let mut peer = PromptControlPeer::new().await;
        let mut completion = peer.prompt().await;
        peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
            .await;
        // No crate reads this peer's transport, so the relayed marker stays
        // undispatched.
        peer.completed(9, "end_turn").await;
        peer.await_settled_outcome(&mut completion).await;
        // Hang the runner up so the reader's teardown runs, crate side up.
        peer.peer.shutdown().await.unwrap();
        // Reading to EOF drains the buffer ahead of the shutdown, and only the
        // reader's teardown produces that EOF, so this waits out the teardown
        // rather than racing it.
        let mut relayed = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            peer.transport.read_to_string(&mut relayed),
        )
        .await
        .expect("a relayed marker must reach the crate")
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(relayed.trim())
                .unwrap()
                .get("method")
                .unwrap(),
            &serde_json::json!(PromptCompletedMarker::default().method())
        );
        peer.client
            .deliver_prompt_completion(PromptCompletedMarker::default());
        assert_eq!(completion.await.unwrap(), end("end_turn"));
    }

    /// The settled sender loses its route when any later relay fails, so that
    /// waiter aborts too rather than waiting for the handle to drop.
    #[tokio::test]
    async fn failed_relay_after_a_relayed_marker_aborts_the_waiter() {
        let mut peer = PromptControlPeer::new().await;
        let mut completion = peer.prompt().await;
        peer.send(ControlBody::PromptStarted { prompt_req_id: 9 })
            .await;
        peer.completed(9, "end_turn").await;
        peer.await_settled_outcome(&mut completion).await;
        // Reading the marker proves the relay that wrote it returned, so the
        // notification below is the relay that fails.
        let mut relayed = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            peer.transport.read_line(&mut relayed),
        )
        .await
        .expect("the relayed marker must reach the crate")
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(relayed.trim())
                .unwrap()
                .get("method")
                .unwrap(),
            &serde_json::json!(PromptCompletedMarker::default().method())
        );
        peer.close_crate_side();
        peer.send(ControlBody::Notify {
            method: "test/after".into(),
            params: serde_json::json!({}),
        })
        .await;
        assert!(tokio::time::timeout(Duration::from_secs(2), completion)
            .await
            .expect("an unreachable crate must abort the waiter")
            .is_err());
    }

    /// A runner from the other side of a protocol bump fails the attach with a
    /// readable mismatch error, not a decode failure.
    #[tokio::test]
    async fn a_runner_on_another_protocol_version_fails_with_a_mismatch_error() {
        let tmp = tempfile::tempdir().unwrap();
        let (control, listener) = bind(&tmp);
        let fake = tokio::spawn(async move {
            accept_hello(
                &listener,
                "old",
                control_protocol::CONTROL_PROTOCOL_VERSION - 1,
            )
            .await
        });
        let error = connect(&control, "old", Arc::new(TerminalClaim::new()), false)
            .await
            .err()
            .expect("a version mismatch must fail the attach")
            .to_string();
        assert!(error.contains("runner Hello mismatch"), "{error}");
        assert!(
            error.contains(&format!(
                "protocol v{}",
                control_protocol::CONTROL_PROTOCOL_VERSION - 1
            )),
            "{error}"
        );
        let _ = fake.await;
    }

    /// An oversized reverse response becomes a bounded error and the
    /// connection stays usable.
    #[tokio::test]
    async fn oversized_reverse_reply_becomes_error_without_poisoning_connection() {
        use tokio::io::AsyncWriteExt;
        let tmp = tempfile::tempdir().unwrap();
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
            for n in 1..=2 {
                let body = ControlBody::Notify {
                    method: "x/frame".into(),
                    params: serde_json::json!({ "n": n }),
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
        let completion = client.prompt(serde_json::json!({})).await.unwrap();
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

    #[tokio::test]
    async fn attached_session_prompt_errors_reset_tear_down_or_end_the_turn() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::state::AcpSessionId;

        // -32000 alone is not a login: some adapters use it for any failure.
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
                        ControlBody::ResumeSession => ControlBody::SessionReady {
                            acp_session_id: "sid-stored".into(),
                            result: serde_json::json!({}),
                            adapter_frames: 0,
                        },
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
                    false,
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
                )
                .await
                .unwrap();
                client.send_prompt("continue", &[]).await.unwrap();
                let mut recovery = Vec::new();
                while let Some(event) = client.next_event().await {
                    match event {
                        Event::SessionContextReset { .. } => recovery.push("reset"),
                        Event::Stopped { reason, .. } if reason == "stored_session_rejected" => {
                            recovery.push("stopped");
                        }
                        // Any other rejection ends only the turn (#5662).
                        Event::Stopped { reason, .. } if reason == "prompt_rejected" => {
                            recovery.push("rejected");
                            break;
                        }
                        Event::Stopped { reason, .. } => panic!("{message}: stopped as {reason}"),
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
    #[tokio::test]
    async fn same_id_reattach_announces_no_reset() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::state::AcpSessionId;
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("same-id.sock");
        let control = crate::process::worker::control_socket_sibling(&socket);
        let listener = tokio::net::UnixListener::bind(control).unwrap();
        let runner = async {
            let (mut peer, _) = listener.accept().await.unwrap();
            control_protocol::write_frame(
                &mut peer,
                &ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: "same-id".into(),
                },
            )
            .await
            .unwrap();
            while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                match frame {
                    ControlBody::Attach { .. } => {}
                    ControlBody::Initialize { .. } => {
                        control_protocol::write_frame(&mut peer, &ControlBody::Initialized {
                            result: serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        }).await.unwrap();
                    }
                    ControlBody::ResumeSession => {
                        control_protocol::write_frame(
                            &mut peer,
                            &ControlBody::SessionReady {
                                acp_session_id: "actual".into(),
                                result: serde_json::json!({}),
                                adapter_frames: 0,
                            },
                        )
                        .await
                        .unwrap();
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
            }
        };
        let daemon = async {
            let mut client = AcpClient::attach(
                socket,
                temp.path().into(),
                vec![],
                "actual".into(),
                true,
                AcpSessionId("same-id".into()),
                None,
                "codex".into(),
                None,
                None,
                None,
                None,
                None,
                false,
                None,
            )
            .await
            .unwrap();
            // The reset, when emitted, precedes the assignment.
            loop {
                match client.next_event().await.unwrap() {
                    Event::SessionContextReset { .. } => panic!("same id must not reset"),
                    Event::AcpSessionAssigned { .. } => break,
                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
            client.shutdown().await.unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(runner, daemon);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_identity_reattach_preserves_a_full_wire_byte_backlog() {
        use crate::acp::acp_client::AcpClient;
        use crate::acp::state::AcpSessionId;
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("byte-backlog.sock");
        let control = crate::process::worker::control_socket_sibling(&socket);
        let listener = tokio::net::UnixListener::bind(control).unwrap();
        let own_file = temp.path().join("own");
        let (callback_done, callback_ready) = oneshot::channel();
        let runner = async {
            let (mut peer, _) = listener.accept().await.unwrap();
            control_protocol::write_frame(
                &mut peer,
                &ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: "byte-backlog".into(),
                },
            )
            .await
            .unwrap();
            let mut callback_done = Some(callback_done);
            while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                match frame {
                    ControlBody::Attach { .. } => {}
                    ControlBody::Initialize { .. } => {
                        control_protocol::write_frame(&mut peer, &ControlBody::Initialized {
                            result: serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        }).await.unwrap();
                    }
                    ControlBody::ResumeSession => {
                        let mut wire_total = 0;
                        for id in ["a", "b", "c"] {
                            // Integer priorities become typed f64 values. Their later
                            // encoding can exceed the original valid runner backlog.
                            let body = ControlBody::Notify {
                                method: "session/update".into(),
                                params: serde_json::json!({
                                    "sessionId":"s",
                                    "update":{"sessionUpdate":"tool_call","toolCallId":id,"title":"t",
                                        "content":vec![serde_json::json!({"type":"content","content":{
                                            "type":"text","text":"x","annotations":{"priority":1}}});100]},
                                    "_meta":{"pad":"x".repeat(44_730_469)}
                                }),
                            };
                            let frame = control_protocol::encode_frame(&body).unwrap();
                            wire_total += frame.len();
                            assert!(wire_total <= control_protocol::MAX_CONTROL_QUEUE_BYTES);
                            control_protocol::write_encoded_frame(&mut peer, &frame)
                                .await
                                .unwrap();
                        }
                        // SDK dispatch is ordered: this denied callback proves all
                        // three updates reached pending admission before readiness.
                        control_protocol::write_frame(
                            &mut peer,
                            &ControlBody::ServerCall {
                                call_id: 1,
                                method: "fs/read_text_file".into(),
                                params: serde_json::json!({"sessionId":"unknown","path":own_file}),
                            },
                        )
                        .await
                        .unwrap();
                    }
                    ControlBody::ServerError { call_id: 1, error } => {
                        assert_eq!(error.code, -32602);
                        control_protocol::write_frame(
                            &mut peer,
                            &ControlBody::SessionReady {
                                acp_session_id: "s".into(),
                                result: serde_json::json!({}),
                                adapter_frames: 0,
                            },
                        )
                        .await
                        .unwrap();
                        control_protocol::write_frame(&mut peer, &ControlBody::ServerCall {
                            call_id: 2, method: "fs/write_text_file".into(),
                            params: serde_json::json!({"sessionId":"s","path":own_file,"content":"owned"}),
                        }).await.unwrap();
                    }
                    ControlBody::ServerResult { call_id: 2, .. } => {
                        callback_done.take().unwrap().send(()).unwrap();
                    }
                    other => panic!("unexpected frame {other:?}"),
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
                AcpSessionId("byte-backlog".into()),
                None,
                "codex".into(),
                None,
                None,
                None,
                None,
                None,
                false,
                None,
            )
            .await
            .expect("producer-admitted backlog must attach");
            let mut calls = Vec::new();
            while calls.len() < 3 {
                match client.next_event().await.unwrap() {
                    Event::ToolCallStarted { tool_call } => calls.push(tool_call.id),
                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
            callback_ready.await.unwrap();
            client.shutdown().await.unwrap();
            assert_eq!(calls, ["a", "b", "c"]);
            assert_eq!(std::fs::read_to_string(&own_file).unwrap(), "owned");
        };
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            tokio::join!(runner, daemon);
        })
        .await
        .unwrap();
    }

    /// An untrusted Hello, an absent socket, or a hard dial error yields no client.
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
                                            control.deliver_prompt_completion(marker)
                                        {
                                            adopted_tx.send(outcome).unwrap();
                                        }
                                    }
                                    SessionIngressNotification::AuthStatus(_)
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
                        assert_eq!(adopted_rx.recv().await.unwrap(), end("end_turn"));
                        assert_eq!(applied.load(AtomicOrdering::Relaxed), 1);

                        let (entered_rx, release_tx) = arm();
                        let mut completion = client.prompt(serde_json::json!({})).await.unwrap();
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
                        assert_eq!(completion.await.unwrap(), end("end_turn"));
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
}
