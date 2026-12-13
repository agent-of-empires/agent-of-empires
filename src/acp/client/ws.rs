//! WebSocket client for the structured view broadcast stream.
//!
//! Subscribes to `/sessions/{id}/acp/ws?since=N` and yields a
//! stream of decoded events. The daemon may push these shapes:
//!
//! - An `AcpBroadcastFrame` (`session_id`, `seq`, `event`, no `kind`):
//!   the next replayed or live event.
//! - `{"kind":"lagged"}`: the in-memory ring buffer evicted events
//!   the client hadn't acked yet. The consumer must drop its local
//!   state and rehydrate via [`super::http::HttpClient::replay`].
//! - `{"kind":"heartbeat"}`: the app-level keepalive the daemon emits
//!   on every ping tick (`PING_INTERVAL` in `src/server/acp_ws.rs`).
//!   Carries no state, so the reader loop drops it without waking the
//!   consumer. A `kind` this build does not recognise is a control
//!   frame from a newer daemon and is dropped the same way, never
//!   parsed as an event frame (#3560). See `parse_text`.
//!
//! Native authentication uses a sensitive Authorization header, never the URL.
//!
//! A `--auth=passphrase` daemon never mints a bearer token, so when only a
//! passphrase resolves the upgrade request instead carries `Cookie:
//! aoe_session=...` and `Sec-WebSocket-Protocol: aoe-auth,
//! aoe-device.<secret>` headers, the same passphrase-login session
//! `HttpClient` uses (see `passphrase_session`). `aoe-auth` must be offered
//! alongside the device-binding value: the daemon (`acp_ws.rs`) only echoes
//! a `Sec-WebSocket-Protocol` response header, at all, when the client
//! offered that literal string, and tungstenite fails the handshake outright
//! if the response omits it while the request carried one (RFC 6455). The
//! web client already offers it the same way (`useAcpSession.ts`).

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::header::{self, HeaderName, HeaderValue};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::debug;

use super::passphrase_session::{self, Credential, PassphraseSessionCache};
use crate::acp::protocol::AcpBroadcastFrame;
use crate::acp::state::AcpState;
use crate::acp::transcript::{TranscriptDelta, TranscriptRow};
use crate::daemon::{
    websocket::{self, NativeSocket},
    WsError,
};
use crate::daemon::{ApiErrorCode, DaemonEndpoint, RUNTIME_PROTOCOL_VERSION};

/// One message off the structured view WebSocket.
#[derive(Debug, Clone)]
pub enum WsMessage {
    /// A normal structured view event frame. Consumed by `aoe acp tail`,
    /// which dumps the raw stream; the structured view reads the two folded
    /// projections below instead (control state and transcript rows).
    Frame(Arc<AcpBroadcastFrame>),
    /// The server-folded CONTROL state (turn flags, approvals, elicitations,
    /// usage, modes, commands, plan), sent on connect and after events that change it.
    /// Boxed because `AcpState` dwarfs the other variants. Tier 1.3.
    ///
    /// `unchanged` names the cold fields the server omitted because this
    /// connection already has them (see `COLD_STATE_FIELDS` in
    /// `src/server/acp_ws.rs`). They deserialize to their empty defaults, so a
    /// consumer must keep what it holds for those rather than adopt the blank.
    ReducedState {
        seq: u64,
        state: Box<AcpState>,
        unchanged: Vec<String>,
    },
    /// Daemon's in-memory ring evicted events the client missed.
    /// Consumer should drop local reducer state and call
    /// `HttpClient::replay(since=last_seq)` to rehydrate.
    Lagged,
    /// The reconnect cursor lies outside the retained history. The snapshots
    /// that follow rebuild the view from the retained rows, so the consumer
    /// must reset its cursor and rows before applying them.
    CursorOutsideRetainedHistory,
    /// Connect (and reconnect) snapshot of the server-folded transcript
    /// rows. The consumer reconciles these into its row buffer by id, so an
    /// overlap with an initial `?view=rows` replay is idempotent.
    /// `rows` are what the events in `(base_seq, seq]` render. With
    /// `has_more_history` the consumer drops the rows it holds and pages the
    /// older ones over `?view=rows&before=`; without it, it keeps them.
    TranscriptSnapshot {
        rows: Vec<TranscriptRow>,
        seq: u64,
        base_seq: u64,
        has_more_history: bool,
    },
    /// One incremental row change the server folded from a live event.
    /// Boxed: a `Patch` carries a full `TranscriptRow`, which would otherwise
    /// bloat every `WsMessage` (and the `EmbeddedEvent` that wraps it).
    TranscriptDelta {
        seq: u64,
        delta: Box<TranscriptDelta>,
    },
}

