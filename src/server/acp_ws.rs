//! Acp WebSocket fanout.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{
    ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    Path, Query, State,
};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use tokio::select;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;
use tracing::{debug, warn};

/// WebSocket close code 1001 ("going away").
const CLOSE_CODE_GOING_AWAY: u16 = 1001;

use super::{AcpBroadcastFrame, AppState};
use crate::acp::state::{projects_control_state, AcpSessionId, AcpState, AgentName, Event};
use crate::acp::transcript::TranscriptModel;

/// Cadence at which the server emits an application-level Ping.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum gap allowed between Pongs before we tear down a stuck socket.
const PONG_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// The app-level keepalive frame emitted on every ping tick.
fn heartbeat_frame() -> String {
    r#"{"kind":"heartbeat"}"#.to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotProjection {
    #[default]
    Full,
    Web,
}

/// Query parameters for the structured view WS upgrade.
#[derive(Debug, Default, Deserialize)]
pub struct AcpWsQuery {
    #[serde(default)]
    pub since: Option<u64>,
    /// Set `frames=0` to receive only the folded projections (`reduced_state` +
    /// `transcript_snapshot` / `transcript_delta`) and none of the raw event frames they
    /// are built from.
    #[serde(default)]
    pub frames: Option<u8>,
    /// Web derives background-agent details from raw events, not control snapshots.
    #[serde(default)]
    pub projection: SnapshotProjection,
}

/// Public route handler for the structured view WebSocket.
///
/// CityHall client mode is refused for any target that is not a structured
/// session it owns: the socket streams the whole transcript and the live ACP
/// event frames, so a foreign or crafted id would hand a locked-down client
/// the same conversation content the gated REST reads refuse.
pub async fn acp_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<AcpWsQuery>,
) -> axum::response::Response {
    if let Some(resp) =
        crate::server::api::sessions::cityhall_block_non_structured(&state, &id).await
    {
        return resp;
    }
    // Logged at DEBUG so we can prove the route was reached even when the upgrade fails.
    let since = q.since.unwrap_or(0);
    let forward_frames = q.frames.unwrap_or(1) != 0;
    let projection = q.projection;
    debug!(
        target: "acp.ws",
        session = %id,
        since,
        forward_frames,
        "agent ws route entered, beginning upgrade"
    );
    let session_for_handler = id.clone();
    ws.protocols(["aoe-auth"])
        .on_upgrade(move |socket| async move {
            debug!(target: "acp.ws", session = %session_for_handler, "agent ws upgrade complete");
            handle(
                socket,
                session_for_handler,
                state,
                since,
                forward_frames,
                projection,
            )
            .await
        })
        .into_response()
}