/// Handle to a running WebSocket reader task. Drop or call
/// [`Self::shutdown`] to close the connection.
pub struct WsHandle {
    rx: mpsc::Receiver<Result<WsMessage, WsError>>,
    task: JoinHandle<()>,
    /// Cancellation signal observed by `reader_loop`. The previous
    /// shape used `mpsc::channel(1)` for a single shot signal; a
    /// `CancellationToken` is the same shape with the rest of the
    /// codebase (`state.shutdown`, tunnel watchdog) and avoids the
    /// `Option<Sender>` dance because cancellation is idempotent.
    shutdown: tokio_util::sync::CancellationToken,
    /// Drop-cancel: restores the prior `mpsc::Sender`-drop semantics
    /// from before #1295. Without this, dropping a `WsHandle` without
    /// an explicit `shutdown().await` would leave `reader_loop` parked
    /// on `stream.next()` instead of sending a Close frame and
    /// exiting. The guard cancels the same token on drop; the
    /// explicit `shutdown()` path's earlier `cancel()` is idempotent
    /// so there is no double-cancel hazard.
    _drop_guard: tokio_util::sync::DropGuard,
}

/// Wait this long for the reader task to send its close frame and
/// exit cleanly before falling back to `abort()`. Picked so a healthy
/// loopback round-trip lands well inside the budget while a stuck
/// task still doesn't block our caller's teardown.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);

impl WsHandle {
    /// A handle that never yields a frame, for views that only need a live
    /// connection to exist.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        let (_frame_tx, frame_rx) = mpsc::channel(1);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let _drop_guard = shutdown.clone().drop_guard();
        Self {
            rx: frame_rx,
            task: tokio::spawn(std::future::pending()),
            shutdown,
            _drop_guard,
        }
    }

    /// A handle fed by the test, with no socket behind it.
    #[cfg(test)]
    pub(crate) fn for_test_with(rx: mpsc::Receiver<Result<WsMessage, WsError>>) -> Self {
        let shutdown = tokio_util::sync::CancellationToken::new();
        Self {
            rx,
            task: tokio::spawn(async {}),
            _drop_guard: shutdown.clone().drop_guard(),
            shutdown,
        }
    }

    pub async fn recv(&mut self) -> Option<Result<WsMessage, WsError>> {
        self.rx.recv().await
    }

    /// Non-blocking receive. Unlike polling `recv()` once, it never reports
    /// "empty" for a queued frame because tokio's cooperative budget ran out.
    pub fn try_recv(&mut self) -> Result<Result<WsMessage, WsError>, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Ask the reader task to send a Close frame and finish cleanly.
    /// Falls back to `abort()` if the task doesn't finish within
    /// `SHUTDOWN_GRACE` so a stuck or already-aborted task can't
    /// block teardown.
    pub async fn shutdown(self) {
        self.shutdown.cancel();
        let mut task = self.task;
        if tokio::time::timeout(SHUTDOWN_GRACE, &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

/// Connect to the structured view broadcast stream for `session_id` starting
/// after `since` (use `0` for full replay), with every frame after it however
/// far behind it is. Returns a handle whose `recv()` yields decoded messages
/// until the stream ends or errors.
pub async fn connect(
    endpoint: &DaemonEndpoint,
    session_id: &str,
    since: u64,
) -> Result<WsHandle, WsError> {
    let query = format!("since={since}&frames=1&bounded=0&protocol={RUNTIME_PROTOCOL_VERSION}");
    open(endpoint, session_id, &query).await
}

/// [`connect`], with control over whether the server forwards the raw event
/// frames. A consumer that renders only the folded projections (the native
/// structured view since Tier 1.3) passes `forward_frames: false` so the
/// replayed events are not shipped on every open.
pub async fn connect_with(
    endpoint: &DaemonEndpoint,
    session_id: &str,
    since: u64,
    forward_frames: bool,
) -> Result<WsHandle, WsError> {
    let query = format!(
        "since={since}&frames={}&protocol={RUNTIME_PROTOCOL_VERSION}",
        u8::from(forward_frames)
    );
    open(endpoint, session_id, &query).await
}

async fn open(
    endpoint: &DaemonEndpoint,
    session_id: &str,
    query: &str,
) -> Result<WsHandle, WsError> {
    let session_id = crate::daemon::transport::path_segment(session_id)?;
    let path = format!("/sessions/{session_id}/acp/ws");
    match connect_session(endpoint, &path, query).await {
        Ok(NativeSocket::Unix(stream)) => start_reader(*stream).await,
        Ok(NativeSocket::Tcp(stream)) => start_reader(*stream).await,
        Err(WsError::Rejected {
            code: Some(ApiErrorCode::ProtocolMismatch),
            ..
        }) => Err(WsError::ProtocolSkew {
            expected: RUNTIME_PROTOCOL_VERSION,
            actual: None,
        }),
        Err(error) => Err(error),
    }
}

/// How long the upgraded peer has to send its protocol hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);

/// Read the peer's first data frame and require it to be the protocol hello for
/// this build, so a mixed-version peer is refused before any state frame is parsed.
async fn expect_protocol_hello<S>(stream: &mut WebSocketStream<S>) -> Result<(), WsError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    #[derive(serde::Deserialize)]
    struct Hello {
        kind: String,
        version: u16,
    }
    let first = tokio::time::timeout(HELLO_TIMEOUT, async {
        loop {
            match stream.next().await {
                Some(Ok(Message::Text(text))) => return Ok(text),
                Some(Ok(Message::Ping(payload))) => {
                    let _ = stream.send(Message::Pong(payload)).await;
                }
                Some(Ok(Message::Close(frame))) => {
                    return Err(WsError::UnexpectedClose(frame.map(|f| f.code)))
                }
                Some(Ok(Message::Binary(_))) => {
                    return Err(WsError::ProtocolSkew {
                        expected: RUNTIME_PROTOCOL_VERSION,
                        actual: None,
                    })
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(WsError::from(error)),
                None => return Err(WsError::UnexpectedClose(None)),
            }
        }
    })
    .await
    .map_err(|_| WsError::UnexpectedClose(None))??;
    let actual = serde_json::from_str::<Hello>(&first)
        .ok()
        .filter(|hello| hello.kind == "protocol")
        .map(|hello| hello.version);
    if actual == Some(RUNTIME_PROTOCOL_VERSION) {
        return Ok(());
    }
    Err(WsError::ProtocolSkew {
        expected: RUNTIME_PROTOCOL_VERSION,
        actual,
    })
}

async fn start_reader<S>(mut stream: WebSocketStream<S>) -> Result<WsHandle, WsError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    expect_protocol_hello(&mut stream).await?;
    let (frame_tx, frame_rx) = mpsc::channel(64);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let _drop_guard = shutdown.clone().drop_guard();
    let task = tokio::spawn(reader_loop(stream, frame_tx, shutdown.clone()));
    Ok(WsHandle {
        rx: frame_rx,
        task,
        shutdown,
        _drop_guard,
    })
}

/// Open the session stream, retrying once after a fresh passphrase login if a
/// *cached* session was rejected (rotated passphrase, expired or evicted
/// session), or if a bearer token alone was refused and a passphrase resolves (a
/// daemon that also requires the second factor). A first-ever login failure is
/// not retried: the passphrase itself is wrong, not merely stale.
async fn connect_session(
    endpoint: &DaemonEndpoint,
    path: &str,
    query: &str,
) -> Result<NativeSocket, WsError> {
    let cache = PassphraseSessionCache::default();
    let may_retry = passphrase_session::may_retry_with_login(endpoint, &cache);
    let headers = session_headers(endpoint, &cache, false).await?;
    match websocket::connect_with_headers(endpoint, path, Some(query), &headers).await {
        Err(error) if may_retry && is_unauthorized(&error) => {
            cache.invalidate(endpoint);
            let headers = session_headers(endpoint, &cache, true).await?;
            websocket::connect_with_headers(endpoint, path, Some(query), &headers).await
        }
        connected => connected,
    }
}

/// The passphrase-login headers this upgrade must carry, or none when the endpoint needs
/// none: a bearer token already rides the `Authorization` header.
async fn session_headers(
    endpoint: &DaemonEndpoint,
    cache: &PassphraseSessionCache,
    force_session: bool,
) -> Result<Vec<(HeaderName, HeaderValue)>, WsError> {
    if passphrase_session::select_credential(endpoint, cache, force_session) != Credential::Session
    {
        return Ok(Vec::new());
    }
    let session = match cache.get(endpoint) {
        Some(session) => session,
        None => passphrase_session::login(endpoint, cache).await?,
    };
    let cookie = HeaderValue::from_str(&session.cookie).map_err(|_| WsError::InvalidUrl)?;
    // `aoe-auth` must be offered too: the daemon only echoes a
    // `Sec-WebSocket-Protocol` response header when the client offered that
    // exact literal, and tungstenite hard-fails the handshake
    // (`NoSubProtocol`) if the response omits it while the request carried
    // one. See the module doc comment.
    let protocol =
        HeaderValue::from_str(&format!("aoe-auth, aoe-device.{}", session.binding_secret))
            .map_err(|_| WsError::InvalidUrl)?;
    Ok(vec![
        (header::COOKIE, cookie),
        (header::SEC_WEBSOCKET_PROTOCOL, protocol),
    ])
}

/// Only a 401 means the credential was rejected; every other failure is a
/// real transport or handshake error and must not trigger a re-login.
fn is_unauthorized(error: &WsError) -> bool {
    matches!(
        error,
        WsError::Rejected { status, .. } if *status == reqwest::StatusCode::UNAUTHORIZED
    )
}

async fn reader_loop<S>(
    mut stream: WebSocketStream<S>,
    tx: mpsc::Sender<Result<WsMessage, WsError>>,
    shutdown: tokio_util::sync::CancellationToken,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                let _ = stream
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: "client shutdown".into(),
                    })))
                    .await;
                return;
            }
            next = stream.next() => {
                match next {
                    Some(Ok(Message::Text(text))) => {
                        // `Ok(None)` is a keepalive: nothing to wake the consumer for.
                        let delivery = match parse_text(&text) {
                            Ok(None) => None,
                            Ok(Some(msg)) => Some(Ok(msg)),
                            Err(error) => Some(Err(error)),
                        };
                        if let Some(delivery) = delivery {
                            if tx.send(delivery).await.is_err() {
                                return; // consumer dropped
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = stream.send(Message::Pong(payload)).await;
                    }
                    // The daemon never sends binary; ignore defensively.
                    Some(Ok(
                        Message::Binary(_) | Message::Pong(_) | Message::Frame(_),
                    )) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|f| f.code);
                        let _ = tx.send(Err(WsError::UnexpectedClose(code))).await;
                        return;
                    }
                    Some(Err(e)) => {
                        let _ = tx.send(Err(WsError::from(e))).await;
                        return;
                    }
                    None => {
                        let _ = tx.send(Err(WsError::UnexpectedClose(None))).await;
                        return;
                    }
                }
            }
        }
    }
}