async fn handle(
    mut socket: WebSocket,
    session_id: String,
    state: Arc<AppState>,
    since: u64,
    forward_frames: bool,
    projection: SnapshotProjection,
) {
    // Clone the shutdown token so this handler exits promptly when the daemon receives
    // SIGINT/SIGTERM/SIGHUP, instead of holding axum's graceful drain open until the
    // browser tab decides to disconnect.
    let shutdown = state.shutdown.clone();

    // Subscribe BEFORE the replay snapshot so events published in the window between
    // snapshot and live-loop entry land in `rx`.
    let mut rx = state.acp_events_tx.subscribe();

    // Each connection deterministically reduces the ordered event stream into
    // control state. Agent and model seed identity until an event changes it.
    let (agent, model) = seed_identity(&state, &session_id).await;
    // Kept so a lag can rebuild the fold from the same identity seed.
    let seed = (agent.clone(), model.clone());
    let mut reduced = AcpState::new(AcpSessionId(session_id.clone()), agent, model);

    // Fold the same stream into the transcript snapshot and deltas.
    let mut transcript = TranscriptModel::new();
    // Per-connection memory of the cold state fields already delivered.
    let mut cold = ColdFieldCache::default();
    let mut folds = ConnectionFolds {
        reduced: &mut reduced,
        transcript: &mut transcript,
        cold: &mut cold,
        last_applied_seq: 0,
    };

    // Replay events newer than `since` immediately on connect.
    let mut runtime_snapshots = state.runtime.subscribe_snapshots();
    let replay_count = drain_replay_into_socket(
        &mut socket,
        &state,
        &session_id,
        since,
        forward_frames,
        projection,
        &mut folds,
    )
    .await;
    // Carried out of `folds` so the live loop can keep the control fold
    // idempotent against the drain/broadcast overlap.
    let mut last_applied_seq = folds.last_applied_seq;
    debug!(
        target: "acp.ws",
        session = %session_id,
        since,
        replayed = replay_count,
        "agent ws subscribed"
    );

    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // First tick fires immediately; consume it so the first ping waits
    // PING_INTERVAL rather than racing the upgrade handshake.
    ping_interval.tick().await;
    let mut last_pong_at = Instant::now();

    let mut shutting_down = false;
    loop {
        select! {
            _ = shutdown.cancelled() => {
                debug!(target: "acp.ws", session = %session_id, "shutdown signaled, closing");
                shutting_down = true;
                break;
            }
            client_msg = socket.recv() => {
                match client_msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Pong(_))) => {
                        // Browser ack of our keepalive Ping.
                        last_pong_at = Instant::now();
                        continue;
                    }
                    // Inbound messages from the client are not used today.
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => {
                        warn!(target: "acp.ws", "client recv error: {e}");
                        break;
                    }
                }
            }
            _ = ping_interval.tick() => {
                if last_pong_at.elapsed() > PONG_IDLE_TIMEOUT {
                    warn!(
                        target: "acp.ws",
                        session = %session_id,
                        idle_secs = last_pong_at.elapsed().as_secs(),
                        "agent ws idle reaper fired (no Pong from peer)"
                    );
                    break;
                }
                // App-level heartbeat the browser can actually see.
                if socket
                    .send(Message::Text(heartbeat_frame().into()))
                    .await
                    .is_err()
                {
                    debug!(target: "acp.ws", session = %session_id, "ws heartbeat send failed, peer gone");
                    break;
                }
                if socket
                    .send(Message::Ping(Vec::new().into()))
                    .await
                    .is_err()
                {
                    debug!(target: "acp.ws", session = %session_id, "ws Ping send failed, peer gone");
                    break;
                }
            }
            changed = runtime_snapshots.changed() => {
                if changed.is_err() { break; }
                if !send_native_state(
                    &state, &mut socket, &session_id, last_applied_seq, &reduced, &mut cold, true,
                ).await {
                    break;
                }
            }
            event = rx.recv() => {
                match event {
                    Ok(frame) => {
                        if frame.session_id != session_id {
                            continue;
                        }
                        if forward_frames {
                            let payload = match serde_json::to_string(&frame) {
                                Ok(s) => s,
                                Err(e) => {
                                    warn!(target: "acp.ws", "serialise frame: {e}");
                                    continue;
                                }
                            };
                            if socket.send(Message::Text(payload.into())).await.is_err() {
                                break;
                            }
                        }
                        // Reduce this event into the connection's control state and push
                        // the updated snapshot.
                        if frame.seq > last_applied_seq {
                            last_applied_seq = frame.seq;
                            let _ = reduced.apply_event(frame.seq, (*frame.event).clone());
                        }
                        if projects_control_state(&frame.event)
                            && !send_reduced_state(&state, &mut socket, &session_id, frame.seq, &reduced, projection, &mut cold).await
                        {
                            break;
                        }
                        // Fold the same event into the transcript render model and push
                        // each resulting row change as a `transcript_delta`.
                        let deltas = transcript.apply_event(frame.seq, &frame.event);
                        let mut socket_dead = false;
                        for delta in &deltas {
                            if !send_transcript_delta(&mut socket, &session_id, frame.seq, delta)
                                .await
                            {
                                socket_dead = true;
                                break;
                            }
                        }
                        if socket_dead {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        // Tell the client they missed events so they can request a
                        // snapshot+replay rather than silently diverging.
                        let gap = serde_json::json!({
                            "kind": "lagged",
                            "skipped": skipped,
                        });
                        let _ = socket
                            .send(Message::Text(gap.to_string().into()))
                            .await;
                        // Rebuild both folds before a later Stop reaches missed terminals.
                        let mut rebuilt = AcpState::new(
                            AcpSessionId(session_id.clone()),
                            seed.0.clone(),
                            seed.1.clone(),
                        );
                        let store = Arc::clone(&state.acp_event_store);
                        let session_for_read = session_id.clone();
                        let entries = tokio::task::spawn_blocking(move || {
                            store.replay_from(&session_for_read, 0)
                        })
                        .await
                        .unwrap_or_else(|error| {
                            warn!(target: "acp.ws", %error, "replay rebuild task failed");
                            Vec::new()
                        });
                        let mut rebuilt_transcript = TranscriptModel::new();
                        let mut folds = ConnectionFolds {
                            reduced: &mut rebuilt,
                            transcript: &mut rebuilt_transcript,
                            cold: &mut cold,
                            last_applied_seq: 0,
                        };
                        fold_connect_history(entries, since, &mut folds, false);
                        let highest = folds.last_applied_seq;
                        reduced = rebuilt;
                        transcript = rebuilt_transcript;
                        last_applied_seq = highest;
                        // The cold-field cache still describes what this socket
                        // holds, so an unchanged command list stays omitted.
                        if !send_reduced_state(
                            &state,
                            &mut socket,
                            &session_id,
                            highest,
                            &reduced,
                            projection,
                            &mut cold,
                        )
                        .await
                        {
                            break;
                        }
                        if !send_transcript_snapshot(
                            &mut socket,
                            &session_id,
                            highest.max(since),
                            &transcript,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }

    debug!(target: "acp.ws", session = %session_id, "agent ws disconnected");
    let close_frame = if shutting_down {
        Some(CloseFrame {
            code: CLOSE_CODE_GOING_AWAY,
            reason: "server shutdown".into(),
        })
    } else {
        None
    };
    let _ = socket.send(Message::Close(close_frame)).await;
}

/// Read every stored event for `session_id` with `seq > since` out of the disk-backed event
/// store, fold it into both projections, and (unless the client opted out with `frames=0`)
/// forward it to the socket as an `AcpBroadcastFrame`.
async fn drain_replay_into_socket(
    socket: &mut WebSocket,
    state: &AppState,
    session_id: &str,
    since: u64,
    forward_frames: bool,
    projection: SnapshotProjection,
    folds: &mut ConnectionFolds<'_>,
) -> usize {
    // Offload the rusqlite read to the blocking pool.
    let store = Arc::clone(&state.acp_event_store);
    let session_id_owned = session_id.to_string();
    // Read from seq 0, not from `since`.
    let entries =
        match tokio::task::spawn_blocking(move || store.replay_from(&session_id_owned, 0)).await {
            Ok(rows) => rows,
            Err(e) => {
                // Blocking task panicked or was cancelled.
                warn!(
                    target: "acp.ws",
                    session_id = %session_id,
                    error = %e,
                    "replay drain blocking task failed; sending zero frames"
                );
                Vec::new()
            }
        };
    let mut sent = 0usize;
    let to_forward = fold_connect_history(entries, since, folds, forward_frames);
    let snapshot_seq = folds.last_applied_seq.max(since);
    for (seq, event) in to_forward {
        let frame = AcpBroadcastFrame {
            native_subject: None,
            session_id: session_id.to_string(),
            seq,
            event: Arc::new(event),
            worker_generation: None,
            sidebar_status: None,
        };
        let payload = match serde_json::to_string(&frame) {
            Ok(s) => s,
            Err(e) => {
                warn!(target: "acp.ws", "serialise replay frame: {e}");
                continue;
            }
        };
        if socket.send(Message::Text(payload.into())).await.is_err() {
            break;
        }
        sent += 1;
    }
    // Connect snapshot.
    let _ = send_reduced_state(
        state,
        socket,
        session_id,
        snapshot_seq,
        folds.reduced,
        projection,
        folds.cold,
    )
    .await;
    // Transcript connect snapshot.
    let _ = send_transcript_snapshot(socket, session_id, snapshot_seq, folds.transcript).await;
    sent
}

/// State fields large enough, and static enough, to be worth suppressing when they have not
/// changed since the last frame on this connection.
const COLD_STATE_FIELDS: [&str; 5] = [
    "available_commands",
    "available_modes",
    "config_options",
    // Not static, but big and bursty.
    "recent_diffs",
    "background_agents",
];

/// Fold a session's stored history into the connection's projections and return the entries
/// the client still needs as raw frames.
async fn seed_identity(state: &AppState, session_id: &str) -> (AgentName, Option<String>) {
    let instances = state.instances.read().await;
    instances
        .iter()
        .find(|i| i.id == session_id)
        .map(|i| {
            (
                AgentName(i.agent_name.clone().unwrap_or_else(|| i.tool.clone())),
                i.agent_model.clone(),
            )
        })
        .unwrap_or_else(|| (AgentName(String::new()), None))
}

fn fold_connect_history(
    entries: Vec<(u64, Event)>,
    since: u64,
    folds: &mut ConnectionFolds<'_>,
    forward_frames: bool,
) -> Vec<(u64, Event)> {
    let mut to_forward = Vec::new();
    for (seq, event) in entries {
        folds.last_applied_seq = seq;
        if seq <= since {
            folds.transcript.observe_prior(seq, &event);
        } else {
            folds.transcript.apply_event(seq, &event);
        }
        if seq > since && forward_frames {
            let _ = folds.reduced.apply_event(seq, event.clone());
            to_forward.push((seq, event));
        } else {
            let _ = folds.reduced.apply_event(seq, event);
        }
    }
    to_forward
}

/// The three folds a connection maintains over the event stream.
struct ConnectionFolds<'a> {
    reduced: &'a mut AcpState,
    transcript: &'a mut TranscriptModel,
    cold: &'a mut ColdFieldCache,
    /// Highest seq already folded into `reduced`.
    last_applied_seq: u64,
}

/// Per-connection memory of the cold fields already sent, so an unchanged one can be
/// omitted.
#[derive(Default)]
struct ColdFieldCache {
    hashes: std::collections::HashMap<&'static str, u64>,
    native: Option<crate::acp::state::NativeAvailabilityProjection>,
    snapshot_seq: u64,
    projection: SnapshotProjection,
}

impl ColdFieldCache {
    /// Strip the cold fields whose value this connection already has, and
    /// return their names so the client knows to keep what it holds rather
    /// than read the absence as "now empty".
    fn strip_unchanged(&mut self, state: &mut serde_json::Value) -> Vec<&'static str> {
        use std::hash::{Hash, Hasher};
        let Some(obj) = state.as_object_mut() else {
            return Vec::new();
        };
        let mut unchanged = Vec::new();
        for field in COLD_STATE_FIELDS {
            let Some(value) = obj.get(field) else {
                continue;
            };
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            value.to_string().hash(&mut hasher);
            let digest = hasher.finish();
            if self.hashes.get(field) == Some(&digest) {
                obj.remove(field);
                unchanged.push(field);
            } else {
                self.hashes.insert(field, digest);
            }
        }
        unchanged
    }
}

fn project_control_state(
    reduced: &AcpState,
    projection: SnapshotProjection,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut state = serde_json::to_value(reduced)?;
    if projection == SnapshotProjection::Web {
        if let Some(object) = state.as_object_mut() {
            // The web client rebuilds this from the raw events. `subagents` stays: a
            // cold open replays a bounded tail that can miss a live child's last update.
            object.remove("background_agents");
        }
    }
    Ok(state)
}

/// Serialize and send the reduced control state as a `kind`-tagged `reduced_state` frame.
async fn send_reduced_state(
    owner: &AppState,
    socket: &mut WebSocket,
    session_id: &str,
    seq: u64,
    reduced: &AcpState,
    projection: SnapshotProjection,
    cold: &mut ColdFieldCache,
) -> bool {
    cold.projection = projection;
    send_native_state(owner, socket, session_id, seq, reduced, cold, false).await
}

async fn send_native_state(
    owner: &AppState,
    socket: &mut WebSocket,
    session_id: &str,
    seq: u64,
    reduced: &AcpState,
    cold: &mut ColdFieldCache,
    only_if_changed: bool,
) -> bool {
    let observation = owner
        .session_service
        .native_control_observation(
            session_id,
            reduced.native_availability,
            reduced.native_control_seq,
        )
        .await;
    if observation.is_contended() {
        if cold.native != Some(observation.projection)
            && !send_projected_reduced_state(
                socket,
                session_id,
                seq,
                reduced,
                cold,
                observation.projection,
            )
            .await
        {
            return false;
        }
    } else if only_if_changed && cold.native == Some(observation.projection) {
        return true;
    }
    let native = owner
        .session_service
        .settle_native_control_observation(session_id, observation)
        .await;
    send_projected_reduced_state(socket, session_id, seq, reduced, cold, native).await
}

async fn send_projected_reduced_state(
    socket: &mut WebSocket,
    session_id: &str,
    seq: u64,
    reduced: &AcpState,
    cold: &mut ColdFieldCache,
    native: crate::acp::state::NativeAvailabilityProjection,
) -> bool {
    match reduced_state_payload(session_id, seq, reduced, cold, native) {
        Some(payload) => socket.send(Message::Text(payload.into())).await.is_ok(),
        None => true,
    }
}

/// Build the `kind`-tagged `reduced_state` frame body, or `None` when serialization fails.
fn reduced_state_payload(
    session_id: &str,
    seq: u64,
    reduced: &AcpState,
    cold: &mut ColdFieldCache,
    native: crate::acp::state::NativeAvailabilityProjection,
) -> Option<String> {
    let mut state = match project_control_state(reduced, cold.projection) {
        Ok(v) => v,
        Err(e) => {
            warn!(target: "acp.ws", "serialise reduced_state: {e}");
            return None;
        }
    };
    state["connection_ready"] = serde_json::json!(native.ready);
    state["connection_unavailable"] = serde_json::json!(native.unavailable);
    state["prompt_wake_eligible"] = serde_json::json!(native.prompt_wake_eligible);
    let channel_loss = native
        .unavailable
        .is_some_and(|unavailable| unavailable.source.is_channel_loss());
    if channel_loss || native.control_failure.is_some() {
        for field in ["turn_active", "cancelling", "compacting"] {
            state[field] = serde_json::Value::Bool(false);
        }
    }
    if channel_loss {
        for field in ["pending_approvals", "pending_elicitations"] {
            state[field] = serde_json::json!([]);
        }
        for field in ["in_flight_tool", "thinking", "compacting_tool_call_id"] {
            state[field] = serde_json::Value::Null;
        }
    }
    cold.native = Some(native);
    let seq = seq.max(cold.snapshot_seq).max(reduced.last_seq);
    cold.snapshot_seq = seq;
    let unchanged = cold.strip_unchanged(&mut state);
    let frame = serde_json::json!({
        "kind": "reduced_state",
        "session_id": session_id,
        "seq": seq,
        "state": state,
        "unchanged": unchanged,
    });
    match serde_json::to_string(&frame) {
        Ok(payload) => Some(payload),
        Err(e) => {
            warn!(target: "acp.ws", "serialise reduced_state: {e}");
            None
        }
    }
}

/// Serialize and send the full transcript row list as a `kind`-tagged `transcript_snapshot`
/// frame on connect.
async fn send_transcript_snapshot(
    socket: &mut WebSocket,
    session_id: &str,
    seq: u64,
    transcript: &TranscriptModel,
) -> bool {
    let frame = serde_json::json!({
        "kind": "transcript_snapshot",
        "session_id": session_id,
        "seq": seq,
        "rows": transcript.rows(),
    });
    match serde_json::to_string(&frame) {
        Ok(payload) => socket.send(Message::Text(payload.into())).await.is_ok(),
        Err(e) => {
            warn!(target: "acp.ws", "serialise transcript_snapshot: {e}");
            true
        }
    }
}

/// Serialize and send one incremental transcript row change as a `kind`-tagged
/// `transcript_delta` frame.
async fn send_transcript_delta(
    socket: &mut WebSocket,
    session_id: &str,
    seq: u64,
    delta: &crate::acp::transcript::TranscriptDelta,
) -> bool {
    let frame = serde_json::json!({
        "kind": "transcript_delta",
        "session_id": session_id,
        "seq": seq,
        "delta": delta,
    });
    match serde_json::to_string(&frame) {
        Ok(payload) => socket.send(Message::Text(payload.into())).await.is_ok(),
        Err(e) => {
            warn!(target: "acp.ws", "serialise transcript_delta: {e}");
            true
        }
    }
}

/// Helper used by the worker supervisor (and integration tests) to publish a frame.
pub fn publish(state: &AppState, frame: AcpBroadcastFrame) {
    // Discard the receiver count; broadcast::Sender::send is best-effort
    // and ignores send-with-no-receivers.
    let _ = state.acp_events_tx.send(frame);
}

/// Push-notification trigger for "agent needs your approval." Called by the worker
/// supervisor when it observes an `ApprovalRequested` structured view event.
pub async fn trigger_approval_push(
    state: &AppState,
    session_id: &str,
    approval_title: &str,
    destructive: bool,
    seq: u64,
) {
    let badge = if destructive {
        "DESTRUCTIVE"
    } else {
        "approval"
    };
    let title = format!("{} needs approval", session_id);
    let body = if destructive {
        format!("{badge}: {approval_title}")
    } else {
        approval_title.to_string()
    };
    let tag = approval_tag(session_id);
    send_acp_push(state, session_id, false, |url| AcpNotifyPayload {
        kind: "notify",
        title: title.clone(),
        body: body.clone(),
        url,
        tag: tag.clone(),
        session_id: session_id.to_string(),
        seq,
    })
    .await;
}

/// Retract a previously shown approval notification on every device once the approval is
/// handled.
pub async fn trigger_approval_clear_push(state: &AppState, session_id: &str, seq: u64) {
    let tag = approval_tag(session_id);
    send_acp_push(state, session_id, true, |url| AcpClearPayload {
        kind: "clear",
        title: "Resolved",
        body: "Handled on another device",
        url,
        tag: tag.clone(),
        session_id: session_id.to_string(),
        seq,
    })
    .await;
}

/// Tag shared by the approval show and clear pushes for a session.
fn approval_tag(session_id: &str) -> String {
    format!("acp-approval-{session_id}")
}

/// Tag shared by the question show and clear pushes for a session.
fn question_tag(session_id: &str) -> String {
    format!("acp-question-{session_id}")
}

/// Push-notification trigger for "agent asked you a question." Called by the worker
/// supervisor when it observes an `ElicitationRequested` (`AskUserQuestion`) structured
/// view event.
pub async fn trigger_question_push(state: &AppState, session_id: &str, question: &str, seq: u64) {
    let title = format!("{} has a question", session_id);
    let body = push_body_snippet(question);
    let tag = question_tag(session_id);
    send_acp_push(state, session_id, false, |url| AcpNotifyPayload {
        kind: "notify",
        title: title.clone(),
        body: body.clone(),
        url,
        tag: tag.clone(),
        session_id: session_id.to_string(),
        seq,
    })
    .await;
}

/// Retract a previously shown question notification once the question is answered.
pub async fn trigger_question_clear_push(state: &AppState, session_id: &str, seq: u64) {
    let tag = question_tag(session_id);
    send_acp_push(state, session_id, true, |url| AcpClearPayload {
        kind: "clear",
        title: "Resolved",
        body: "Handled on another device",
        url,
        tag: tag.clone(),
        session_id: session_id.to_string(),
        seq,
    })
    .await;
}

/// Payload for a dedicated ACP attention push (approval / question).
#[derive(Serialize)]
struct AcpNotifyPayload {
    kind: &'static str,
    title: String,
    body: String,
    url: String,
    tag: String,
    session_id: String,
    seq: u64,
}

/// Payload telling the service worker to retract a shown ACP attention notification once
/// the request is handled.
#[derive(Serialize)]
struct AcpClearPayload {
    kind: &'static str,
    title: &'static str,
    body: &'static str,
    url: String,
    tag: String,
    session_id: String,
    seq: u64,
}

/// Question text can be long and lands on a lock screen, so collapse
/// whitespace and cap it before it goes into a push payload.
fn push_body_snippet(s: &str) -> String {
    const MAX: usize = 120;
    let compact = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() > MAX {
        format!("{}…", compact.chars().take(MAX).collect::<String>())
    } else {
        compact
    }
}

/// Shared sender for the dedicated ACP "needs your attention" pushes (approval and
/// question) and their matching clear pushes. A clear shows nothing, so it skips
/// subscriptions whose browser revokes push after silent deliveries (#2491).
async fn send_acp_push<T, F>(state: &AppState, session_id: &str, silent: bool, make_payload: F)
where
    T: Serialize,
    F: Fn(String) -> T,
{
    let Some(push) = state.push.as_ref() else {
        return;
    };
    if !state.push_enabled {
        return;
    }
    let path = format!("/sessions/{session_id}/acp");
    let subs = push.store.snapshot().await;
    if subs.is_empty() {
        return;
    }
    tracing::info!(
        target: "push",
        session = %session_id,
        silent,
        subs = subs.len(),
        "acp push fired"
    );
    let client = match super::push_send::build_client() {
        Ok(c) => c,
        Err(e) => {
            warn!(target: "acp.push", "build_client: {e}");
            return;
        }
    };
    for sub in subs {
        if silent && !super::push::accepts_silent_push(&sub) {
            continue;
        }
        let Some(url) = super::push::build_push_url(&sub, &path) else {
            continue;
        };
        super::push::deliver(push, &client, &sub, &make_payload(url), 60).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn background_launch() -> Event {
        Event::BackgroundAgentLaunched {
            agent_id: "background-1".into(),
            tool_call_id: "launch-1".into(),
            description: "inspect code".into(),
            prompt: "complete instructions".into(),
            model: "test-model".into(),
            output_file: String::new(),
            workflow: None,
            started_at: crate::time::Timestamp::from_unix_secs(0).unwrap(),
        }
    }

    #[test]
    fn web_projection_omits_background_agents_but_keeps_subagents() {
        use crate::acp::state::{SubagentRecord, SubagentState};
        let mut reduced =
            AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        reduced.apply_event(1, background_launch()).unwrap();
        let subagent = Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: "child".into(),
                parent_session_id: "s-1".into(),
                parent_tool_call_id: Some("launch-1".into()),
                title: None,
                description: None,
                state: SubagentState::Running,
                stop_reason: None,
                error: None,
                cancel_capable: true,
                model: None,
                background: false,
                runs: 0,
            },
            at: crate::time::Timestamp::from_unix_secs(0).unwrap(),
        };
        reduced.apply_event(2, subagent).unwrap();
        let full = serde_json::to_value(&reduced).unwrap();
        assert_eq!(
            project_control_state(&reduced, SnapshotProjection::Full).unwrap(),
            full
        );
        let mut expected = full.clone();
        let object = expected.as_object_mut().unwrap();
        assert!(object.remove("background_agents").is_some());
        let mut web = project_control_state(&reduced, SnapshotProjection::Web).unwrap();
        assert_eq!(web, expected);
        let mut cold = ColdFieldCache::default();
        assert!(!cold
            .strip_unchanged(&mut web)
            .contains(&"background_agents"));
        let mut repeated = project_control_state(&reduced, SnapshotProjection::Web).unwrap();
        assert!(!cold
            .strip_unchanged(&mut repeated)
            .contains(&"background_agents"));
        assert!(repeated.get("background_agents").is_none());
        assert_eq!(
            serde_json::to_value(&reduced).unwrap(),
            full,
            "projection mutated authority"
        );
        let native: AcpState = serde_json::from_value(full).unwrap();
        assert!(native.has_active_background_agent());
    }

    #[test]
    fn snapshot_projection_is_explicit_and_preserves_legacy_query_defaults() {
        for (query, projection, frames) in [
            ("", SnapshotProjection::Full, None),
            ("projection=full", SnapshotProjection::Full, None),
            ("projection=web", SnapshotProjection::Web, None),
            (
                "since=42&frames=0&projection=web",
                SnapshotProjection::Web,
                Some(0),
            ),
        ] {
            let uri = format!("http://localhost/s-1?{query}").parse().unwrap();
            let Query(parsed) = Query::<AcpWsQuery>::try_from_uri(&uri).unwrap();
            assert_eq!(parsed.projection, projection);
            assert_eq!(parsed.frames, frames);
            if query.contains("since=") {
                assert_eq!(parsed.since, Some(42));
            }
        }
        let invalid = "http://localhost/s-1?projection=unknown".parse().unwrap();
        assert!(Query::<AcpWsQuery>::try_from_uri(&invalid).is_err());
    }

    /// The connect snapshot is a whole-state frame the clients adopt verbatim, and every
    /// client dials with a non-zero `since` after its first connect (the web seeds
    /// `lastSeq` from the tail before opening the socket; the TUI reconnects from
    /// `last_seq`).
    #[test]
    fn connect_fold_covers_all_history_while_frames_stay_scoped_to_since() {
        let approval = crate::acp::approvals::Approval {
            nonce: crate::acp::approvals::Nonce("n-1".into()),
            tool_call: crate::acp::state::ToolCall {
                prompt: None,
                id: "t-1".into(),
                name: "Edit".into(),
                kind: "edit".into(),
                args_preview: "{}".into(),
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
        };
        let history = vec![
            (
                1,
                Event::AvailableCommandsUpdated {
                    commands: vec![crate::acp::state::AvailableCommand {
                        name: "review".into(),
                        description: "Review".into(),
                        accepts_input: false,
                        input_hint: None,
                    }],
                },
            ),
            (
                2,
                Event::ModesAvailable {
                    current_mode_id: "plan".into(),
                    modes: vec![crate::acp::state::ModeInfo {
                        id: "plan".into(),
                        name: "Plan".into(),
                        description: None,
                    }],
                },
            ),
            (3, Event::ApprovalRequested { approval }),
            (
                4,
                Event::AgentMessageChunk {
                    text: "hello".into(),
                    message_id: None,
                },
            ),
        ];

        // A reconnect: the client already has everything through seq 4.
        let mut reduced =
            AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        let mut transcript = TranscriptModel::new();
        let mut cold = ColdFieldCache::default();
        let mut folds = ConnectionFolds {
            reduced: &mut reduced,
            transcript: &mut transcript,
            cold: &mut cold,
            last_applied_seq: 0,
        };
        let forwarded = fold_connect_history(history.clone(), 4, &mut folds, true);

        assert!(forwarded.is_empty(), "nothing new to forward");
        assert_eq!(folds.last_applied_seq, 4);
        assert!(
            folds.transcript.rows().is_empty(),
            "transcript stays scoped to since; the client holds those rows"
        );
        // The control state is whole-session regardless of the cursor.
        let reduced = &folds.reduced;
        assert_eq!(
            reduced.available_commands.len(),
            1,
            "slash palette survives"
        );
        assert_eq!(reduced.available_modes.len(), 1, "mode picker survives");
        assert_eq!(reduced.current_mode_id.as_deref(), Some("plan"));
        assert_eq!(
            reduced.pending_approvals.len(),
            1,
            "a pending approval must still render after a reconnect"
        );

        // A cold connect gets the same control state plus every row.
        let mut cold_state =
            AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        let mut cold_transcript = TranscriptModel::new();
        let mut cold_cache = ColdFieldCache::default();
        let mut cold_folds = ConnectionFolds {
            reduced: &mut cold_state,
            transcript: &mut cold_transcript,
            cold: &mut cold_cache,
            last_applied_seq: 0,
        };
        let forwarded = fold_connect_history(history, 0, &mut cold_folds, true);
        assert_eq!(forwarded.len(), 4);
        assert!(!cold_folds.transcript.rows().is_empty());
        assert_eq!(cold_folds.reduced.available_commands.len(), 1);
        assert_eq!(cold_folds.reduced.pending_approvals.len(), 1);
    }

    #[test]
    fn retained_notice_keeps_its_dismissal_identity_after_reconnect() {
        let directory = tempfile::tempdir().unwrap();
        let id = "notice-retention";
        let store =
            crate::acp::event_store::EventStore::open(&directory.path().join("events.db"), 2)
                .unwrap();
        store
            .record(
                id,
                1,
                &Event::AvailableCommandsUpdated {
                    commands: Vec::new(),
                },
            )
            .unwrap();
        for seq in 2..=4 {
            store
                .record(
                    id,
                    seq,
                    &Event::AgentMessageChunk {
                        text: "output".into(),
                        message_id: None,
                    },
                )
                .unwrap();
        }
        store
            .record(
                id,
                5,
                &Event::SessionNotice {
                    key: None,
                    severity: "warning".into(),
                    title: "Model fallback".into(),
                    description: None,
                },
            )
            .unwrap();
        let retained = store.replay_from(id, 0);
        assert_eq!(
            retained.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            [1, 4, 5]
        );
        let mut reduced = AcpState::new(AcpSessionId(id.into()), AgentName("claude".into()), None);
        let mut transcript = TranscriptModel::new();
        let mut cold = ColdFieldCache::default();
        let mut folds = ConnectionFolds {
            reduced: &mut reduced,
            transcript: &mut transcript,
            cold: &mut cold,
            last_applied_seq: 0,
        };
        fold_connect_history(retained, 5, &mut folds, true);
        assert_eq!(folds.reduced.session_notices[0].id, "notice-5");
    }

    /// A reconnect between two agent messages still marks the new one, since
    /// the skipped history says which message the client already holds.
    #[test]
    fn reconnect_fold_marks_a_message_that_follows_the_cursor() {
        let chunk = |text: &str, id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        let history = vec![(1, chunk("for #4656.", "m-a")), (2, chunk("", "m-b"))];
        let mut reduced =
            AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        let mut transcript = TranscriptModel::new();
        let mut cold = ColdFieldCache::default();
        let mut folds = ConnectionFolds {
            reduced: &mut reduced,
            transcript: &mut transcript,
            cold: &mut cold,
            last_applied_seq: 0,
        };
        fold_connect_history(history, 1, &mut folds, true);
        let rows = folds.transcript.rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].message_start);
    }

    #[test]
    fn cursor_bootstrap_keeps_prefix_tools_for_stored_and_live_terminals() {
        use crate::acp::state::test_support::{prompt, stopped};
        use crate::acp::state::ToolCall;
        use crate::acp::transcript::{TranscriptDelta, TranscriptRowKind};
        let at = crate::time::Timestamp::now();
        let started = |id: &str| Event::ToolCallStarted {
            tool_call: ToolCall {
                prompt: None,
                id: id.into(),
                name: id.into(),
                kind: "read".into(),
                args_preview: String::new(),
                started_at: at,
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
        };
        let prefix = vec![
            (1, prompt("run")),
            (2, started("finished")),
            (
                3,
                Event::ToolCallCompleted {
                    tool_call_id: "finished".into(),
                    is_error: false,
                    content: "done".into(),
                    output: Vec::new(),
                    completed_at: at,
                    async_subagent: false,
                },
            ),
            (4, started("open")),
            (
                5,
                Event::ToolCallContent {
                    tool_call_id: "open".into(),
                    content: "old".into(),
                },
            ),
            (
                6,
                Event::ToolCallContent {
                    tool_call_id: "open".into(),
                    content: "prefix output".into(),
                },
            ),
        ];
        let suffix = [
            (
                7,
                Event::ToolCallContent {
                    tool_call_id: "open".into(),
                    content: "latest output".into(),
                },
            ),
            (8, stopped("cancelled")),
        ];
        for stored_terminal in [false, true] {
            let mut reduced =
                AcpState::new(AcpSessionId("s".into()), AgentName("claude".into()), None);
            let mut transcript = TranscriptModel::new();
            let mut cold = ColdFieldCache::default();
            let mut folds = ConnectionFolds {
                reduced: &mut reduced,
                transcript: &mut transcript,
                cold: &mut cold,
                last_applied_seq: 0,
            };
            let mut history = prefix.clone();
            if stored_terminal {
                history.extend(suffix.clone());
            }
            let forwarded = fold_connect_history(history, 6, &mut folds, true);
            assert_eq!(
                forwarded.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
                if stored_terminal { vec![7, 8] } else { vec![] }
            );
            if !stored_terminal {
                assert!(
                    folds.transcript.rows().is_empty(),
                    "connect snapshot omits prefix rows"
                );
                let deltas: Vec<_> = suffix
                    .iter()
                    .flat_map(|(seq, event)| folds.transcript.apply_event(*seq, event))
                    .collect();
                assert!(matches!(deltas.as_slice(), [TranscriptDelta::Append(row)]
                    if row.kind == TranscriptRowKind::ToolStopped));
            }
            let rows = folds.transcript.rows();
            assert_eq!(rows.len(), 1, "only the post-cursor terminal is rendered");
            assert_eq!(rows[0].kind, TranscriptRowKind::ToolStopped);
            assert_eq!(rows[0].tool_call_id.as_deref(), Some("open"));
            assert_eq!(rows[0].group_id, "tool-open");
            assert_eq!(rows[0].text, "latest output");
            let ended_at = rows[0].at;
            for (seq, event) in &suffix {
                assert!(
                    folds.transcript.apply_event(*seq, event).is_empty(),
                    "overlapping replay"
                );
            }
            assert!(folds
                .transcript
                .apply_event(9, &stopped("prompt_complete"))
                .is_empty());
            assert_eq!(
                folds.transcript.rows()[0].at,
                ended_at,
                "terminal timestamp stays fixed"
            );
        }
    }

    /// Prompt dispatch (Tier 3) reads the daemon's own control state through
    /// `fold_control_state`, so the whole decision is only as good as this fold.
    #[tokio::test]
    async fn fold_control_state_tracks_the_turn_flags_dispatch_reads() {
        let mut inst = crate::session::Instance::new("t", "/tmp/aoe-fold-control");
        inst.id = "s-fold".to_string();
        inst.agent_name = Some("claude".to_string());
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

        // Publish through the real choke point rather than writing straight to the store.
        use crate::acp::supervisor::BroadcastSink;
        let sink = crate::acp::supervisor::ChannelSink::new(
            state.acp_events_tx.clone(),
            Arc::clone(&state.acp_event_store),
            Arc::clone(&state.acp_control_cache),
        );
        let record = |seq: u64, event: Event| {
            assert!(
                sink.publish_persisted("s-fold", seq, &event),
                "publish must reach the event store"
            );
        };
        // A live steerable turn.
        record(
            1,
            Event::PromptCapabilities {
                image: false,
                audio: false,
                embedded_context: false,
                load_session: None,
                steering: true,
            },
        );
        record(
            2,
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: "go".into(),
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
        );
        let folded = state.session_service.fold_control_state("s-fold").await;
        assert!(folded.turn_active, "the prompt opened a turn");
        assert!(folded.steering, "capabilities survive the fold");
        assert!(!folded.cancelling);
        assert_eq!(
            crate::acp::dispatch::decide(
                &folded,
                crate::acp::dispatch::WorkerLiveness {
                    running: true,
                    idle_dormant: false,
                    rate_limit_parked: false,
                },
            ),
            crate::acp::dispatch::PromptDispatch::Steered
        );

        // A pending cancel flips the same live turn to "park", which is the
        // gate that keeps Stop-then-type from restarting the runner (#1727).
        record(
            3,
            Event::CancelRequested {
                escalates_at: crate::time::Timestamp::now(),
            },
        );
        let folded = state.session_service.fold_control_state("s-fold").await;
        assert!(folded.cancelling);
        assert_eq!(
            crate::acp::dispatch::decide(
                &folded,
                crate::acp::dispatch::WorkerLiveness {
                    running: true,
                    idle_dormant: false,
                    rate_limit_parked: false,
                },
            ),
            crate::acp::dispatch::PromptDispatch::Queued {
                reason: crate::acp::dispatch::QueueReason::Cancelling,
            }
        );

        // Turn end reopens the send path.
        record(
            4,
            Event::Stopped {
                reason: "cancelled".into(),
            },
        );
        let folded = state.session_service.fold_control_state("s-fold").await;
        assert!(!folded.turn_active, "Stopped closed the turn");
        assert!(!folded.cancelling, "and cleared the pending cancel");
        assert_eq!(
            crate::acp::dispatch::decide(
                &folded,
                crate::acp::dispatch::WorkerLiveness {
                    running: true,
                    idle_dormant: false,
                    rate_limit_parked: false,
                },
            ),
            crate::acp::dispatch::PromptDispatch::Sent
        );

        // An unknown session folds to a default (idle) state rather than
        // erroring, so a prompt for a session the daemon has not seen is not
        // parked forever on a phantom turn.
        let unknown = state.session_service.fold_control_state("s-missing").await;
        assert!(!unknown.turn_active);
    }

    /// Replay overlaps live broadcast; duplicates would leave unresolvable approvals.
    type TestSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn connect_test_socket(
        state: Arc<AppState>,
    ) -> (TestSocket, tokio::task::JoinHandle<()>) {
        connect_test_socket_since(state, 0).await
    }

    async fn connect_test_socket_since(
        state: Arc<AppState>,
        since: u64,
    ) -> (TestSocket, tokio::task::JoinHandle<()>) {
        connect_test_socket_query(state, &format!("frames=0&since={since}")).await
    }

    async fn connect_test_socket_query(
        state: Arc<AppState>,
        query: &str,
    ) -> (TestSocket, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new()
            .route("/{id}", axum::routing::get(acp_ws))
            .with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/s-1?{query}"))
            .await
            .unwrap();
        (socket, server)
    }

    async fn receive_kind(socket: &mut TestSocket, kind: &str) -> serde_json::Value {
        use futures_util::StreamExt;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let message = socket.next().await.expect("socket remains open").unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["kind"] == kind || value["event"].get(kind).is_some() {
                        return value;
                    }
                }
            }
        })
        .await
        .expect("expected websocket frame")
    }

    async fn next_text_frame(socket: &mut TestSocket) -> serde_json::Value {
        use futures_util::StreamExt;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let message = socket.next().await.expect("socket remains open").unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    return serde_json::from_str(&text).unwrap();
                }
            }
        })
        .await
        .expect("expected websocket frame")
    }

    #[tokio::test]
    async fn web_projection_survives_reconnect_without_losing_raw_details() {
        use crate::acp::state::{BackgroundAgentStatus, BackgroundAgentTool};

        let _home = crate::session::test_support::isolate_app_dir();
        for (projection, omitted) in [
            ("", false),
            ("&projection=full", false),
            ("&projection=web", true),
        ] {
            let state = crate::server::test_support::build_test_app_state(Vec::new());
            state
                .acp_event_store
                .record("s-1", 1, &background_launch())
                .unwrap();
            let (mut socket, server) =
                connect_test_socket_query(state.clone(), &format!("since=0{projection}")).await;
            let launch = receive_kind(&mut socket, "BackgroundAgentLaunched").await;
            assert_eq!(
                launch["event"]["BackgroundAgentLaunched"]["prompt"],
                "complete instructions"
            );
            let initial = receive_kind(&mut socket, "reduced_state").await;
            assert_eq!(initial["state"].get("background_agents").is_none(), omitted);
            assert!(initial["unchanged"].as_array().unwrap().is_empty());
            receive_kind(&mut socket, "transcript_snapshot").await;

            let tools = vec![BackgroundAgentTool {
                id: None,
                name: "Read".into(),
                title: Some("complete/file/path".into()),
                ok: Some(true),
                started_at: None,
                ended_at: None,
            }];
            for (seq, kind, event) in [
                (
                    2,
                    "BackgroundAgentProgress",
                    Event::BackgroundAgentProgress {
                        agent_id: "background-1".into(),
                        status: BackgroundAgentStatus::Running,
                        tool_count: 1,
                        tools: tools.clone(),
                        last_tool: Some("Read".into()),
                        last_text: Some("latest preview".into()),
                        at: crate::time::Timestamp::from_unix_secs(1).unwrap(),
                    },
                ),
                (
                    3,
                    "BackgroundAgentCompleted",
                    Event::BackgroundAgentCompleted {
                        agent_id: "background-1".into(),
                        status: BackgroundAgentStatus::Completed,
                        tools,
                        result: Some("complete result".into()),
                        warning: None,
                        ended_at: crate::time::Timestamp::from_unix_secs(2).unwrap(),
                    },
                ),
            ] {
                let expected = serde_json::to_value(&event).unwrap();
                state.acp_event_store.record("s-1", seq, &event).unwrap();
                publish(
                    &state,
                    AcpBroadcastFrame {
                        session_id: "s-1".into(),
                        seq,
                        event: Arc::new(event),
                        native_subject: None,
                        worker_generation: None,
                        sidebar_status: None,
                    },
                );
                let raw = receive_kind(&mut socket, kind).await;
                assert_eq!(raw["event"], expected);
                let updated = receive_kind(&mut socket, "reduced_state").await;
                assert_eq!(updated["state"].get("background_agents").is_none(), omitted);
                assert!(!updated["unchanged"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("background_agents")));
            }

            drop(socket);
            let (mut socket, reconnected_server) =
                connect_test_socket_query(state.clone(), &format!("since=3{projection}")).await;
            let reconnected = receive_kind(&mut socket, "reduced_state").await;
            assert_eq!(
                reconnected["state"].get("background_agents").is_none(),
                omitted
            );
            if !omitted {
                assert_eq!(
                    reconnected["state"]["background_agents"][0]["result"],
                    "complete result"
                );
            }
            assert!(reconnected["unchanged"].as_array().unwrap().is_empty());
            state.shutdown.cancel();
            drop(socket);
            for server in [server, reconnected_server] {
                server.abort();
                let _ = server.await;
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn contended_native_observation_requalifies_at_the_same_frontier_without_holding_guards()
    {
        #[derive(Clone, Copy, Debug)]
        enum Change {
            None,
            Loss,
            Producer,
            Incarnation,
            Profile,
        }
        for (lifecycle_contention, change) in [
            (false, Change::None),
            (true, Change::None),
            (false, Change::Loss),
            (true, Change::Loss),
            (false, Change::Producer),
            (true, Change::Incarnation),
            (true, Change::Profile),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = crate::session::Instance::new("held native turn", "/tmp");
            row.id = "s-1".into();
            row.view = crate::session::View::Structured;
            row.source_profile = "default".into();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            state.acp_supervisor.test_insert_worker("s-1").await;
            let storage = Arc::new(crate::session::Storage::open_reference("default").unwrap());
            let scope = crate::acp::state::NativeObservationScope::capture(&row, &storage).unwrap();
            state
                .acp_supervisor
                .current_lease("s-1")
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: storage.clone(),
                    generation: row.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                    native_scope: Some(scope.clone()),
                }));
            state.acp_supervisor.test_observe_native_ready("s-1").await;
            state
                .acp_event_store
                .record(
                    "s-1",
                    1,
                    &crate::acp::state::test_support::prompt("held until explicitly cancelled"),
                )
                .unwrap();
            let original = state
                .acp_supervisor
                .current_native_availability("s-1")
                .await
                .unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let held_lifecycle = original.lifecycle.clone();
            let held_scope = scope.clone();
            let blocker = tokio::task::spawn_blocking(move || {
                if lifecycle_contention {
                    let _held = held_lifecycle.lock().unwrap();
                    entered_tx.send(()).unwrap();
                    let _ = released.recv_timeout(std::time::Duration::from_secs(10));
                } else {
                    let _held = held_scope.fence.lock_observation().unwrap();
                    entered_tx.send(()).unwrap();
                    let _ = released.recv_timeout(std::time::Duration::from_secs(10));
                }
            });
            entered.await.unwrap();
            let (mut socket, server) = connect_test_socket(state.clone()).await;
            let unknown = receive_kind(&mut socket, "reduced_state").await;
            assert_eq!(unknown["seq"], 1);
            assert_eq!(
                unknown["state"]["connection_ready"], false,
                "{lifecycle_contention}/{change:?}"
            );
            assert!(unknown["state"]["connection_unavailable"].is_null());
            assert_eq!(unknown["state"]["prompt_wake_eligible"], false);
            assert!(
                state.instances.try_write().is_ok(),
                "instances must be free while observation waits"
            );
            assert!(
                state.publication.try_write().is_ok(),
                "publication must be free while observation waits"
            );
            assert!(state
                .session_service
                .try_prompt_submission("s-1")
                .await
                .is_some());
            tokio::time::timeout(
                Duration::from_secs(2),
                state.acp_supervisor.current_native_availability("s-1"),
            )
            .await
            .expect("worker map must be free while waiting")
            .unwrap();
            let cache = state.session_service.acp_control_cache.clone();
            tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking(move || cache.native_metadata("s-1")),
            )
            .await
            .expect("cache slot must be free while waiting")
            .unwrap();
            if lifecycle_contention {
                assert!(
                    scope
                        .fence
                        .try_lock_observation_matching(|_| true)
                        .unwrap()
                        .is_some(),
                    "lifecycle contention must not retain the native fence"
                );
            } else {
                assert!(
                    original.lifecycle.try_lock().is_ok(),
                    "native contention must not retain lifecycle"
                );
            }
            match change {
                Change::None => {}
                Change::Loss => original.client.test_observe_native_loss(),
                Change::Producer => {
                    state.acp_supervisor.test_respawn_worker("s-1").await;
                }
                Change::Incarnation => {
                    let new_created = row.created_at + crate::time::Duration::seconds(1);
                    let disk = storage.clone();
                    tokio::task::spawn_blocking(move || {
                        disk.update(|rows, _| {
                            rows.iter_mut()
                                .find(|row| row.id == "s-1")
                                .unwrap()
                                .created_at = new_created;
                            Ok(())
                        })
                    })
                    .await
                    .unwrap()
                    .unwrap();
                    state.instances.write().await[0].created_at = new_created;
                }
                Change::Profile => {
                    let mut moved = row.clone();
                    moved.source_profile = "superseded-profile".into();
                    let disk = storage.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::session::Storage::new_unwatched("superseded-profile")
                            .unwrap()
                            .update(|rows, _| {
                                rows.push(moved);
                                Ok(())
                            })
                            .unwrap();
                        disk.update(|rows, _| {
                            rows.retain(|row| row.id != "s-1");
                            Ok(())
                        })
                        .unwrap();
                    })
                    .await
                    .unwrap();
                    state.instances.write().await[0].source_profile = "superseded-profile".into();
                }
            }
            release.send(()).unwrap();
            blocker.await.unwrap();
            let settled = receive_kind(&mut socket, "reduced_state").await;
            assert_eq!(
                settled["seq"], 1,
                "qualification does not require another ACP event"
            );
            assert_eq!(state.acp_event_store.highest_seq("s-1"), 1);
            assert_eq!(settled["state"]["prompt_wake_eligible"], false);
            match change {
                Change::None => {
                    assert_eq!(settled["state"]["connection_ready"], true);
                }
                Change::Loss => {
                    assert_eq!(settled["state"]["connection_ready"], false);
                    assert!(!settled["state"]["connection_unavailable"].is_null());
                }
                Change::Producer | Change::Incarnation | Change::Profile => {
                    assert_eq!(settled["state"]["connection_ready"], false);
                    assert!(settled["state"]["connection_unavailable"].is_null());
                }
            }
            state.shutdown.cancel();
            drop(socket);
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn physical_owner_replacement_during_native_wait_cannot_restore_old_ready() {
        use crate::acp::supervisor::test_support::HeldAttachRunner;
        use crate::process::worker_registry;
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::TempDir::new().unwrap();
        let mut row = crate::session::Instance::new(
            "owned native observation",
            project.path().to_str().unwrap(),
        );
        row.id = "s-1".into();
        row.view = crate::session::View::Structured;
        row.source_profile = "default".into();
        row.acp_session_id = Some("same-native".into());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut original_runner = HeldAttachRunner::ready(
            "s-1",
            project.path(),
            17,
            Some("default"),
            Some("same-native"),
        )
        .await;
        let mut events = state.acp_events_tx.subscribe();
        state
            .acp_supervisor
            .attach("s-1".into(), project.path().into(), Vec::new(), false, None)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame = events.recv().await.unwrap();
                if matches!(frame.event.as_ref(), Event::AcpSessionAssigned { .. }) {
                    break;
                }
                assert!(!matches!(
                    frame.event.as_ref(),
                    Event::AgentStartupError { .. }
                ));
            }
        })
        .await
        .expect("authenticated current runner establishes its native session");
        assert_eq!(original_runner.resumed_session().await, "same-native");
        let current = state
            .acp_supervisor
            .current_native_availability("s-1")
            .await
            .unwrap();
        assert_eq!(current.owner, Some(original_runner.identity));
        assert!(current.owner.unwrap().birth_fingerprint.is_some());
        assert!(
            state
                .session_service
                .native_control_projection("s-1", None, 0)
                .await
                .ready
        );
        let frontier = state.acp_event_store.highest_seq("s-1");
        let scope = current.lease.admission().unwrap().native_scope.unwrap();
        let held_scope = scope.clone();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let _held = held_scope.fence.lock_observation().unwrap();
            entered_tx.send(()).unwrap();
            let _ = released.recv_timeout(std::time::Duration::from_secs(10));
        });
        entered.await.unwrap();
        let (mut socket, server) = connect_test_socket(state.clone()).await;
        let unknown = receive_kind(&mut socket, "reduced_state").await;
        assert_eq!(unknown["seq"], frontier);
        assert_eq!(unknown["state"]["connection_ready"], false);
        // A genuinely different child now owns the published control route.
        // Keep native generation, row selection and the old local lease fixed.
        let replacement = HeldAttachRunner::ready(
            "s-1",
            project.path(),
            17,
            Some("default"),
            Some("same-native"),
        )
        .await;
        assert_ne!(replacement.identity, original_runner.identity);
        assert_eq!(
            replacement.identity.generation,
            original_runner.identity.generation
        );
        assert!(worker_registry::is_record_live(&original_runner.record));
        assert!(worker_registry::is_record_live(&replacement.record));
        release.send(()).unwrap();
        blocker.await.unwrap();
        let invalidated = receive_kind(&mut socket, "reduced_state").await;
        assert_eq!(invalidated["seq"], frontier);
        assert_eq!(invalidated["state"]["connection_ready"], false);
        assert_eq!(invalidated["state"]["prompt_wake_eligible"], false);
        assert_eq!(state.acp_event_store.highest_seq("s-1"), frontier);
        assert!(state.acp_supervisor.current_lease("s-1") == Some(current.lease.clone()));
        assert!(
            worker_registry::is_record_live(&original_runner.record),
            "projection must not retire either actor"
        );
        assert!(worker_registry::is_record_live(&replacement.record));
        state.acp_supervisor.test_remove_worker("s-1").await;
        current.client.shutdown().await.unwrap();
        state.shutdown.cancel();
        drop(socket);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn current_loss_refreshes_the_same_frontier_and_retires_impossible_controls() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let mut row = crate::session::Instance::new("current native", "/tmp/current-native");
        row.id = "s-1".into();
        row.view = crate::session::View::Structured;
        row.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.test_insert_worker("s-1").await;
        let storage = Arc::new(crate::session::Storage::open_reference("default").unwrap());
        let scope = crate::acp::state::NativeObservationScope::capture(&row, &storage).unwrap();
        state
            .acp_supervisor
            .current_lease("s-1")
            .unwrap()
            .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                store: storage,
                generation: row.lifecycle_generation,
                namespace: Some(state.profile_namespace.clone()),
                native_scope: Some(scope),
            }));
        state.acp_supervisor.test_observe_native_ready("s-1").await;
        let approval = crate::acp::permissions::build_approval(
            crate::acp::state::ToolCall {
                prompt: None,
                id: "pending".into(),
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
        let events = [
            crate::acp::state::test_support::prompt("original"),
            Event::ApprovalRequested { approval },
            Event::ElicitationRequested {
                elicitation: crate::acp::elicitations::Elicitation {
                    nonce: crate::acp::approvals::Nonce("question".into()),
                    message: "Pick".into(),
                    title: None,
                    description: None,
                    tool_call_id: None,
                    questions: Vec::new(),
                    requested_at: crate::time::Timestamp::now(),
                    resolved: None,
                },
            },
            Event::PromptRuntimeError {
                message: "retained request diagnostic".into(),
                evidence: None,
                native_subject: None,
            },
            Event::Stopped {
                reason: "prompt_failed".into(),
            },
        ];
        for (index, event) in events.iter().enumerate() {
            state
                .acp_event_store
                .record("s-1", index as u64 + 1, event)
                .unwrap();
        }
        let (mut socket, server) = connect_test_socket(state.clone()).await;
        let initial = receive_kind(&mut socket, "reduced_state").await;
        assert_eq!(initial["seq"], 5);
        assert_eq!(
            initial["state"]["connection_ready"], true,
            "current Available needs no historical ready event and survives an ordinary error"
        );
        assert_eq!(
            initial["state"]["pending_approvals"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            initial["state"]["pending_elicitations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        receive_kind(&mut socket, "transcript_snapshot").await;
        let current = state
            .acp_supervisor
            .current_native_availability("s-1")
            .await
            .unwrap();
        current.client.test_observe_native_loss();
        state.runtime.publish(&state).await.unwrap();
        let lost = receive_kind(&mut socket, "reduced_state").await;
        assert_eq!(
            lost["seq"], initial["seq"],
            "health refresh does not fabricate a durable event"
        );
        assert_eq!(lost["state"]["connection_ready"], false);
        assert_eq!(
            lost["state"]["connection_unavailable"]["cause"],
            "stdout_eof"
        );
        assert_eq!(lost["state"]["pending_approvals"], serde_json::json!([]));
        assert_eq!(lost["state"]["pending_elicitations"], serde_json::json!([]));
        assert_eq!(lost["state"]["turn_active"], false);
        assert_eq!(
            state.acp_event_store.replay_from("s-1", 0).len(),
            events.len(),
            "retiring actionable metadata synthesizes no human decisions"
        );
        state.shutdown.cancel();
        server.abort();
    }

    #[tokio::test]
    async fn refused_management_preserves_retained_work_but_neither_refusal_nor_eof_admits_input() {
        use crate::acp::state::{AcpConnectionSource, ToolCall};
        use crate::process::worker_registry;
        use axum::response::IntoResponse;
        for management_refusal in [true, false] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let mut row =
                crate::session::Instance::new("retained native work", "/tmp/retained-work");
            row.id = "s-1".into();
            row.view = crate::session::View::Structured;
            row.source_profile = "default".into();
            row.acp_session_id = Some("retained".into());
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let commands = if management_refusal {
                // A genuinely live retained owner with unknown protocol, not a
                // fabricated SDK/native EOF or an unattested replacement.
                let record = worker_registry::WorkerRecord::new(
                    row.id.clone(),
                    std::process::id(),
                    worker_registry::socket_path_for(&row.id).unwrap(),
                    "fixture".into(),
                    "claude".into(),
                    "/tmp/retained-work".into(),
                    None,
                    Vec::new(),
                    Vec::new(),
                    Some("retained".into()),
                    Some("default".into()),
                )
                .with_generation(17);
                assert!(record.runner_identity.is_some());
                worker_registry::save(&record).unwrap();
                None
            } else {
                let commands = state
                    .acp_supervisor
                    .test_insert_worker_cmd_recording("s-1")
                    .await;
                let storage = Arc::new(crate::session::Storage::open_reference("default").unwrap());
                let scope =
                    crate::acp::state::NativeObservationScope::capture(&row, &storage).unwrap();
                state
                    .acp_supervisor
                    .current_lease("s-1")
                    .unwrap()
                    .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                        store: storage,
                        generation: row.lifecycle_generation,
                        namespace: Some(state.profile_namespace.clone()),
                        native_scope: Some(scope),
                    }));
                state.acp_supervisor.test_observe_native_ready("s-1").await;
                state
                    .acp_supervisor
                    .current_native_availability("s-1")
                    .await
                    .unwrap()
                    .client
                    .test_observe_native_loss();
                Some(commands)
            };
            let tool = ToolCall {
                prompt: None,
                id: "active-tool".into(),
                name: "shell".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            };
            let events = [
                crate::acp::state::test_support::prompt("original retained work"),
                Event::ToolCallStarted {
                    tool_call: tool.clone(),
                },
                Event::ThinkingStarted,
                Event::ConversationCompactionStarted,
                Event::CancelRequested {
                    escalates_at: crate::time::Timestamp::now(),
                },
                Event::ApprovalRequested {
                    approval: crate::acp::permissions::build_approval(tool, Vec::new()),
                },
                Event::ElicitationRequested {
                    elicitation: crate::acp::elicitations::Elicitation {
                        nonce: crate::acp::approvals::Nonce("pending".into()),
                        message: "Pick".into(),
                        title: None,
                        description: None,
                        tool_call_id: None,
                        questions: Vec::new(),
                        requested_at: crate::time::Timestamp::now(),
                        resolved: None,
                    },
                },
            ];
            for (index, event) in events.iter().enumerate() {
                state
                    .acp_event_store
                    .record("s-1", index as u64 + 1, event)
                    .unwrap();
            }
            let (mut socket, server) = connect_test_socket(state.clone()).await;
            let snapshot = receive_kind(&mut socket, "reduced_state").await;
            receive_kind(&mut socket, "transcript_snapshot").await;
            let projected = &snapshot["state"];
            assert_eq!(projected["connection_ready"], false);
            assert_eq!(projected["prompt_wake_eligible"], false);
            assert_eq!(projected["turn_active"], management_refusal);
            assert_eq!(projected["cancelling"], management_refusal);
            assert_eq!(projected["compacting"], management_refusal);
            assert_eq!(projected["in_flight_tool"].is_object(), management_refusal);
            assert_eq!(projected["thinking"].is_object(), management_refusal);
            assert_eq!(
                projected["pending_approvals"].as_array().unwrap().len(),
                usize::from(management_refusal)
            );
            assert_eq!(
                projected["pending_elicitations"].as_array().unwrap().len(),
                usize::from(management_refusal)
            );
            let expected_source = if management_refusal {
                AcpConnectionSource::RunnerRecord
            } else {
                AcpConnectionSource::Native
            };
            assert_eq!(
                projected["connection_unavailable"]["source"],
                serde_json::to_value(expected_source).unwrap()
            );

            // Exercise actual prompt admission, not merely copied wire fields:
            // both projections prohibit new delivery/wake/queue/budget effects.
            let before = state.acp_event_store.highest_seq("s-1");
            let budget = state.acp_event_store.rate_limit_redelivery_streak("s-1");
            let response = crate::server::api::acp_prompt(
                axum::extract::State(state.clone()),
                axum::extract::Path("s-1".into()),
                axum::http::HeaderMap::new(),
                Ok(axum::Json(
                    serde_json::from_value(serde_json::json!({
                        "text":"must not be delivered", "prompt_id":"blocked",
                    }))
                    .unwrap(),
                )),
            )
            .await
            .into_response();
            assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
            assert_eq!(state.acp_event_store.highest_seq("s-1"), before);
            assert_eq!(
                state.acp_event_store.rate_limit_redelivery_streak("s-1"),
                budget
            );
            assert!(state.instances.read().await[0].queued_prompts.is_empty());
            assert!(
                state.acp_event_store.has_in_flight_turn("s-1"),
                "projection must not fabricate a terminal or permission decision in history"
            );
            if let Some(commands) = commands {
                assert!(commands.lock().unwrap().is_empty());
            } else {
                assert_eq!(
                    state.acp_supervisor.worker_state("s-1").await,
                    crate::daemon::AcpWorkerState::Absent
                );
                let record = worker_registry::load("s-1").unwrap().unwrap();
                assert_eq!(record.pid, std::process::id());
                assert_eq!(record.generation, 17);
                assert_eq!(record.stored_acp_session_id.as_deref(), Some("retained"));
            }
            state.shutdown.cancel();
            server.abort();
        }
    }

    #[tokio::test]
    async fn control_fold_skips_events_the_drain_already_applied() {
        let _home = crate::session::test_support::isolate_app_dir();
        let approval = |nonce: &str| crate::acp::approvals::Approval {
            nonce: crate::acp::approvals::Nonce(nonce.into()),
            tool_call: crate::acp::state::ToolCall {
                prompt: None,
                id: "t-1".into(),
                name: "Edit".into(),
                kind: "edit".into(),
                args_preview: "{}".into(),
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
        };
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let event = Event::ApprovalRequested {
            approval: approval("n-1"),
        };
        state.acp_event_store.record("s-1", 7, &event).unwrap();
        let (mut socket, server) = connect_test_socket(state.clone()).await;
        let initial = receive_kind(&mut socket, "reduced_state").await;
        assert_eq!(
            initial["state"]["pending_approvals"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        receive_kind(&mut socket, "transcript_snapshot").await;
        publish(
            &state,
            AcpBroadcastFrame {
                native_subject: None,
                session_id: "s-1".into(),
                seq: 7,
                event: Arc::new(event),
                worker_generation: None,
                sidebar_status: None,
            },
        );
        let repeated = receive_kind(&mut socket, "reduced_state").await;
        assert_eq!(repeated["seq"], 7);
        assert_eq!(
            repeated["state"]["pending_approvals"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        state.shutdown.cancel();
        drop(socket);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn chunks_send_no_reduced_state_but_control_events_do() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let (mut socket, server) = connect_test_socket(state.clone()).await;
        receive_kind(&mut socket, "reduced_state").await;
        receive_kind(&mut socket, "transcript_snapshot").await;
        for (seq, event) in [
            (
                1,
                Event::AgentMessageChunk {
                    text: "hi".into(),
                    message_id: None,
                },
            ),
            (2, Event::ThinkingStarted),
        ] {
            publish(
                &state,
                AcpBroadcastFrame {
                    session_id: "s-1".into(),
                    seq,
                    event: Arc::new(event),
                    worker_generation: None,
                    sidebar_status: None,
                    native_subject: None,
                },
            );
            let frame = next_text_frame(&mut socket).await;
            let expected = if seq == 1 {
                "transcript_delta"
            } else {
                "reduced_state"
            };
            assert_eq!(frame["kind"], expected, "frame after seq {seq}");
            assert_eq!(frame["seq"], seq);
        }
        state.shutdown.cancel();
        drop(socket);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn lagged_broadcast_reports_gap_and_rebuilds_control_state() {
        let _home = crate::session::test_support::isolate_app_dir();
        for query in ["frames=0", "frames=0&projection=web"] {
            let state = crate::server::test_support::build_test_app_state(Vec::new());
            state
                .acp_event_store
                .record("s-1", 1, &Event::ThinkingStarted)
                .unwrap();
            let (mut socket, server) = connect_test_socket_query(state.clone(), query).await;
            let initial = receive_kind(&mut socket, "reduced_state").await;
            assert_eq!(initial["state"]["turn_active"], true);
            receive_kind(&mut socket, "transcript_snapshot").await;
            // No await in this burst: the current-thread receiver cannot drain its eight slots.
            for seq in 2..=17 {
                let event = if seq == 2 {
                    Event::Stopped {
                        reason: "done".into(),
                    }
                } else {
                    Event::ThinkingEnded
                };
                state.acp_event_store.record("s-1", seq, &event).unwrap();
                publish(
                    &state,
                    AcpBroadcastFrame {
                        native_subject: None,
                        session_id: "s-1".into(),
                        seq,
                        event: Arc::new(event),
                        worker_generation: None,
                        sidebar_status: None,
                    },
                );
            }
            let gap = receive_kind(&mut socket, "lagged").await;
            assert_eq!(gap["skipped"], 8);
            let rebuilt = receive_kind(&mut socket, "reduced_state").await;
            assert_eq!(rebuilt["seq"], 17);
            assert_eq!(
                rebuilt["state"]["turn_active"], false,
                "missed Stop must be recovered from durable history"
            );
            if query.contains("projection=web") {
                assert!(initial["state"].get("background_agents").is_none());
                assert!(rebuilt["state"].get("background_agents").is_none());
                assert!(!rebuilt["unchanged"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("background_agents")));
            }
            state.shutdown.cancel();
            drop(socket);
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn lagged_broadcast_repairs_prefix_tool_lifecycle_without_replaying_starts_or_terminals()
    {
        use crate::acp::state::ToolCall;
        use futures_util::StreamExt;

        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let at = crate::time::Timestamp::now();
        for (seq, id) in [(1, "missed"), (2, "queued")] {
            let event = Event::ToolCallStarted {
                tool_call: ToolCall {
                    prompt: None,
                    id: id.into(),
                    name: id.into(),
                    kind: "read".into(),
                    args_preview: String::new(),
                    started_at: at,
                    parent_tool_call_id: None,
                    memory_recall: None,
                    diffs: Vec::new(),
                },
            };
            state.acp_event_store.record("s-1", seq, &event).unwrap();
        }
        let (mut socket, server) = connect_test_socket_since(state.clone(), 2).await;
        receive_kind(&mut socket, "reduced_state").await;
        let initial = receive_kind(&mut socket, "transcript_snapshot").await;
        assert!(initial["rows"].as_array().unwrap().is_empty());

        // No await: both completions enter durable history before the receiver handles lag.
        // The first completion is dropped; the second remains queued for delivery.
        for seq in 3..=18 {
            let event = if seq == 3 || seq == 18 {
                Event::ToolCallCompleted {
                    tool_call_id: if seq == 3 { "missed" } else { "queued" }.into(),
                    is_error: false,
                    content: "finished".into(),
                    output: Vec::new(),
                    completed_at: at,
                    async_subagent: false,
                }
            } else {
                Event::ThinkingEnded
            };
            state.acp_event_store.record("s-1", seq, &event).unwrap();
            publish(
                &state,
                AcpBroadcastFrame {
                    session_id: "s-1".into(),
                    seq,
                    event: Arc::new(event),
                    worker_generation: None,
                    native_subject: None,
                    sidebar_status: None,
                },
            );
        }
        let gap = receive_kind(&mut socket, "lagged").await;
        assert_eq!(gap["skipped"], 8);
        let rebuilt = receive_kind(&mut socket, "transcript_snapshot").await;
        assert_eq!(rebuilt["seq"], 18);
        let rows = rebuilt["rows"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            2,
            "historical starts must stay behind the cursor"
        );
        for (row, id) in rows.iter().zip(["missed", "queued"]) {
            assert_eq!(row["tool_call_id"], id);
            assert_eq!(row["kind"], "tool_complete");
            assert_eq!(row["text"], "finished");
        }

        for (seq, event) in [
            (
                19,
                Event::Stopped {
                    reason: "cancelled".into(),
                },
            ),
            (20, Event::ThinkingEnded),
        ] {
            state.acp_event_store.record("s-1", seq, &event).unwrap();
            publish(
                &state,
                AcpBroadcastFrame {
                    session_id: "s-1".into(),
                    seq,
                    event: Arc::new(event),
                    worker_generation: None,
                    native_subject: None,
                    sidebar_status: None,
                },
            );
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let message = socket.next().await.expect("socket remains open").unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_ne!(
                        frame["kind"], "transcript_delta",
                        "queued completion must not duplicate; Stop must not stop completed tools"
                    );
                    if frame["kind"] == "reduced_state" && frame["seq"] == 20 {
                        break;
                    }
                }
            }
        })
        .await
        .expect("stop and queued broadcasts drain");
        state.shutdown.cancel();
        drop(socket);
        server.abort();
        let _ = server.await;
    }

    /// The clear path reuses the tag helpers, so a drift here would silently fail to
    /// close the matching notification (#2491). Both payloads carry `kind` and `seq`,
    /// and a clear keeps title/body so a not-yet-updated service worker degrades to a
    /// benign notification rather than a blank one.
    #[test]
    fn attention_payloads_are_session_scoped_and_kind_distinct() {
        assert_eq!(approval_tag("s1"), "acp-approval-s1");
        assert_eq!(question_tag("s1"), "acp-question-s1");

        let clear = serde_json::to_value(AcpClearPayload {
            kind: "clear",
            title: "Resolved",
            body: "Handled on another device",
            url: "/sessions/s1/acp".into(),
            tag: approval_tag("s1"),
            session_id: "s1".into(),
            seq: 7,
        })
        .unwrap();
        assert_eq!(clear["kind"], "clear");
        assert_eq!(clear["tag"], "acp-approval-s1");
        assert_eq!(clear["seq"], 7);
        assert_eq!(clear["title"], "Resolved");

        let notify = serde_json::to_value(AcpNotifyPayload {
            kind: "notify",
            title: "t".into(),
            body: "b".into(),
            url: "/sessions/s1/acp".into(),
            tag: question_tag("s1"),
            session_id: "s1".into(),
            seq: 3,
        })
        .unwrap();
        assert_eq!(notify["kind"], "notify");
        assert_eq!(notify["tag"], "acp-question-s1");
        assert_eq!(notify["seq"], 3);

        // Short text passes through with whitespace collapsed.
        assert_eq!(
            push_body_snippet("Which   env?\n staging\tor prod"),
            "Which env? staging or prod"
        );
        // Long text is truncated and gets an ellipsis.
        let long = "word ".repeat(100);
        let snippet = push_body_snippet(&long);
        assert!(snippet.ends_with('…'));
        assert_eq!(snippet.chars().count(), 120 + 1);
    }

    /// Run: `cargo test --profile dev-release --lib bench_acp_stream -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_acp_stream() {
        use crate::acp::state::{
            AvailableCommand, ConfigOptionCategory, ConfigOptionChoice, ConfigOptionDescriptor,
            DiffPreview, ModeInfo, ToolCall,
        };
        use crate::time::Timestamp;

        let mut state = AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        let mut seq = 0;
        let mut next = || {
            seq += 1;
            seq
        };
        let commands = (0..50)
            .map(|i| AvailableCommand {
                name: format!("command-{i}"),
                description: "A slash command with a realistic one-line description".into(),
                accepts_input: i % 2 == 0,
                input_hint: Some("[argument]".into()),
            })
            .collect();
        let modes = ["default", "plan", "acceptEdits", "bypassPermissions"]
            .iter()
            .map(|id| ModeInfo {
                id: (*id).into(),
                name: (*id).into(),
                description: Some("Mode description".into()),
            })
            .collect();
        let options = (0..4)
            .map(|i| ConfigOptionDescriptor {
                id: format!("option-{i}"),
                name: format!("Option {i}"),
                description: Some("Selector description".into()),
                category: ConfigOptionCategory::Model,
                current_value: "v0".into(),
                options: (0..6)
                    .map(|v| ConfigOptionChoice {
                        value: format!("v{v}"),
                        name: format!("Choice {v}"),
                        description: None,
                    })
                    .collect(),
            })
            .collect();
        state
            .apply_event(next(), Event::AvailableCommandsUpdated { commands })
            .unwrap();
        state
            .apply_event(
                next(),
                Event::ModesAvailable {
                    current_mode_id: "default".into(),
                    modes,
                },
            )
            .unwrap();
        state
            .apply_event(next(), Event::ConfigOptionsUpdated { options })
            .unwrap();
        for i in 0..20 {
            let diff = DiffPreview {
                path: format!("src/file_{i}.rs"),
                old_text: Some("old line\n".repeat(40)),
                new_text: Some("new line\n".repeat(40)),
                created_at: Timestamp::now(),
            };
            state
                .apply_event(next(), Event::DiffEmitted { diff })
                .unwrap();
        }

        let tool_call = |id: usize| ToolCall {
            prompt: None,
            id: format!("t-{id}"),
            name: "Edit".into(),
            kind: "edit".into(),
            args_preview: "{\"file_path\":\"src/main.rs\"}".into(),
            started_at: Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: Vec::new(),
        };
        let mut events = Vec::new();
        for t in 0..20 {
            for c in 0..100 {
                events.push(Event::AgentMessageChunk {
                    text: format!("chunk {c} "),
                    message_id: Some(format!("m-{t}")),
                });
            }
            events.push(Event::ToolCallStarted {
                tool_call: tool_call(t),
            });
            events.push(Event::ToolCallUpdated {
                tool_call_id: format!("t-{t}"),
                title: Some("Edit src/main.rs".into()),
                args_preview: None,
                prompt: None,
                started_at: None,
                diffs: None,
            });
            events.push(Event::ToolCallCompleted {
                tool_call_id: format!("t-{t}"),
                is_error: false,
                content: String::new(),
                output: Vec::new(),
                completed_at: Timestamp::now(),
                async_subagent: false,
            });
        }

        let mut cold = ColdFieldCache::default();
        let (mut frames, mut bytes) = (0usize, 0usize);
        let started = std::time::Instant::now();
        for event in events {
            let seq = next();
            let projects = projects_control_state(&event);
            state.apply_event(seq, event).unwrap();
            if !projects {
                continue;
            }
            if let Some(payload) =
                reduced_state_payload("s-1", seq, &state, &mut cold, Default::default())
            {
                frames += 1;
                bytes += payload.len();
            }
        }
        println!(
            "bench_acp_stream frames={frames} bytes={bytes} micros={}",
            started.elapsed().as_micros()
        );
    }
}