/// Decode one text frame. `Ok(None)` means the frame was a sentinel with
/// nothing for the consumer to act on (the daemon's keepalive), which is
/// distinct from `Err` because consumers escalate a parse error to a
/// socket teardown and reconnect.
fn parse_text(raw: &str) -> Result<Option<WsMessage>, WsError> {
    // An event frame serializes only session_id/seq/event, so the presence of
    // `kind` alone marks a control frame. `Option<Option<_>>` tells an absent
    // `kind` apart from a present-but-null one.
    #[derive(serde::Deserialize)]
    struct KindProbe {
        #[serde(default, deserialize_with = "present")]
        kind: Option<Option<serde_json::Value>>,
    }
    fn present<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<serde_json::Value>>, D::Error> {
        Option::<serde_json::Value>::deserialize(d).map(Some)
    }
    #[derive(serde::Deserialize)]
    struct TranscriptSnapshotFrame {
        rows: Vec<TranscriptRow>,
        seq: u64,
        #[serde(default)]
        base_seq: u64,
        #[serde(default)]
        has_more_history: bool,
    }
    #[derive(serde::Deserialize)]
    struct TranscriptDeltaFrame {
        seq: u64,
        delta: TranscriptDelta,
    }
    #[derive(serde::Deserialize)]
    struct ReducedStateFrame {
        seq: u64,
        state: AcpState,
        #[serde(default)]
        unchanged: Vec<String>,
    }
    if let Ok(KindProbe { kind: Some(kind) }) = serde_json::from_str::<KindProbe>(raw) {
        let kind = kind.unwrap_or(serde_json::Value::Null);
        match kind.as_str() {
            Some("lagged") => return Ok(Some(WsMessage::Lagged)),
            Some("cursor_outside_retained_history") => {
                return Ok(Some(WsMessage::CursorOutsideRetainedHistory))
            }
            // App-level keepalive (#2287).
            Some("heartbeat") => return Ok(None),
            // Server-folded transcript rows (Tier 4). The connect snapshot
            // carries every row; each live event carries its row delta.
            Some("transcript_snapshot") => {
                let frame: TranscriptSnapshotFrame =
                    serde_json::from_str(raw).map_err(|_| WsError::Parse)?;
                return Ok(Some(WsMessage::TranscriptSnapshot {
                    rows: frame.rows,
                    seq: frame.seq,
                    base_seq: frame.base_seq,
                    has_more_history: frame.has_more_history,
                }));
            }
            Some("transcript_delta") => {
                let frame: TranscriptDeltaFrame =
                    serde_json::from_str(raw).map_err(|_| WsError::Parse)?;
                return Ok(Some(WsMessage::TranscriptDelta {
                    seq: frame.seq,
                    delta: Box::new(frame.delta),
                }));
            }
            // Server-folded control state (Tier 1.3), sent on connect and
            // after events that change it.
            Some("reduced_state") => {
                let frame: ReducedStateFrame =
                    serde_json::from_str(raw).map_err(|_| WsError::Parse)?;
                return Ok(Some(WsMessage::ReducedState {
                    seq: frame.seq,
                    state: Box::new(frame.state),
                    unchanged: frame.unchanged,
                }));
            }
            // A sentinel a newer daemon grew. Dropping it is safe: every
            // projection above is re-sent on connect and when it changes (#3560).
            _ => {
                debug!(
                    target: "acp.client.ws",
                    "ignoring unrecognized ws control frame"
                );
                return Ok(None);
            }
        }
    }
    // No `kind` key (or not a JSON object): parse as a raw event frame. A
    // genuinely malformed frame fails here and surfaces as WsError::Parse,
    // which the consumer treats as a dropped socket.
    let frame: AcpBroadcastFrame = serde_json::from_str(raw).map_err(|_| WsError::Parse)?;
    Ok(Some(WsMessage::Frame(Arc::new(frame))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Source;

    fn endpoint(base: &str, token: Option<&str>) -> DaemonEndpoint {
        DaemonEndpoint::new(base.to_string(), token.map(str::to_string), Source::Env)
    }

    /// Serves the session upgrade route and sends `first_frame` right after
    /// the upgrade; the counter records upgrades the client attempted. It
    /// serves no other route, so a refusal can only come from that socket.
    async fn mock_daemon(
        first_frame: axum::extract::ws::Message,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::extract::ws::WebSocketUpgrade;
        use axum::http::{HeaderMap, Uri};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let upgrades = Arc::new(AtomicUsize::new(0));
        let counter = upgrades.clone();
        let router = axum::Router::new().route(
            "/sessions/{id}/acp/ws",
            axum::routing::get(move |uri: Uri, headers: HeaderMap, ws: WebSocketUpgrade| {
                counter.fetch_add(1, Ordering::SeqCst);
                assert_eq!(uri.path(), "/sessions/s%2F1%3Fx%23%25/acp/ws");
                assert_eq!(
                    uri.query(),
                    Some(format!("since=42&frames=0&protocol={RUNTIME_PROTOCOL_VERSION}").as_str())
                );
                assert_eq!(
                    headers.get("authorization").unwrap(),
                    format!("Bearer {}", "b".repeat(64)).as_str()
                );
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let _ = socket.send(first_frame).await;
                        let _ = socket.recv().await;
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (base, upgrades, server)
    }

    #[tokio::test]
    async fn connect_requires_the_protocol_hello_on_the_upgraded_socket() {
        use axum::extract::ws::Message as ServerMessage;
        use std::sync::atomic::Ordering;

        let hello = |version: u16| format!(r#"{{"kind":"protocol","version":{version}}}"#);
        let text = |frame: String| ServerMessage::Text(frame.into());
        let v4_first_frame = r#"{"kind":"reduced_state","seq":1,"state":{}}"#.to_string();
        for (first_frame, refused) in [
            (text(hello(RUNTIME_PROTOCOL_VERSION)), None),
            (
                text(hello(RUNTIME_PROTOCOL_VERSION + 1)),
                Some(Some(RUNTIME_PROTOCOL_VERSION + 1)),
            ),
            (
                text(hello(RUNTIME_PROTOCOL_VERSION - 1)),
                Some(Some(RUNTIME_PROTOCOL_VERSION - 1)),
            ),
            (text(v4_first_frame), Some(None)),
            (
                ServerMessage::Binary(hello(RUNTIME_PROTOCOL_VERSION).into_bytes().into()),
                Some(None),
            ),
        ] {
            let (base, upgrades, server) = mock_daemon(first_frame).await;
            let endpoint = endpoint(&base, Some(&"b".repeat(64)));
            let result = connect_with(&endpoint, "s/1?x#%", 42, false).await;
            match refused {
                None => result.unwrap().shutdown().await,
                Some(actual) => assert!(matches!(
                    result,
                    Err(WsError::ProtocolSkew { expected, actual: got })
                        if expected == RUNTIME_PROTOCOL_VERSION && got == actual
                )),
            }
            assert_eq!(upgrades.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }

    /// How each `{"kind":...}` frame the daemon can send must classify, and
    /// how a `kind`-less object must classify.
    ///
    /// The heartbeat row is the #3171 regression: the daemon emits
    /// `{"kind":"heartbeat"}` every `PING_INTERVAL` (30s); before it was
    /// handled it fell through to the `AcpBroadcastFrame` parse, failed on a
    /// missing field, and surfaced as `WsError::Parse`, which
    /// `tui::structured_view` treats as a dropped socket: an error toast plus
    /// a full reconnect every 30 seconds on any quiet session.
    ///
    /// The `something_new` rows are the general case: a `frames=0` client
    /// receives only `kind`-tagged control frames, so any `kind` this build
    /// does not recognize (a newer daemon's sentinel) must be ignored rather
    /// than fall through to the event-frame parse. That fall-through failed
    /// with "missing field `event`" and drove acp.tui.ws into a tight
    /// reconnect loop against the connect-snapshot control frame.
    #[derive(Debug)]
    enum Expect {
        Lagged,
        CursorLost,
        Ignored,
        ParseError,
    }

    #[test]
    fn parse_text_classifies_kind_sentinels() {
        let cases = [
            // Ring buffer evicted events; consumer must rehydrate.
            (r#"{"kind":"lagged"}"#, Expect::Lagged),
            // Reconnect cursor outside the retained history; both shapes.
            (
                r#"{"kind":"cursor_outside_retained_history","since":20,"lowest_seq":5,"highest_seq":8}"#,
                Expect::CursorLost,
            ),
            (
                r#"{"kind":"cursor_outside_retained_history","since":20,"lowest_seq":null,"highest_seq":8}"#,
                Expect::CursorLost,
            ),
            // Keepalive: no consumer-visible state, must not wake the
            // consumer and must not read as a dropped socket.
            (r#"{"kind":"heartbeat"}"#, Expect::Ignored),
            // A sentinel this build does not know is dropped, not escalated
            // to a reconnect (#3560); the daemon re-sends every projection.
            (r#"{"kind":"something_new"}"#, Expect::Ignored),
            (
                r#"{"kind":"something_new","session_id":"s-1","seq":9}"#,
                Expect::Ignored,
            ),
            (r#"{"kind":null}"#, Expect::Ignored),
            // A present `kind` of a non-string JSON type still marks a
            // control frame: it must be ignored, never routed to the
            // event parse.
            (r#"{"kind":42}"#, Expect::Ignored),
            // No `kind` and no event shape: genuinely malformed.
            (r#"{"session_id":"s-1","seq":9}"#, Expect::ParseError),
        ];
        for (raw, expect) in cases {
            let got = parse_text(raw);
            match expect {
                Expect::Lagged => assert!(
                    matches!(got, Ok(Some(WsMessage::Lagged))),
                    "{raw}: expected Lagged, got {got:?}"
                ),
                Expect::CursorLost => assert!(
                    matches!(got, Ok(Some(WsMessage::CursorOutsideRetainedHistory))),
                    "{raw}: expected CursorOutsideRetainedHistory, got {got:?}"
                ),
                Expect::Ignored => assert!(
                    matches!(got, Ok(None)),
                    "{raw}: expected to be ignored, got {got:?}"
                ),
                Expect::ParseError => {
                    assert!(got.is_err(), "{raw}: expected a parse error, got {got:?}")
                }
            }
        }
    }

    #[test]
    fn parse_text_reads_the_reduced_state_frame() {
        // An omitted field must default: a parse error reads as a dead socket.
        let raw = serde_json::json!({
            "kind": "reduced_state",
            "session_id": "s-1",
            "seq": 7,
            "state": {
                "session_id": "s-1",
                "agent": "claude",
                "model": null,
                "mode": "Default",
                "current_plan": null,
                "todos": [],
                "in_flight_tool": null,
                "pending_approvals": [],
                "thinking": null,
                "rate_limit": null,
                "turn_active": true,
                "last_seq": 7,
                "updated_at": "2026-08-16T00:00:00Z",
            },
        })
        .to_string();
        match parse_text(&raw) {
            Ok(Some(WsMessage::ReducedState { seq, state, .. })) => {
                assert_eq!(seq, 7);
                assert!(state.turn_active);
                assert!(state.available_modes.is_empty(), "absent field defaults");
                // `recent_diffs` is one of the server's cold fields (omitted
                // from the wire when unchanged, see `COLD_STATE_FIELDS` in
                // `src/server/acp_ws.rs`), so it must default the same way.
                assert!(state.recent_diffs.is_empty(), "absent field defaults");
            }
            other => panic!("expected reduced state, got {other:?}"),
        }
    }

    #[test]
    fn parse_text_carries_the_seq_of_a_transcript_delta() {
        let raw =
            r#"{"kind":"transcript_delta","session_id":"s-1","seq":12,"delta":{"Remove":"r-1"}}"#;
        match parse_text(raw) {
            Ok(Some(WsMessage::TranscriptDelta { seq, delta })) => {
                assert_eq!(seq, 12);
                assert!(matches!(*delta, TranscriptDelta::Remove(id) if id == "r-1"));
            }
            other => panic!("expected transcript delta, got {other:?}"),
        }
    }

    #[test]
    fn parse_text_reads_background_task_records_and_rejects_legacy_strings() {
        let frame = |tasks: serde_json::Value| {
            serde_json::json!({
                "kind": "reduced_state",
                "session_id": "s-1",
                "seq": 7,
                "state": {
                    "session_id": "s-1",
                    "agent": "claude",
                    "model": null,
                    "mode": "Default",
                    "current_plan": null,
                    "todos": [],
                    "in_flight_tool": null,
                    "pending_approvals": [],
                    "thinking": null,
                    "rate_limit": null,
                    "turn_active": true,
                    "last_seq": 7,
                    "updated_at": "2026-08-16T00:00:00Z",
                    "background_tasks": tasks,
                },
            })
            .to_string()
        };

        let record = serde_json::json!([
            {"task_id": "t-1", "command": "sleep 9", "status": "failed", "exit_code": 2},
        ]);
        match parse_text(&frame(record)) {
            Ok(Some(WsMessage::ReducedState { state, .. })) => {
                let task = &state.background_tasks[0];
                assert_eq!(task.command, "sleep 9");
                assert_eq!(task.status, crate::acp::state::BackgroundTaskStatus::Failed);
                assert_eq!(task.exit_code, Some(2));
            }
            other => panic!("expected reduced state, got {other:?}"),
        }

        // A pre-record daemon sends task ids; the hello version check
        // keeps such a daemon from reaching this parser.
        let legacy = frame(serde_json::json!(["t-1"]));
        assert!(matches!(parse_text(&legacy), Err(WsError::Parse)));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_headers_add_nothing_when_a_bearer_token_resolves() {
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);
        let e = endpoint("http://127.0.0.1:8080", Some("tok"));
        let cache = PassphraseSessionCache::default();
        assert!(session_headers(&e, &cache, false).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_headers_add_nothing_without_token_or_passphrase() {
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);
        let e = endpoint("http://127.0.0.1:8080", None);
        let cache = PassphraseSessionCache::default();
        assert!(session_headers(&e, &cache, false).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_cached_session_wins_over_a_bearer_but_a_bearer_alone_sends_no_session() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _env =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", "hunter2")]);
        let e = endpoint("http://127.0.0.1:8080", Some("tok"));
        let cache = PassphraseSessionCache::default();
        assert!(session_headers(&e, &cache, false).await.unwrap().is_empty());
        cache.set_for_test(passphrase_session::PassphraseSession {
            cookie: "aoe_session=abc123".to_string(),
            binding_secret: "the-binding-secret".to_string(),
        });
        let headers = session_headers(&e, &cache, false).await.unwrap();
        assert!(headers.iter().any(|(name, _)| *name == header::COOKIE));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_headers_carry_a_cached_passphrase_session() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _env =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", "hunter2")]);
        let e = endpoint("http://127.0.0.1:8080", None);
        let cache = PassphraseSessionCache::default();
        cache.set_for_test(passphrase_session::PassphraseSession {
            cookie: "aoe_session=abc123".to_string(),
            binding_secret: "the-binding-secret".to_string(),
        });

        let headers = session_headers(&e, &cache, false).await.unwrap();
        let value_of = |name: header::HeaderName| {
            headers
                .iter()
                .find(|(header, _)| *header == name)
                .map(|(_, value)| value.to_str().unwrap().to_string())
        };

        assert_eq!(
            value_of(header::COOKIE).as_deref(),
            Some("aoe_session=abc123")
        );
        // Must include the `aoe-auth` literal alongside the device-binding
        // value, or the daemon never echoes a Sec-WebSocket-Protocol
        // response header and tungstenite fails the handshake outright.
        assert_eq!(
            value_of(header::SEC_WEBSOCKET_PROTOCOL).as_deref(),
            Some("aoe-auth, aoe-device.the-binding-secret")
        );
    }

    #[test]
    fn only_a_401_counts_as_a_rejected_credential() {
        let rejected = WsError::Rejected {
            status: reqwest::StatusCode::UNAUTHORIZED,
            code: None,
        };
        assert!(is_unauthorized(&rejected));
        assert!(!is_unauthorized(&WsError::Rejected {
            status: reqwest::StatusCode::FORBIDDEN,
            code: None,
        }));
        assert!(!is_unauthorized(&WsError::Transport));
    }
}
