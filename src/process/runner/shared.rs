//! State shared by the control accept loop and the agent stdout fanout: the bounded
//! daemon-bound queue, request correlation, and the runner-owned ACP handshake.

use super::jsonrpc::{
    parse_agent_call_outcome, parse_notification, parse_request_value_id, parse_response,
    parse_response_id,
};
use crate::acp::acp_client::RunnerLeaseTracker;
use crate::acp::aoe_meta;
use crate::acp::control_protocol::{
    self, AgentErrorOrigin, ControlBody, PromptCompletedMarker, SessionReplayed,
    WakeupLeaseSnapshot, WAKEUP_LEASE_SNAPSHOT_META,
};
use crate::process::worker_registry;
use agent_client_protocol::JsonRpcMessage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

pub(super) struct RunnerShared {
    pub(super) prompt_requests: Mutex<HashSet<i64>>,
    pub(super) control: Mutex<ControlChannel>,
    pub(super) control_wake: tokio::sync::Notify,
    pub(super) control_space: tokio::sync::Notify,
    /// Connection-bound frames and correlations are purged by this id on disconnect.
    pub(super) next_attachment_id: AtomicU64,
    pub(super) handshake: Mutex<RunnerHandshake>,
    lease_tracker: Mutex<RunnerLeaseTracker>,
    /// Serializes handshake round trips without blocking stdout fanout.
    pub(super) handshake_gate: Mutex<()>,
    pub(super) next_req_id: AtomicI64,
    pub(super) pending_client_responses:
        Mutex<HashMap<i64, tokio::sync::oneshot::Sender<HandshakeResponse>>>,
    pub(super) pending_server_calls: Mutex<HashMap<u64, PendingServerCall>>,
    pub(super) next_call_id: AtomicU64,
    pub(super) pending_agent_calls: Mutex<HashMap<i64, PendingAgentCall>>,
    /// Sent resets remain authoritative until their response is committed.
    pub(super) pending_resets: AtomicUsize,
    pub(super) reset_finished: tokio::sync::Notify,
    pub(super) registry_owner: Option<(String, u32)>,
    /// A durability failure makes further runner state unsafe to expose.
    pub(super) fatal: AtomicBool,
    pub(super) fatal_wake: tokio::sync::Notify,
}

pub(super) struct PendingServerCall {
    pub(super) agent_id: serde_json::Value,
    pub(super) method: String,
    pub(super) attachment_id: u64,
}

pub(super) struct PendingAgentCall {
    pub(super) call_id: u64,
    pub(super) attachment_id: u64,
    pub(super) method: String,
}

/// A handshake response whose following stdout dispatch waits for publication.
pub(super) struct HandshakeResponse {
    pub(super) value: serde_json::Value,
    pub release: tokio::sync::oneshot::Sender<()>,
}

#[derive(Default)]
pub(super) struct RunnerHandshake {
    pub(super) initialized: Option<serde_json::Value>,
    pub(super) session: Option<(String, serde_json::Value)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryScope {
    Persistent,
    Attachment(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueuedKind {
    Notify,
    PromptStarted,
    PromptCompleted,
    Handshake,
    ServerCall,
    AgentReply,
    // Not `Notify`: shedding it would leave the daemon's session/load waiting.
    SessionReplayed,
    /// Stands for adapter frames shed from the queue; never itself shed.
    AdapterFramesShed,
    /// Carries an ordered classification change; shedding it could exempt later work.
    LeaseClassification,
    /// An open prompt's `turn_error` or `rate_limit` update; never shed, since the
    /// completion is classified by it.
    TurnSignal,
    /// A delivered completion queued again behind kept turn-signal frames; delivering it
    /// again does not cache it, so it cannot outlive a newer prompt.
    ReplayedCompletion,
}

/// Entries a prompt keeps for an adopting daemon: one per window, one for `turn_error`.
const MAX_KEPT_TURN_SIGNALS: usize = 8;

/// A turn primitive a daemon adopting the turn needs to classify its completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TurnSignal {
    TurnError,
    /// `rejection` is a rejected window's: whether it names a reset.
    RateLimit {
        window: String,
        rejection: Option<bool>,
    },
}

impl TurnSignal {
    /// A report replaces the older ones of its window, but an undated rejection replaces
    /// only an undated one: the daemon chooses among the rest by when each was received.
    fn supersedes(&self, older: &Self) -> bool {
        match (self, older) {
            (
                Self::RateLimit { window, rejection },
                Self::RateLimit {
                    window: older_window,
                    rejection: older_rejection,
                },
            ) => {
                window == older_window
                    && (*rejection != Some(false) || *older_rejection == Some(false))
            }
            _ => self == older,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct TurnSignals {
    signals: Vec<TurnSignal>,
    /// Replayed instead of the frame itself when its content already reached the transcript.
    replay: Option<Arc<[u8]>>,
}

fn update_session(params: &serde_json::Value) -> Option<&str> {
    params
        .get("sessionId")
        .or_else(|| params.get(0))
        .and_then(|id| id.as_str())
}

/// Stamps an update with its receipt time, over any the agent sent.
fn stamp_received_at(params: &mut serde_json::Value) {
    if aoe_meta::session_update_of(params).is_none() {
        return;
    }
    let meta = match params {
        serde_json::Value::Array(fields) => {
            fields.resize(3, serde_json::Value::Null);
            &mut fields[2]
        }
        fields => &mut fields["_meta"],
    };
    if !meta.is_object() {
        *meta = serde_json::json!({});
    }
    meta[aoe_meta::RECEIVED_AT_META] = crate::time::Timestamp::now().as_millis().into();
}

fn turn_signals(update: &serde_json::Value) -> Vec<TurnSignal> {
    let Some(aoe) = update.pointer("/_meta/aoe") else {
        return Vec::new();
    };
    let mut signals = Vec::new();
    if !aoe["turn_error"].is_null() {
        signals.push(TurnSignal::TurnError);
    }
    let limit = &aoe["rate_limit"];
    if !limit.is_null() {
        let rejected = limit["status"] == "rejected" && limit["overage"] != "allowed";
        signals.push(TurnSignal::RateLimit {
            // An absent `window` and `""` are one, as the daemon keys them.
            window: limit["window"].as_str().unwrap_or_default().to_owned(),
            rejection: rejected.then(|| !limit["resets_at"].is_null()),
        });
    }
    signals
}

/// An ephemeral copy carrying only the signals, with the key and anchor of the
/// original so it takes the same adapter number.
fn signal_only_frame(
    session: &str,
    received: &serde_json::Value,
    update: &serde_json::Value,
) -> Option<Arc<[u8]>> {
    let aoe = update.pointer("/_meta/aoe")?;
    let mut copy = serde_json::Map::new();
    for field in [
        "v",
        "key",
        "after_adapter_sequence",
        "turn_error",
        "rate_limit",
    ] {
        if let Some(value) = aoe.get(field).filter(|value| !value.is_null()) {
            copy.insert(field.into(), value.clone());
        }
    }
    copy.insert("ephemeral".into(), true.into());
    let mut params = serde_json::json!({"sessionId": session, "update": {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": ""},
        "_meta": {"aoe": copy},
    }});
    let meta = received.get("_meta").or_else(|| received.get(2));
    if let Some(at) = meta.and_then(|meta| meta.get(aoe_meta::RECEIVED_AT_META)) {
        params["_meta"] = serde_json::json!({ aoe_meta::RECEIVED_AT_META: at });
    }
    control_protocol::encode_frame(&ControlBody::Notify {
        method: "session/update".into(),
        params,
    })
    .ok()
    .map(Into::into)
}

pub(super) struct QueuedControl {
    pub(super) id: u64,
    pub(super) scope: DeliveryScope,
    pub(super) kind: QueuedKind,
    pub(super) wire: Arc<[u8]>,
    /// Adapter frames the daemon numbers on receiving this entry: 1 for an
    /// unanchored `session/update`, the shed count for a marker.
    pub(super) adapter_frames: u64,
    pub(super) turn_signals: Option<TurnSignals>,
    lease_classification: Option<WakeupLeaseSnapshot>,
}

/// The open prompt's delivered turn-signal frames that no newer one supersedes.
pub(super) struct KeptTurn {
    /// The prompt's session: a subagent's frames are not kept.
    session: Option<String>,
    frames: Vec<QueuedControl>,
}

/// A kept frame's window, and whether it carries a `turn_error`.
fn kept_entries(frame: &QueuedControl) -> (Option<&str>, bool) {
    let mut entries = (None, false);
    for signal in frame.turn_signals.iter().flat_map(|t| &t.signals) {
        match signal {
            TurnSignal::TurnError => entries.1 = true,
            TurnSignal::RateLimit { window, .. } => entries.0 = Some(window.as_str()),
        }
    }
    entries
}

impl KeptTurn {
    /// Past the bound the stalest window goes with all its frames, but not the one
    /// beside the latest `turn_error`.
    fn evict(&mut self) {
        loop {
            // Stalest first.
            let mut windows = Vec::new();
            let mut error = None;
            for (window, failed) in self.frames.iter().map(kept_entries) {
                if let Some(window) = window {
                    windows.retain(|kept| *kept != window);
                    windows.push(window);
                }
                if failed {
                    error = Some(window);
                }
            }
            if windows.len() + usize::from(error.is_some()) <= MAX_KEPT_TURN_SIGNALS {
                return;
            }
            let beside = error.flatten();
            let Some(stale) = windows.into_iter().find(|&window| Some(window) != beside) else {
                return;
            };
            let stale = stale.to_owned();
            self.frames
                .retain(|frame| kept_entries(frame).0 != Some(stale.as_str()));
        }
    }
}

#[derive(Default)]
pub(super) struct ControlChannel {
    pub(super) queue: VecDeque<QueuedControl>,
    pub(super) queued_bytes: usize,
    pub(super) active_attachment: Option<u64>,
    pub(super) session_announced: bool,
    pub(super) next_entry_id: u64,
    pub(super) in_flight: Option<u64>,
    pub(super) last_prompt_completion: Option<Arc<[u8]>>,
    /// Queued again, with the completion once it is delivered, for each attachment
    /// until the next prompt.
    pub(super) kept_turn: Option<KeptTurn>,
    /// Every adapter frame the agent sent, including shed ones, so the count
    /// matches the proxy's numbering.
    pub(super) adapter_frames: u64,
    delivered_wakeup_leases: Option<WakeupLeaseSnapshot>,
}

impl ControlChannel {
    pub(super) fn remove_at(&mut self, index: usize) -> QueuedControl {
        let frame = self.queue.remove(index).expect("queue index exists");
        self.queued_bytes = self.queued_bytes.saturating_sub(frame.wire.len());
        frame
    }

    pub(super) fn make_room(&mut self, incoming_bytes: usize) -> bool {
        // Room is reserved for the frames the next attachment gets in front.
        let (kept_frames, kept_bytes) =
            self.turn_replay().fold((0, 0), |(n, bytes), (_, wire, _)| {
                (n + 1, bytes + wire.len())
            });
        while self.queue.len() + kept_frames >= control_protocol::MAX_CONTROL_QUEUE_FRAMES
            || self
                .queued_bytes
                .saturating_add(kept_bytes + incoming_bytes)
                > control_protocol::MAX_CONTROL_QUEUE_BYTES
        {
            let Some(index) = self.queue.iter().position(|frame| {
                frame.kind == QueuedKind::Notify && self.in_flight != Some(frame.id)
            }) else {
                return false;
            };
            let shed = self.remove_at(index);
            if shed.adapter_frames > 0 {
                self.record_shed(index, shed.scope, shed.adapter_frames);
            }
        }
        true
    }

    /// Credit shed adapter frames to a marker at `index`, where they sat, so
    /// the daemon counts them in order.
    fn record_shed(&mut self, index: usize, scope: DeliveryScope, count: u64) {
        let mergeable = |this: &Self, i: usize| {
            this.queue.get(i).is_some_and(|f| {
                f.kind == QueuedKind::AdapterFramesShed
                    && f.scope == scope
                    && this.in_flight != Some(f.id)
            })
        };
        let Some(target) = index
            .checked_sub(1)
            .filter(|&i| mergeable(self, i))
            .or_else(|| mergeable(self, index).then_some(index))
        else {
            let id = self.next_entry_id;
            self.next_entry_id = self.next_entry_id.wrapping_add(1);
            let wire = shed_marker_wire(count);
            self.queued_bytes += wire.len();
            self.queue.insert(
                index,
                QueuedControl {
                    id,
                    scope,
                    kind: QueuedKind::AdapterFramesShed,
                    wire,
                    adapter_frames: count,
                    turn_signals: None,
                    lease_classification: None,
                },
            );
            return;
        };
        let marker = &mut self.queue[target];
        marker.adapter_frames += count;
        let wire = shed_marker_wire(marker.adapter_frames);
        self.queued_bytes = self.queued_bytes - marker.wire.len() + wire.len();
        marker.wire = wire;
    }

    /// Credit an adapter frame dropped before it was queued, after the tail.
    pub(super) fn record_dropped_adapter_frame(&mut self, scope: DeliveryScope) {
        self.record_shed(self.queue.len(), scope, 1);
    }

    /// Adapter frames the daemon will not receive again: it numbers the queue
    /// it is replayed, markers included, itself.
    pub(super) fn unreplayed_adapter_frames(&self) -> u64 {
        let queued: u64 = self.queue.iter().map(|f| f.adapter_frames).sum();
        self.adapter_frames - queued
    }

    pub(super) fn push(
        &mut self,
        scope: DeliveryScope,
        kind: QueuedKind,
        wire: Arc<[u8]>,
        adapter_frames: u64,
        turn_signals: Option<TurnSignals>,
    ) {
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.wrapping_add(1);
        self.queued_bytes += wire.len();
        self.queue.push_back(QueuedControl {
            id,
            scope,
            kind,
            wire,
            adapter_frames,
            turn_signals,
            lease_classification: None,
        });
    }

    /// The kept frames, then the completion once delivered, as (kind, wire,
    /// adapter frames).
    fn turn_replay(&self) -> impl Iterator<Item = (QueuedKind, &Arc<[u8]>, u64)> {
        let frames = self.kept_turn.iter().flat_map(|kept| &kept.frames);
        let completion = self
            .last_prompt_completion
            .as_ref()
            .filter(|_| self.has_kept_frames());
        frames
            .map(|f| (QueuedKind::TurnSignal, &f.wire, f.adapter_frames))
            .chain(completion.map(|wire| (QueuedKind::ReplayedCompletion, wire, 0)))
    }

    /// A queued signal frame a newer one supersedes may be shed again.
    fn unprotect_superseded(&mut self, latest: &[TurnSignal]) {
        let in_flight = self.in_flight;
        for frame in &mut self.queue {
            let superseded = frame.kind == QueuedKind::TurnSignal
                && in_flight != Some(frame.id)
                && frame.turn_signals.as_ref().is_some_and(|t| {
                    t.signals
                        .iter()
                        .all(|old| latest.iter().any(|new| new.supersedes(old)))
                });
            if superseded {
                frame.kind = QueuedKind::Notify;
            }
        }
    }

    /// Drops the copies an earlier attachment or turn left queued. `renumber` credits
    /// their adapter frames to a marker, for a daemon already told to number them.
    fn drop_replay_copies(&mut self, renumber: bool) {
        let mut index = 0;
        while index < self.queue.len() {
            let frame = &self.queue[index];
            let copy = matches!(
                frame.kind,
                QueuedKind::TurnSignal | QueuedKind::ReplayedCompletion
            ) && frame.turn_signals.is_none()
                && self.in_flight != Some(frame.id);
            if !copy {
                index += 1;
                continue;
            }
            let dropped = self.remove_at(index);
            if renumber && dropped.adapter_frames > 0 {
                self.record_shed(index, dropped.scope, dropped.adapter_frames);
            }
        }
    }

    fn has_kept_frames(&self) -> bool {
        self.kept_turn
            .as_ref()
            .is_some_and(|kept| !kept.frames.is_empty())
    }

    fn keep_turn_signal(&mut self, mut frame: QueuedControl) {
        let Some(kept) = self.kept_turn.as_mut() else {
            return;
        };
        let Some(signals) = frame.turn_signals.as_mut() else {
            return;
        };
        if let Some(replay) = signals.replay.take() {
            frame.wire = replay;
        }
        let latest = signals.signals.clone();
        kept.frames.retain(|k| {
            !k.turn_signals
                .iter()
                .flat_map(|t| &t.signals)
                .all(|old| latest.iter().any(|new| new.supersedes(old)))
        });
        kept.frames.push(frame);
        kept.evict();
    }

    pub(super) fn purge_attachment(&mut self, attachment_id: u64) {
        let mut index = 0;
        while index < self.queue.len() {
            if self.queue[index].scope == DeliveryScope::Attachment(attachment_id) {
                self.remove_at(index);
            } else {
                index += 1;
            }
        }
        if self.active_attachment == Some(attachment_id) {
            self.active_attachment = None;
        }
        self.in_flight = None;
    }
}

fn shed_marker_wire(count: u64) -> Arc<[u8]> {
    control_protocol::encode_frame(&ControlBody::AdapterFramesShed { count })
        .expect("a count encodes")
        .into()
}

/// Gets a semantic `cancelled` outcome on disconnect; other methods get a JSON-RPC error.
pub(super) const PERMISSION_METHOD: &str = "session/request_permission";

pub(super) fn disconnected_server_call_outcome(
    method: &str,
) -> Result<serde_json::Value, control_protocol::JsonRpcError> {
    if method == PERMISSION_METHOD {
        Ok(serde_json::json!({ "outcome": { "outcome": "cancelled" } }))
    } else {
        Err(control_protocol::JsonRpcError::new(
            control_protocol::DAEMON_GONE,
            "daemon disconnected; request cancelled",
        ))
    }
}

pub(super) const PROMPT_METHOD: &str = "session/prompt";

pub(super) const RUNNER_REQUEST_ID_BASE: i64 = 1 << 48;

pub(super) const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) const CONTROL_ATTACH_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn write_control_frame(
    out: &mut tokio::net::unix::OwnedWriteHalf,
    body: &ControlBody,
) -> bool {
    matches!(
        tokio::time::timeout(
            CONTROL_WRITE_TIMEOUT,
            control_protocol::write_frame(out, body)
        )
        .await,
        Ok(Ok(()))
    )
}

/// At the cap new requests are refused rather than evicting one the agent is parked on.
pub(super) const MAX_OUTSTANDING_REQUESTS: usize = 1024;

impl RunnerShared {
    pub fn new(registry_owner: Option<(String, u32)>) -> Self {
        Self {
            prompt_requests: Mutex::new(HashSet::new()),
            control: Mutex::new(ControlChannel::default()),
            control_wake: tokio::sync::Notify::new(),
            control_space: tokio::sync::Notify::new(),
            next_attachment_id: AtomicU64::new(1),
            handshake: Mutex::new(RunnerHandshake::default()),
            lease_tracker: Mutex::new(RunnerLeaseTracker::default()),
            handshake_gate: Mutex::new(()),
            next_req_id: AtomicI64::new(RUNNER_REQUEST_ID_BASE),
            pending_client_responses: Mutex::new(HashMap::new()),
            pending_server_calls: Mutex::new(HashMap::new()),
            next_call_id: AtomicU64::new(1),
            pending_agent_calls: Mutex::new(HashMap::new()),
            pending_resets: AtomicUsize::new(0),
            reset_finished: tokio::sync::Notify::new(),
            registry_owner,
            fatal: AtomicBool::new(false),
            fatal_wake: tokio::sync::Notify::new(),
        }
    }

    pub(super) fn persist_acp_session_id(
        &self,
        acp_session_id: &str,
    ) -> std::result::Result<(), control_protocol::JsonRpcError> {
        let Some((session_id, owner_pid)) = self.registry_owner.as_ref() else {
            return Ok(());
        };
        if let Err(error) =
            worker_registry::update_stored_acp_session_id(session_id, *owner_pid, acp_session_id)
        {
            warn!(
                target: "acp.runner",
                session = %session_id,
                %error,
                "failed to persist ACP session identity; terminating runner"
            );
            self.fatal.store(true, Ordering::Release);
            self.fatal_wake.notify_one();
            return Err(control_protocol::JsonRpcError::new(
                control_protocol::INTERNAL_ERROR,
                format!("failed to persist ACP session identity: {error}"),
            ));
        }
        Ok(())
    }

    pub(super) async fn fatal_triggered(&self) {
        loop {
            let notified = self.fatal_wake.notified();
            if self.fatal.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
    pub(super) async fn deliver_line(
        &self,
        line: &[u8],
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
    ) {
        if let Some(id) = parse_response_id(line) {
            let responder = self.pending_client_responses.lock().await.remove(&id);
            if let Some(tx) = responder {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) {
                    let (release, released) = tokio::sync::oneshot::channel();
                    let _ = tx.send(HandshakeResponse { value, release });
                    // Publish the authoritative handshake frame before parsing an
                    // immediately following native callback. Control loss drops the
                    // release sender too, so stdout cannot strand.
                    let _ = released.await;
                }
                return;
            }
        }

        if !self.prompt_requests.lock().await.is_empty() {
            if let Some((id, outcome)) = parse_response(line) {
                if self.prompt_requests.lock().await.remove(&id) {
                    self.enqueue(
                        DeliveryScope::Persistent,
                        QueuedKind::PromptCompleted,
                        ControlBody::PromptCompleted {
                            prompt_req_id: id,
                            outcome,
                        },
                    )
                    .await;
                    return;
                }
            }
        }

        if let Some(id) = parse_response_id(line) {
            let pending = self.pending_agent_calls.lock().await.remove(&id);
            if let Some(pending) = pending {
                let frame = match parse_agent_call_outcome(line) {
                    Ok(result) => match self
                        .refresh_session_from_reset(&pending.method, &result)
                        .await
                    {
                        Ok(()) => ControlBody::AgentResult {
                            call_id: pending.call_id,
                            result,
                        },
                        Err(error) => ControlBody::AgentError {
                            call_id: pending.call_id,
                            error,
                            origin: Some(AgentErrorOrigin::Runner),
                        },
                    },
                    Err((error, origin)) => ControlBody::AgentError {
                        call_id: pending.call_id,
                        error,
                        origin: Some(origin),
                    },
                };
                if pending.method == "session/new" {
                    self.finish_reset();
                }
                self.enqueue(
                    DeliveryScope::Attachment(pending.attachment_id),
                    QueuedKind::AgentReply,
                    frame,
                )
                .await;
                return;
            }
        }

        if let Some((agent_id, method)) = parse_request_value_id(line) {
            self.forward_server_call(agent_id, method, line, agent_stdin)
                .await;
            return;
        }

        if let Some((method, mut params)) = parse_notification(line) {
            if SessionReplayed::matches_method(&method)
                || PromptCompletedMarker::matches_method(&method)
            {
                return;
            }
            if method == "session/update" {
                stamp_received_at(&mut params);
            }
            self.enqueue(
                DeliveryScope::Persistent,
                QueuedKind::Notify,
                ControlBody::Notify { method, params },
            )
            .await;
        }
    }

    pub(super) async fn forward_server_call(
        &self,
        agent_id: serde_json::Value,
        method: String,
        line: &[u8],
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
    ) {
        let params = serde_json::from_slice::<serde_json::Value>(line)
            .ok()
            .and_then(|mut v| v.get_mut("params").map(std::mem::take))
            .unwrap_or(serde_json::Value::Null);
        let Some(attachment_id) = self.control.lock().await.active_attachment else {
            self.answer_agent(
                agent_stdin,
                &agent_id,
                disconnected_server_call_outcome(&method),
            )
            .await;
            return;
        };
        let cached_session = {
            let handshake = self.handshake.lock().await;
            handshake.initialized.is_some() && handshake.session.is_some()
        };
        // These v1 callbacks also accept positional params with the session ID first.
        // Elicitation has a flattened object scope; request-scoped elicitation must
        // remain independent of session announcement.
        if cached_session
            && (params.get("sessionId").is_some()
                || (params.get(0).is_some()
                    && matches!(
                        method.as_str(),
                        "session/request_permission"
                            | "fs/read_text_file"
                            | "fs/write_text_file"
                            | "terminal/create"
                            | "terminal/output"
                            | "terminal/release"
                            | "terminal/wait_for_exit"
                            | "terminal/kill"
                    )))
        {
            loop {
                let changed = self.control_space.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let channel = self.control.lock().await;
                    if channel.active_attachment != Some(attachment_id)
                        || channel.session_announced
                        || self.pending_resets.load(Ordering::Acquire) != 0
                    {
                        break;
                    }
                }
                // Stable cached reattach needs no native response. A sent reset
                // disables this wait so its response can still reach stdout.
                changed.await;
            }
        }
        let call_id = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        let body = ControlBody::ServerCall {
            call_id,
            method: method.clone(),
            params,
        };
        let wire: Arc<[u8]> = match control_protocol::encode_frame(&body) {
            Ok(frame) => frame.into(),
            Err(error) => {
                warn!(target: "acp.runner", %error, "reverse call exceeds control frame limit");
                self.answer_agent(
                    agent_stdin,
                    &agent_id,
                    Err(control_protocol::JsonRpcError::new(
                        control_protocol::DAEMON_GONE,
                        "runner reverse call exceeds transport capacity",
                    )),
                )
                .await;
                return;
            }
        };

        let mut channel = self.control.lock().await;
        if channel.active_attachment != Some(attachment_id) {
            drop(channel);
            self.answer_agent(
                agent_stdin,
                &agent_id,
                disconnected_server_call_outcome(&method),
            )
            .await;
            return;
        }
        let mut pending = self.pending_server_calls.lock().await;
        if pending.len() >= MAX_OUTSTANDING_REQUESTS || !channel.make_room(wire.len()) {
            warn!(
                target: "acp.runner",
                method = %method,
                outstanding = pending.len(),
                "reverse-call capacity reached; refusing the request"
            );
            drop(pending);
            drop(channel);
            self.answer_agent(
                agent_stdin,
                &agent_id,
                Err(control_protocol::JsonRpcError::new(
                    control_protocol::DAEMON_GONE,
                    "runner reverse-call capacity exceeded",
                )),
            )
            .await;
            return;
        }

        pending.insert(
            call_id,
            PendingServerCall {
                agent_id,
                method,
                attachment_id,
            },
        );
        channel.push(
            DeliveryScope::Attachment(attachment_id),
            QueuedKind::ServerCall,
            wire,
            0,
            None,
        );
        drop(pending);
        drop(channel);
        self.control_wake.notify_one();
    }

    pub(super) async fn answer_agent(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        agent_id: &serde_json::Value,
        outcome: Result<serde_json::Value, control_protocol::JsonRpcError>,
    ) -> bool {
        let response = match outcome {
            Ok(result) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": agent_id,
                "result": result,
            }),
            Err(error) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": agent_id,
                "error": error,
            }),
        };
        self.write_agent_line(agent_stdin, &response).await
    }

    pub(super) async fn resolve_server_call(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        call_id: u64,
        outcome: Result<serde_json::Value, control_protocol::JsonRpcError>,
        session_id: &str,
    ) {
        let pending = {
            let mut pending = self.pending_server_calls.lock().await;
            match pending.get(&call_id) {
                Some(call) if call.attachment_id == attachment_id => pending.remove(&call_id),
                _ => None,
            }
        };
        let Some(pending) = pending else {
            debug!(
                target: "acp.runner",
                session = %session_id,
                call_id,
                "ignoring answer for an unknown or detached reverse call"
            );
            return;
        };
        if !self
            .answer_agent(agent_stdin, &pending.agent_id, outcome)
            .await
        {
            warn!(
                target: "acp.runner",
                session = %session_id,
                call_id,
                method = %pending.method,
                "agent stdin write failed answering a reverse call"
            );
        }
    }

    pub(super) async fn disconnect_control(
        &self,
        attachment_id: u64,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        session_id: &str,
    ) {
        let drained = {
            let mut channel = self.control.lock().await;
            let mut pending = self.pending_server_calls.lock().await;
            let ids: Vec<u64> = pending
                .iter()
                .filter_map(|(id, call)| (call.attachment_id == attachment_id).then_some(*id))
                .collect();
            let drained: Vec<_> = ids
                .into_iter()
                .filter_map(|id| pending.remove(&id).map(|call| (id, call)))
                .collect();
            self.pending_agent_calls.lock().await.retain(|_, call| {
                call.attachment_id != attachment_id || call.method == "session/new"
            });
            channel.purge_attachment(attachment_id);
            drained
        };
        self.control_space.notify_waiters();
        if !drained.is_empty() {
            info!(
                target: "acp.runner",
                session = %session_id,
                count = drained.len(),
                "synthesising responses for reverse calls on control disconnect"
            );
        }
        for (_, pending) in drained {
            if !self
                .answer_agent(
                    agent_stdin,
                    &pending.agent_id,
                    disconnected_server_call_outcome(&pending.method),
                )
                .await
            {
                warn!(target: "acp.runner", session = %session_id, "agent stdin write failed during disconnect cleanup");
                break;
            }
        }
    }

    pub(super) async fn abort_agent_calls(&self, session_id: &str) {
        let drained: Vec<PendingAgentCall> = {
            let mut map = self.pending_agent_calls.lock().await;
            map.drain().map(|(_, pending)| pending).collect()
        };
        if drained.is_empty() {
            return;
        }
        info!(
            target: "acp.runner",
            session = %session_id,
            count = drained.len(),
            "failing in-flight forward calls; agent is gone"
        );
        for pending in drained {
            if pending.method == "session/new" {
                self.finish_reset();
            }
            self.enqueue(
                DeliveryScope::Attachment(pending.attachment_id),
                QueuedKind::AgentReply,
                ControlBody::AgentError {
                    call_id: pending.call_id,
                    error: control_protocol::JsonRpcError::new(
                        control_protocol::DAEMON_GONE,
                        "agent exited before answering",
                    ),
                    origin: Some(AgentErrorOrigin::Runner),
                },
            )
            .await;
        }
    }

    pub(super) async fn enqueue(
        &self,
        scope: DeliveryScope,
        kind: QueuedKind,
        mut body: ControlBody,
    ) -> bool {
        let announces_session = matches!(&body, ControlBody::SessionReady { .. });
        let classification = match &mut body {
            ControlBody::Notify { method, params } if method == "session/update" => {
                // The adapter cannot mint transport classification metadata.
                if let Some(meta) = params.get_mut("_meta") {
                    if let Some(meta) = meta.as_object_mut() {
                        meta.remove(WAKEUP_LEASE_SNAPSHOT_META);
                    }
                }
                if let Some(meta) = params.get_mut(2).and_then(serde_json::Value::as_object_mut) {
                    meta.remove(WAKEUP_LEASE_SNAPSHOT_META);
                }
                let received_ms = params
                    .get("_meta")
                    .or_else(|| params.get(2))
                    .and_then(|meta| meta.get(aoe_meta::RECEIVED_AT_META))
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or_else(|| crate::time::Timestamp::now().as_millis());
                let classification = self
                    .lease_tracker
                    .lock()
                    .await
                    .update(params, received_ms)
                    .await;
                if let Some(snapshot) = &classification {
                    let meta = match params {
                        serde_json::Value::Array(fields) => {
                            fields.resize(3, serde_json::Value::Null);
                            &mut fields[2]
                        }
                        fields => &mut fields["_meta"],
                    };
                    if !meta.is_object() {
                        *meta = serde_json::json!({});
                    }
                    meta[WAKEUP_LEASE_SNAPSHOT_META] =
                        serde_json::to_value(snapshot).expect("wakeup classification serializes");
                }
                classification
            }
            _ => None,
        };
        let kind = if classification.is_some() {
            QueuedKind::LeaseClassification
        } else {
            kind
        };
        let update = match &body {
            ControlBody::Notify { method, params } if method == "session/update" => {
                aoe_meta::session_update_of(params).map(|update| (params, update))
            }
            _ => None,
        };
        let adapter_frame = update.is_some_and(|(_, u)| !aoe_meta::is_anchored(u));
        let mut signals = None;
        if let Some((params, update)) = update {
            let found = turn_signals(update);
            let session = update_session(params);
            let ephemeral = update.pointer("/_meta/aoe/ephemeral") == Some(&true.into());
            if let (false, Some(session)) = (found.is_empty(), session) {
                let replay = match ephemeral {
                    true => Some(None),
                    false if self.ephemeral_claimed().await => {
                        signal_only_frame(session, params, update).map(Some)
                    }
                    false => None,
                };
                signals = replay.map(|replay| {
                    (
                        session.to_owned(),
                        TurnSignals {
                            signals: found,
                            replay,
                        },
                    )
                });
            }
        }
        let wire: Arc<[u8]> = match control_protocol::encode_frame(&body) {
            Ok(frame) => frame.into(),
            Err(error) => {
                warn!(target: "acp.runner", %error, "dropping unrepresentable control frame");
                return false;
            }
        };
        // A turn signal waits for room, so the frame is counted on the first pass only.
        let mut counted = false;
        loop {
            let space = self.control_space.notified();
            {
                let mut channel = self.control.lock().await;
                if let DeliveryScope::Attachment(attachment_id) = scope {
                    if channel.active_attachment != Some(attachment_id) {
                        return false;
                    }
                }
                if adapter_frame && !std::mem::replace(&mut counted, true) {
                    channel.adapter_frames += 1;
                    #[cfg(debug_assertions)]
                    if let Some(path) = std::env::var_os("AOE_E2E_ADAPTER_FRAMES_FILE") {
                        let staged = std::path::Path::new(&path).with_extension("staged");
                        std::fs::write(&staged, channel.adapter_frames.to_string())
                            .and_then(|()| std::fs::rename(&staged, &path))
                            .expect("publish e2e adapter frame count");
                    }
                }
                let turn_signals = signals
                    .as_ref()
                    .filter(|(session, _)| {
                        channel.last_prompt_completion.is_none()
                            && channel
                                .kept_turn
                                .as_ref()
                                .is_some_and(|kept| kept.session.as_deref() == Some(session))
                    })
                    .map(|(_, signals)| signals.clone());
                let kind = match &turn_signals {
                    Some(signals) => {
                        channel.unprotect_superseded(&signals.signals);
                        QueuedKind::TurnSignal
                    }
                    None => kind,
                };
                if channel.make_room(wire.len()) {
                    // Read under the lock, after shedding, so it matches the
                    // backlog this reply is queued ahead of.
                    let wire = match &mut body {
                        ControlBody::SessionReady {
                            adapter_frames,
                            wakeup_leases,
                            ..
                        } => {
                            *adapter_frames = channel.unreplayed_adapter_frames();
                            *wakeup_leases = channel.delivered_wakeup_leases.clone();
                            control_protocol::encode_frame(&body)
                                .expect("frame encoded above")
                                .into()
                        }
                        _ => Arc::clone(&wire),
                    };
                    channel.push(scope, kind, wire, u64::from(adapter_frame), turn_signals);
                    channel
                        .queue
                        .back_mut()
                        .expect("frame just queued")
                        .lease_classification = classification.clone();
                    if announces_session {
                        channel.session_announced = true;
                    }
                    #[cfg(debug_assertions)]
                    if kind == QueuedKind::PromptCompleted {
                        if let Some(path) = std::env::var_os("AOE_E2E_PROMPT_COMPLETED_FILE") {
                            std::fs::write(path, b"queued").expect("publish e2e prompt completion");
                        }
                    }
                    drop(channel);
                    if announces_session {
                        self.control_space.notify_waiters();
                    }
                    self.control_wake.notify_one();
                    return true;
                }
                if kind == QueuedKind::Notify {
                    if adapter_frame {
                        channel.record_dropped_adapter_frame(scope);
                    }
                    return false;
                }
            }
            space.await;
        }
    }

    /// Queue a handshake reply; an established session is followed by its replay barrier.
    pub(super) async fn enqueue_handshake(
        &self,
        attachment_id: u64,
        frame: ControlBody,
        established: bool,
    ) {
        let scope = DeliveryScope::Attachment(attachment_id);
        if self.enqueue(scope, QueuedKind::Handshake, frame).await && established {
            let marker = SessionReplayed::default();
            self.enqueue(
                scope,
                QueuedKind::SessionReplayed,
                ControlBody::Notify {
                    method: marker.method().into(),
                    params: serde_json::json!({}),
                },
            )
            .await;
        }
    }

    pub(super) async fn begin_attachment(&self) -> u64 {
        let attachment_id = self.next_attachment_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut channel = self.control.lock().await;
            channel.active_attachment = Some(attachment_id);
            channel.session_announced = false;
            // The new SessionReady counts what stays queued, so no marker is needed.
            channel.drop_replay_copies(false);
            // Delivered before anything still queued, so they go back in front.
            let replay: Vec<_> = channel
                .turn_replay()
                .map(|(kind, wire, adapter_frames)| (kind, Arc::clone(wire), adapter_frames))
                .collect();
            for (kind, wire, adapter_frames) in replay.into_iter().rev() {
                let id = channel.next_entry_id;
                channel.next_entry_id = channel.next_entry_id.wrapping_add(1);
                channel.queued_bytes += wire.len();
                channel.queue.push_front(QueuedControl {
                    id,
                    scope: DeliveryScope::Persistent,
                    kind,
                    wire,
                    adapter_frames,
                    turn_signals: None,
                    lease_classification: None,
                });
            }
        }
        self.control_space.notify_waiters();
        self.control_wake.notify_one();
        attachment_id
    }
    /// Written ahead of the handshake, unless it follows kept frames in the queue.
    pub(super) async fn cached_prompt_completion(&self) -> Option<Arc<[u8]>> {
        let channel = self.control.lock().await;
        channel
            .last_prompt_completion
            .clone()
            .filter(|_| !channel.has_kept_frames())
    }

    async fn ephemeral_claimed(&self) -> bool {
        let handshake = self.handshake.lock().await;
        let handles = handshake
            .initialized
            .as_ref()
            .and_then(|result| result.pointer("/_meta/aoe/proxy/handles"))
            .and_then(|handles| handles.as_array());
        handles.is_none_or(|handles| handles.iter().any(|p| p == "ephemeral"))
    }

    pub(super) async fn open_prompt_turn(&self, session: Option<String>) {
        let mut channel = self.control.lock().await;
        channel.drop_replay_copies(true);
        channel.last_prompt_completion = None;
        channel.kept_turn = Some(KeptTurn {
            session,
            frames: Vec::new(),
        });
    }

    pub(super) async fn install_control(
        &self,
        out: &mut Option<tokio::net::unix::OwnedWriteHalf>,
        session_id: &str,
    ) -> bool {
        let hello = ControlBody::Hello {
            control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
            session_id: session_id.to_string(),
        };
        write_control_frame(out.as_mut().expect("write half present"), &hello).await
    }

    pub(super) async fn next_outbound(&self, attachment_id: u64) -> Option<(u64, Arc<[u8]>)> {
        let mut channel = self.control.lock().await;
        if channel.active_attachment != Some(attachment_id) || channel.in_flight.is_some() {
            return None;
        }
        // Handshake frames go first, and Persistent frames wait for SessionReady, so the
        // daemon never buffers unbounded pre-identity session updates.
        let announced = channel.session_announced;
        let index = channel
            .queue
            .iter()
            .position(|frame| frame.kind == QueuedKind::Handshake)
            .or_else(|| {
                channel.queue.iter().position(|frame| {
                    announced || !matches!(frame.scope, DeliveryScope::Persistent)
                })
            })?;
        let (id, wire) = {
            let frame = channel.queue.get(index)?;
            (frame.id, Arc::clone(&frame.wire))
        };
        channel.in_flight = Some(id);
        Some((id, wire))
    }

    pub(super) async fn commit_outbound(&self, attachment_id: u64, entry_id: u64) {
        let mut channel = self.control.lock().await;
        if channel.active_attachment == Some(attachment_id) && channel.in_flight == Some(entry_id) {
            if let Some(index) = channel.queue.iter().position(|frame| frame.id == entry_id) {
                let mut frame = channel.remove_at(index);
                if let Some(snapshot) = frame.lease_classification.take() {
                    if channel
                        .delivered_wakeup_leases
                        .as_ref()
                        .is_some_and(|current| current.session_id == snapshot.session_id)
                    {
                        channel.delivered_wakeup_leases = Some(snapshot);
                    }
                    // Kept signals must not replay an old classification.
                    if frame.turn_signals.is_some() {
                        let mut body: ControlBody = serde_json::from_slice(&frame.wire[4..])
                            .expect("queued control frame decodes");
                        if let ControlBody::Notify { params, .. } = &mut body {
                            let meta = match params {
                                serde_json::Value::Array(fields) => fields.get_mut(2),
                                fields => fields.get_mut("_meta"),
                            };
                            if let Some(meta) = meta.and_then(serde_json::Value::as_object_mut) {
                                meta.remove(WAKEUP_LEASE_SNAPSHOT_META);
                            }
                        }
                        frame.wire = control_protocol::encode_frame(&body)
                            .expect("queued frame fits")
                            .into();
                    }
                }
                if frame.kind == QueuedKind::PromptCompleted {
                    channel.last_prompt_completion = Some(frame.wire);
                } else if channel.last_prompt_completion.is_none() {
                    channel.keep_turn_signal(frame);
                }
            }
        }
        if channel.in_flight == Some(entry_id) {
            channel.in_flight = None;
        }
        drop(channel);
        self.control_space.notify_waiters();
    }

    pub(super) async fn control_queue_depth(&self) -> (usize, usize) {
        let channel = self.control.lock().await;
        (channel.queue.len(), channel.queued_bytes)
    }

    pub(super) async fn release_outbound(&self, entry_id: u64) {
        let mut channel = self.control.lock().await;
        if channel.in_flight == Some(entry_id) {
            channel.in_flight = None;
        }
    }
    pub(super) async fn write_agent_line(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        value: &serde_json::Value,
    ) -> bool {
        let mut bytes = match serde_json::to_vec(value) {
            Ok(b) => b,
            Err(_) => return false,
        };
        bytes.push(b'\n');
        let mut stdin = agent_stdin.lock().await;
        stdin.write_all(&bytes).await.is_ok() && stdin.flush().await.is_ok()
    }

    pub(super) async fn agent_request(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        method: &str,
        params: serde_json::Value,
        dispatch_release: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Option<serde_json::Value> {
        let id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_client_responses.lock().await.insert(id, tx);
        if !self
            .write_agent_line(agent_stdin, &rpc_request(id, method, params))
            .await
        {
            self.pending_client_responses.lock().await.remove(&id);
            return None;
        }
        let HandshakeResponse {
            value: response,
            release,
        } = rx.await.ok()?;
        *dispatch_release = Some(release);
        Some(response)
    }

    pub(super) async fn agent_prompt(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        params: serde_json::Value,
    ) -> Option<i64> {
        let id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        if !self
            .enqueue(
                DeliveryScope::Attachment(attachment_id),
                QueuedKind::PromptStarted,
                ControlBody::PromptStarted { prompt_req_id: id },
            )
            .await
        {
            return None;
        }
        // Opened before the write, so a fast completion is not wiped.
        self.open_prompt_turn(update_session(&params).map(str::to_owned))
            .await;
        self.prompt_requests.lock().await.insert(id);
        if !self
            .write_agent_line(agent_stdin, &rpc_request(id, PROMPT_METHOD, params))
            .await
        {
            self.prompt_requests.lock().await.remove(&id);
            self.control.lock().await.kept_turn = None;
            return None;
        }
        Some(id)
    }

    pub(super) async fn agent_cancel(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        acp_session_id: &str,
    ) {
        let note = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": acp_session_id },
        });
        if !self.write_agent_line(agent_stdin, &note).await {
            warn!(target: "acp.runner", acp_session_id, "failed to deliver session/cancel to agent");
        }
    }

    pub(super) async fn run_or_replay_initialize(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        request: serde_json::Value,
        dispatch_release: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let _gate = self.handshake_gate.lock().await;
        if let Some(cached) = self.handshake.lock().await.initialized.clone() {
            return Ok(cached);
        }
        let response = self
            .agent_request(agent_stdin, "initialize", request, dispatch_release)
            .await
            .ok_or_else(|| transport_error("agent closed before answering initialize"))?;
        let result = handshake_result(&response)?;
        self.lease_tracker.lock().await.initialize(&result);
        self.handshake.lock().await.initialized = Some(result.clone());
        Ok(result)
    }

    pub(super) async fn run_or_replay_session(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        method: &str,
        request: serde_json::Value,
        dispatch_release: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(String, serde_json::Value), serde_json::Value> {
        let _gate = self.handshake_gate.lock().await;
        if let Some(cached) = self.handshake.lock().await.session.clone() {
            return Ok(cached);
        }
        self.lease_tracker.lock().await.begin_session(method);
        let response = self
            .agent_request(agent_stdin, method, request.clone(), dispatch_release)
            .await
            .ok_or_else(|| transport_error(&format!("agent closed before answering {method}")))?;
        let result = handshake_result(&response)?;
        let acp_session_id = established_session_id(method, &request, &result)?;
        self.persist_acp_session_id(&acp_session_id)
            .map_err(|error| serde_json::to_value(error).expect("JSON-RPC error serializes"))?;
        self.commit_classification_session(&acp_session_id).await;
        let cached = (acp_session_id, result);
        self.handshake.lock().await.session = Some(cached.clone());
        Ok(cached)
    }

    async fn commit_classification_session(&self, id: &str) {
        self.lease_tracker.lock().await.commit_session(id);
        self.control.lock().await.delivered_wakeup_leases = Some(WakeupLeaseSnapshot {
            session_id: id.to_owned(),
            ids: Vec::new(),
        });
    }

    pub(super) fn finish_reset(&self) {
        self.pending_resets.fetch_sub(1, Ordering::AcqRel);
        self.reset_finished.notify_waiters();
    }

    /// The accept loop admits no new daemon until the previous attachment's requests are
    /// registered, so its sent resets are visible here.
    pub(super) async fn resume_session(
        &self,
    ) -> Result<(String, serde_json::Value), serde_json::Value> {
        loop {
            let finished = self.reset_finished.notified();
            if self.pending_resets.load(Ordering::Acquire) == 0 {
                if self.fatal.load(Ordering::Acquire) {
                    return Err(transport_error(
                        "runner session state could not be committed",
                    ));
                }
                return self
                    .handshake
                    .lock()
                    .await
                    .session
                    .clone()
                    .ok_or_else(|| transport_error("runner has no established session to resume"));
            }
            finished.await;
        }
    }

    pub(super) async fn acp_session_id(&self) -> Option<String> {
        self.handshake
            .lock()
            .await
            .session
            .as_ref()
            .map(|(id, _)| id.clone())
    }
    pub(super) async fn issue_agent_call(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        call_id: u64,
        method: &str,
        params: serde_json::Value,
    ) {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        if method == "session/new" {
            self.pending_resets.fetch_add(1, Ordering::AcqRel);
            self.control_space.notify_waiters();
        }
        self.pending_agent_calls.lock().await.insert(
            req_id,
            PendingAgentCall {
                call_id,
                attachment_id,
                method: method.to_string(),
            },
        );
        if !self
            .write_agent_line(agent_stdin, &rpc_request(req_id, method, params))
            .await
        {
            if let Some(pending) = self.pending_agent_calls.lock().await.remove(&req_id) {
                if pending.method == "session/new" {
                    self.finish_reset();
                }
            } else {
                return; // The agent already answered while the write was finishing.
            }
            self.enqueue(
                DeliveryScope::Attachment(attachment_id),
                QueuedKind::AgentReply,
                ControlBody::AgentError {
                    call_id,
                    error: control_protocol::JsonRpcError::new(
                        control_protocol::DAEMON_GONE,
                        format!("agent stdin write failed for {method}"),
                    ),
                    origin: Some(AgentErrorOrigin::Runner),
                },
            )
            .await;
        }
    }

    pub(super) async fn refresh_session_from_reset(
        &self,
        method: &str,
        result: &serde_json::Value,
    ) -> std::result::Result<(), control_protocol::JsonRpcError> {
        if method != "session/new" {
            return Ok(());
        }
        let Some(sid) = result.get("sessionId").and_then(|value| value.as_str()) else {
            return Ok(());
        };
        if self
            .handshake
            .lock()
            .await
            .session
            .as_ref()
            .is_some_and(|(current, _)| current == sid)
        {
            return Ok(());
        }
        self.persist_acp_session_id(sid)?;
        info!(
            target: "acp.runner",
            new_acp_session_id = %sid,
            "daemon-driven session/new observed; refreshing handshake cache"
        );
        self.commit_classification_session(sid).await;
        self.handshake.lock().await.session = Some((sid.to_string(), result.clone()));
        Ok(())
    }
}

pub(super) fn rpc_request(id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub(super) fn handshake_result(
    response: &serde_json::Value,
) -> Result<serde_json::Value, serde_json::Value> {
    if let Some(err) = response.get("error") {
        return Err(err.clone());
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| transport_error("response had neither result nor error"))
}

/// `session/load` responses carry no id per ACP; an extension id must agree with the request.
pub(super) fn established_session_id(
    method: &str,
    request: &serde_json::Value,
    result: &serde_json::Value,
) -> Result<String, serde_json::Value> {
    match method {
        "session/load" => {
            let requested = request
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| transport_error("session/load request missing sessionId"))?;
            let result = result
                .as_object()
                .ok_or_else(|| transport_error("session/load response result was not an object"))?;
            if let Some(returned) = result.get("sessionId") {
                let returned = returned.as_str().ok_or_else(|| {
                    transport_error("session/load response sessionId was not a string")
                })?;
                if returned != requested {
                    return Err(transport_error(
                        "session/load response sessionId did not match request",
                    ));
                }
            }
            Ok(requested.to_string())
        }
        "session/new" | "session/fork" => result
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| transport_error(&format!("{method} response missing sessionId")))
            .map(str::to_string),
        _ => Err(transport_error(&format!(
            "unsupported session establishment method {method}"
        ))),
    }
}

pub(super) fn transport_error(message: &str) -> serde_json::Value {
    serde_json::json!({ "code": -32603, "message": message })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::control_protocol::PromptOutcome;
    use std::process::Stdio;
    use tokio::process::Command;

    async fn shared_with_stdin() -> (
        Arc<RunnerShared>,
        Mutex<tokio::process::ChildStdin>,
        tokio::process::Child,
    ) {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn cat");
        let stdin = child.stdin.take().expect("stdin piped");
        (Arc::new(RunnerShared::new(None)), Mutex::new(stdin), child)
    }

    async fn queued(shared: &RunnerShared) -> Vec<ControlBody> {
        let channel = shared.control.lock().await;
        channel
            .queue
            .iter()
            .map(|entry| {
                serde_json::from_slice(&entry.wire[4..])
                    .expect("queued control frame is valid JSON")
            })
            .collect()
    }

    async fn read_agent_stdin(
        stdin: &Mutex<tokio::process::ChildStdin>,
        child: &mut tokio::process::Child,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut input = stdin.lock().await;
            input.write_all(b"\x1e").await.expect("write stream fence");
            input.flush().await.expect("flush stream fence");
            drop(input);
            let out = child.stdout.as_mut().expect("stdout piped");
            let mut buf = Vec::new();
            loop {
                let byte = out.read_u8().await.expect("echo before EOF");
                if byte == 0x1e {
                    return String::from_utf8(buf).expect("utf8");
                }
                buf.push(byte);
            }
        })
        .await
        .expect("agent echo did not reach the stream fence")
    }

    #[tokio::test]
    async fn wakeup_classification_survives_daemon_replacement_without_reviving_work() {
        use crate::acp::acp_client::{AcpClient, ResetSessionOutcome};
        use crate::acp::runner_lifecycle::{LifecycleTable, ResumeKind};
        use crate::acp::state::{AcpSessionId, Event};
        use tokio::io::AsyncBufReadExt;

        async fn assigned(client: &mut AcpClient) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(
                    client.next_event().await,
                    Some(Event::AcpSessionAssigned { .. })
                ) {}
            })
            .await
            .expect("daemon assigns the runner conversation");
            client.test_flush_commands().await;
        }

        async fn attach(dir: &std::path::Path) -> AcpClient {
            let mut client = AcpClient::attach(
                dir.join("runner.sock"),
                dir.into(),
                vec![],
                "native".into(),
                false,
                AcpSessionId("lease-handoff".into()),
                None,
                "test-agent".into(),
                None,
                None,
                None,
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
            assigned(&mut client).await;
            client
        }

        async fn send(shared: &RunnerShared, params: serde_json::Value) {
            assert!(
                shared
                    .enqueue(
                        DeliveryScope::Persistent,
                        QueuedKind::Notify,
                        ControlBody::Notify {
                            method: "session/update".into(),
                            params
                        }
                    )
                    .await
            );
        }

        async fn fence(
            shared: &RunnerShared,
            stdin: &Mutex<tokio::process::ChildStdin>,
            replies: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
            dir: &std::path::Path,
        ) {
            let request = serde_json::json!({"jsonrpc":"2.0", "id":"fence",
                "method":"fs/read_text_file", "params":{"sessionId":"native",
                "path":dir.join("missing")}});
            shared
                .deliver_line(request.to_string().as_bytes(), stdin)
                .await;
            tokio::time::timeout(Duration::from_secs(5), replies.recv())
                .await
                .expect("ordered callback fence")
                .expect("agent remains alive");
        }

        // The last two cases put the release/reuse and the anchor across the replay boundary.
        for (case, expected_reset) in [
            ("reattach", true),
            ("expired", true),
            ("released", false),
            ("real-work-wakeup", false),
            ("queued-release", false),
            ("held-anchor", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (shared, stdin, mut child) = shared_with_stdin().await;
            let stdin = Arc::new(stdin);
            let initialize = serde_json::json!({"protocolVersion":1, "agentCapabilities":{},
                "_meta":{"aoe":{"proxy":{"plugin_id":"p", "protocol_version":2,
                "primitive_schema_version":4, "handles":["wakeup","ephemeral"]}}}});
            shared.lease_tracker.lock().await.initialize(&initialize);
            shared.handshake.lock().await.initialized = Some(initialize);
            shared.handshake.lock().await.session = Some(("native".into(), serde_json::json!({})));
            shared.commit_classification_session("native").await;
            let listener = tokio::net::UnixListener::bind(
                crate::process::worker::control_socket_sibling(&dir.path().join("runner.sock")),
            )
            .unwrap();
            let (connections_tx, mut connections) = tokio::sync::mpsc::unbounded_channel();
            let server = tokio::spawn({
                let (shared, stdin) = (shared.clone(), stdin.clone());
                async move {
                    loop {
                        let (stream, _) = listener.accept().await.unwrap();
                        let stream = stream.into_std().unwrap();
                        connections_tx.send(stream.try_clone().unwrap()).unwrap();
                        let stream = tokio::net::UnixStream::from_std(stream).unwrap();
                        super::super::connection::handle_control_connection(
                            stream,
                            shared.clone(),
                            stdin.clone(),
                            "lease-handoff".into(),
                        )
                        .await;
                    }
                }
            });
            let (replies_tx, mut replies) = tokio::sync::mpsc::unbounded_channel();
            let responder = tokio::spawn({
                let (shared, stdin) = (shared.clone(), stdin.clone());
                let stdout = child.stdout.take().unwrap();
                async move {
                    let mut lines = tokio::io::BufReader::new(stdout).lines();
                    while let Some(line) = lines.next_line().await.unwrap() {
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        if request["method"] == "session/new" {
                            let reply = serde_json::json!({"jsonrpc":"2.0", "id":request["id"],
                                "result":{"sessionId":"reset-native"}});
                            shared
                                .deliver_line(reply.to_string().as_bytes(), &stdin)
                                .await;
                        } else if request["id"] == "fence" {
                            replies_tx.send(()).unwrap();
                        }
                    }
                }
            });
            let lease = |key: &str, verb: &str, wakeup: bool, old: bool, anchor: Option<u64>| {
                let mut aoe = serde_json::json!({"v":4, "key":key, "ephemeral":true,
                    "lease":{"id":"w", "kind":"task", "op":verb}});
                if verb != "release" {
                    aoe["lease"]["ttl_ms"] = 60_000.into();
                }
                if wakeup {
                    aoe["wakeup"] = serde_json::json!({});
                }
                if let Some(anchor) = anchor {
                    aoe["after_adapter_sequence"] = anchor.into();
                }
                serde_json::json!({"sessionId":"native", "update":{
                    "sessionUpdate":"tool_call_update", "toolCallId":"lease", "_meta":{"aoe":aoe}},
                    "_meta":{aoe_meta::RECEIVED_AT_META:crate::time::Timestamp::now().as_millis()
                        - if old { 120_000 } else { 0 }}})
            };
            let mut client = attach(dir.path()).await;
            let connection = connections.recv().await.unwrap();
            send(
                &shared,
                lease(
                    "initial",
                    "acquire",
                    case != "real-work-wakeup",
                    case == "expired",
                    (case == "held-anchor").then_some(2),
                ),
            )
            .await;
            fence(&shared, &stdin, &mut replies, dir.path()).await;
            if case == "released" {
                send(&shared, lease("release", "release", false, false, None)).await;
                fence(&shared, &stdin, &mut replies, dir.path()).await;
            }
            connection.shutdown(std::net::Shutdown::Both).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while client.next_event().await.is_some() {}
            })
            .await
            .expect("old daemon disconnects");
            if case == "queued-release" {
                send(&shared, lease("release", "release", false, false, None)).await;
                send(&shared, lease("reuse", "acquire", false, false, None)).await;
            }
            let mut next = if case == "reattach" {
                let launch = LifecycleTable::new(1)
                    .admit("lease-handoff", ResumeKind::Attach)
                    .unwrap();
                let mut next = client
                    .reattach(
                        "native".into(),
                        false,
                        tokio::time::Instant::now() + Duration::from_secs(5),
                        launch,
                    )
                    .await
                    .unwrap();
                assigned(&mut next).await;
                next
            } else {
                drop(client);
                attach(dir.path()).await
            };
            let _connection = connections.recv().await.unwrap();
            if case == "held-anchor" {
                // A foreign adapter frame releases the old root intent, but is itself discarded.
                send(&shared, serde_json::json!({"sessionId":"foreign", "update":{
                    "sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"ignored"}}})).await;
                fence(&shared, &stdin, &mut replies, dir.path()).await;
            }
            send(
                &shared,
                lease("renew", "renew", case == "real-work-wakeup", false, None),
            )
            .await;
            fence(&shared, &stdin, &mut replies, dir.path()).await;
            let result = tokio::time::timeout(Duration::from_secs(5), next.reset_session("/new"))
                .await
                .expect("reset gate answers promptly")
                .unwrap();
            assert_eq!(
                matches!(result, ResetSessionOutcome::Reset { .. }),
                expected_reset,
                "{case}: {result:?}"
            );
            if !expected_reset {
                assert!(
                    matches!(result, ResetSessionOutcome::Failed { ref message }
                    if message.contains("work is still in flight")),
                    "{case}: {result:?}"
                );
            }
            drop(next);
            server.abort();
            responder.abort();
            let _ = tokio::join!(server, responder);
        }
    }

    #[test]
    fn established_session_id_is_method_sensitive() {
        let cases = [
            (
                "session/new",
                serde_json::json!({}),
                serde_json::json!({"sessionId": "new-id"}),
                Ok("new-id"),
            ),
            (
                "session/new",
                serde_json::json!({}),
                serde_json::json!({}),
                Err("session/new response missing sessionId"),
            ),
            (
                "session/fork",
                serde_json::json!({"sessionId": "parent-id"}),
                serde_json::json!({"sessionId": "fork-id"}),
                Ok("fork-id"),
            ),
            (
                "session/fork",
                serde_json::json!({"sessionId": "parent-id"}),
                serde_json::json!({}),
                Err("session/fork response missing sessionId"),
            ),
            (
                "session/load",
                serde_json::json!({"sessionId": "existing-id"}),
                serde_json::json!({"configOptions": []}),
                Ok("existing-id"),
            ),
            (
                "session/load",
                serde_json::json!({"sessionId": "existing-id"}),
                serde_json::json!({"sessionId": "existing-id"}),
                Ok("existing-id"),
            ),
            (
                "session/load",
                serde_json::json!({"sessionId": "existing-id"}),
                serde_json::json!({"sessionId": "different-id"}),
                Err("session/load response sessionId did not match request"),
            ),
            (
                "session/load",
                serde_json::json!({}),
                serde_json::json!({}),
                Err("session/load request missing sessionId"),
            ),
            (
                "session/load",
                serde_json::json!({"sessionId": "existing-id"}),
                serde_json::json!({"sessionId": 42}),
                Err("session/load response sessionId was not a string"),
            ),
            (
                "session/load",
                serde_json::json!({"sessionId": "existing-id"}),
                serde_json::json!(null),
                Err("session/load response result was not an object"),
            ),
            (
                "session/resume",
                serde_json::json!({}),
                serde_json::json!({}),
                Err("unsupported session establishment method session/resume"),
            ),
        ];

        for (method, request, result, expected) in cases {
            match (established_session_id(method, &request, &result), expected) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{method}"),
                (Err(actual), Err(expected)) => {
                    assert_eq!(actual["message"], expected, "{method}")
                }
                (actual, expected) => panic!("{method}: got {actual:?}, expected {expected:?}"),
            }
        }
    }

    #[tokio::test]
    async fn prompt_completion_follows_usage_update_and_rejects_agent_marker() {
        let (shared, stdin, _child) = shared_with_stdin().await;
        let attachment_id = shared.begin_attachment().await;
        let id = shared
            .agent_prompt(&stdin, attachment_id, serde_json::json!({"sessionId": "s"}))
            .await
            .expect("prompt written");
        assert!(shared.prompt_requests.lock().await.contains(&id));

        shared
            .deliver_line(
                br#"{"jsonrpc":"2.0","method":"_aoe/prompt_completed","params":{}}"#,
                &stdin,
            )
            .await;
        let usage_update = serde_json::json!({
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
        });
        let line = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": usage_update.clone()
        })
        .to_string();
        shared.deliver_line(line.as_bytes(), &stdin).await;
        let resp = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"stopReason\":\"end_turn\"}}}}\n"
        );
        shared.deliver_line(resp.as_bytes(), &stdin).await;

        assert!(shared.prompt_requests.lock().await.is_empty());
        let mut frames = queued(&shared).await;
        // Every update is stamped, not only a `_meta.aoe.rate_limit` one.
        let ControlBody::Notify { params, .. } = &mut frames[1] else {
            panic!("{frames:?}");
        };
        let stamp = params.as_object_mut().unwrap().remove("_meta").unwrap();
        assert!(stamp[aoe_meta::RECEIVED_AT_META].as_i64() > Some(1_000_000_000_000));
        let usage = ControlBody::Notify {
            method: "session/update".into(),
            params: usage_update,
        };
        assert_eq!(
            frames,
            vec![
                ControlBody::PromptStarted { prompt_req_id: id },
                usage,
                ControlBody::PromptCompleted {
                    prompt_req_id: id,
                    outcome: PromptOutcome::Completed {
                        stop_reason: Some("end_turn".into()),
                    },
                },
            ]
        );
    }

    #[tokio::test]
    async fn prompt_start_precedes_agent_write_and_is_not_replayed() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let attachment_id = shared.begin_attachment().await;
        let stdin_guard = stdin.lock().await;
        let prompt =
            shared.agent_prompt(&stdin, attachment_id, serde_json::json!({"sessionId": "s"}));
        tokio::pin!(prompt);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(prompt.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let frames = queued(&shared).await;
        let [ControlBody::PromptStarted { prompt_req_id }] = frames.as_slice() else {
            panic!(
                "prompt correlation must be queued while the agent write is blocked: {frames:?}"
            );
        };
        drop(stdin_guard);
        assert_eq!(prompt.await, Some(*prompt_req_id));
        let written = read_agent_stdin(&stdin, &mut child).await;
        let request: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(request["id"], *prompt_req_id);
        assert_eq!(request["method"], PROMPT_METHOD);

        shared.disconnect_control(attachment_id, &stdin, "s").await;
        let _new_attachment = shared.begin_attachment().await;
        let response = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{prompt_req_id},\"result\":{{\"stopReason\":\"end_turn\"}}}}\n"
        );
        shared.deliver_line(response.as_bytes(), &stdin).await;
        assert_eq!(
            queued(&shared).await,
            vec![ControlBody::PromptCompleted {
                prompt_req_id: *prompt_req_id,
                outcome: PromptOutcome::Completed {
                    stop_reason: Some("end_turn".into()),
                },
            }],
            "only the durable completion may reach the replacement attachment"
        );
        assert!(shared
            .agent_prompt(&stdin, attachment_id, serde_json::json!({}))
            .await
            .is_none());
        assert!(read_agent_stdin(&stdin, &mut child).await.is_empty());
    }

    /// A daemon adopting the turn gets the `turn_error` the detached one consumed, ahead
    /// of the completion it classifies, also when the detached one got the completion
    /// (#7744). A non-ephemeral frame comes back as a signal-only copy (#7750).
    #[tokio::test]
    async fn adopting_attachment_gets_the_consumed_turn_error_first() {
        for (ephemeral, completion_delivered) in [(true, false), (true, true), (false, false)] {
            let (shared, stdin, _child) = shared_with_stdin().await;
            let first = shared.begin_attachment().await;
            shared.control.lock().await.session_announced = true;
            let id = shared
                .agent_prompt(&stdin, first, serde_json::json!({"sessionId": "s"}))
                .await
                .expect("prompt written");
            let aoe = serde_json::json!({"v": 4, "key": "k", "ephemeral": ephemeral,
                "turn_error": {"kind": "auth_required"}});
            let line = serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "seen"}, "_meta": {"aoe": aoe}}}});
            let reply =
                format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32000,"message":"x"}}}}"#);
            shared
                .deliver_line(line.to_string().as_bytes(), &stdin)
                .await;
            if completion_delivered {
                shared.deliver_line(reply.as_bytes(), &stdin).await;
            }
            while let Some((entry, _)) = shared.next_outbound(first).await {
                shared.commit_outbound(first, entry).await;
            }
            shared.disconnect_control(first, &stdin, "s").await;
            assert!(shared.cached_prompt_completion().await.is_none());
            // An attachment lost before its replay drained leaves no second copy.
            let second = shared.begin_attachment().await;
            shared.disconnect_control(second, &stdin, "s").await;
            shared.begin_attachment().await;
            if !completion_delivered {
                shared.deliver_line(reply.as_bytes(), &stdin).await;
            }

            let frames = queued(&shared).await;
            let case = (ephemeral, completion_delivered);
            let [ControlBody::Notify { params, .. }, ControlBody::PromptCompleted { .. }] =
                &frames[..]
            else {
                panic!("{case:?}: {frames:?}");
            };
            let aoe = &params["update"]["_meta"]["aoe"];
            assert_eq!(
                (&aoe["ephemeral"], &aoe["turn_error"]["kind"]),
                (&true.into(), &"auth_required".into()),
                "{case:?}"
            );
            assert_eq!(
                params["update"]["content"]["text"] == "",
                !ephemeral,
                "{case:?}"
            );
            assert_eq!(shared.control.lock().await.unreplayed_adapter_frames(), 0);
        }
    }

    /// Each window keeps its latest dated and latest undated rejection, any other
    /// report replaces both, and a replayed report carries the runner's receipt time.
    #[tokio::test]
    async fn kept_rate_limits_keep_what_the_daemon_judges_by() {
        use serde_json::{json, Value};
        let limit = |report: &Value| json!({"rate_limit": report});
        let dated = json!({"status": "rejected", "resets_at": "2100-01-01T00:00:00Z"});
        let mut named = dated.clone();
        named["window"] = "".into();
        let undated = json!({"status": "rejected"});
        let allowed = json!({"status": "allowed"});
        let overage = json!({"status": "rejected", "overage": "allowed"});
        let failed = json!({"rate_limit": dated, "turn_error": {"kind": "other"}});
        // Nine windows, each dated then undated: the first goes whole.
        let windows: Vec<Value> = (0..9)
            .flat_map(|n| {
                [&dated, &undated].map(|report| {
                    let mut report = report.clone();
                    report["window"] = n.to_string().into();
                    report
                })
            })
            .collect();
        for (sent, want) in [
            (
                windows.iter().map(limit).collect(),
                windows[2..].iter().collect(),
            ),
            (
                vec![limit(&dated), limit(&undated), limit(&undated)],
                vec![&dated, &undated],
            ),
            (vec![limit(&undated), limit(&named)], vec![&named]),
            (
                vec![limit(&dated), limit(&undated), limit(&allowed)],
                vec![&allowed],
            ),
            (vec![limit(&dated), limit(&overage)], vec![&overage]),
            (
                vec![failed.clone(), limit(&allowed), limit(&undated)],
                vec![&dated, &allowed, &undated],
            ),
            (vec![failed, limit(&undated)], vec![&dated, &undated]),
        ] {
            for ephemeral in [true, false] {
                let (shared, stdin, _child) = shared_with_stdin().await;
                let attachment = shared.begin_attachment().await;
                shared.control.lock().await.session_announced = true;
                shared
                    .agent_prompt(&stdin, attachment, json!({"sessionId": "s"}))
                    .await
                    .expect("prompt written");
                for mut aoe in sent.clone() {
                    aoe["v"] = 4.into();
                    aoe["ephemeral"] = ephemeral.into();
                    let line = json!({"jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": "s", "_meta": {aoe_meta::RECEIVED_AT_META: 1},
                        "update": {"sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": ""}, "_meta": {"aoe": aoe}}}});
                    shared
                        .deliver_line(line.to_string().as_bytes(), &stdin)
                        .await;
                }
                while let Some((entry, _)) = shared.next_outbound(attachment).await {
                    shared.commit_outbound(attachment, entry).await;
                }
                shared.disconnect_control(attachment, &stdin, "s").await;
                shared.begin_attachment().await;

                let frames = queued(&shared).await;
                let replayed: Vec<_> = frames
                    .iter()
                    .filter_map(|frame| match frame {
                        ControlBody::Notify { params, .. } => {
                            let at = params["_meta"][aoe_meta::RECEIVED_AT_META].as_i64();
                            assert!(at > Some(1_000_000_000_000), "{params}");
                            Some(&params["update"]["_meta"]["aoe"]["rate_limit"])
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(replayed, want, "ephemeral {ephemeral}: {sent:?}");
            }
        }
    }

    /// Queue pressure sheds a plain update but not the turn's signal (#7750).
    #[tokio::test]
    async fn queue_pressure_keeps_the_turn_signal() {
        let (shared, stdin, _child) = shared_with_stdin().await;
        let attachment = shared.begin_attachment().await;
        shared
            .agent_prompt(&stdin, attachment, serde_json::json!({"sessionId": "s"}))
            .await
            .expect("prompt written");
        for aoe in [
            serde_json::json!({"v": 4, "key": "a"}),
            serde_json::json!({"v": 4, "key": "b", "ephemeral": true, "turn_error": {"kind": "other"}}),
        ] {
            let line = serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": ""}, "_meta": {"aoe": aoe}}}});
            shared
                .deliver_line(line.to_string().as_bytes(), &stdin)
                .await;
        }
        let mut channel = shared.control.lock().await;
        assert!(!channel.make_room(control_protocol::MAX_CONTROL_QUEUE_BYTES));
        let kinds: Vec<_> = channel.queue.iter().map(|frame| frame.kind).collect();
        assert_eq!(
            kinds,
            [
                QueuedKind::PromptStarted,
                QueuedKind::AdapterFramesShed,
                QueuedKind::TurnSignal
            ]
        );
    }

    #[tokio::test]
    async fn control_disconnect_cancels_reverse_calls_rather_than_replaying() {
        for (method, expect_cancelled) in [
            (PERMISSION_METHOD, true),
            ("fs/write_text_file", false),
            ("terminal/create", false),
        ] {
            let (shared, stdin, mut child) = shared_with_stdin().await;
            let attachment_id = shared.begin_attachment().await;
            let req = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"{method}\",\"params\":{{}}}}\n"
            );
            shared.deliver_line(req.as_bytes(), &stdin).await;
            assert_eq!(shared.pending_server_calls.lock().await.len(), 1);

            shared
                .disconnect_control(attachment_id, &stdin, "s-1")
                .await;

            assert!(
                shared.pending_server_calls.lock().await.is_empty(),
                "{method}: the sweep drains the map"
            );
            assert!(
                !queued(&shared)
                    .await
                    .iter()
                    .any(|frame| matches!(frame, ControlBody::ServerCall { .. })),
                "{method}: the queued call must not survive to be replayed"
            );
            let assert_response = |sent: &serde_json::Value, id: i64| {
                assert_eq!(sent["id"], serde_json::json!(id), "{method}: id is echoed");
                if expect_cancelled {
                    assert_eq!(
                        sent["result"],
                        serde_json::json!({"outcome": {"outcome": "cancelled"}}),
                        "permission gets the semantic cancelled outcome"
                    );
                } else {
                    assert_eq!(
                        sent["error"]["code"],
                        serde_json::json!(control_protocol::DAEMON_GONE),
                        "{method}: gets a method-agnostic error"
                    );
                }
            };
            let written = read_agent_stdin(&stdin, &mut child).await;
            let sent: serde_json::Value =
                serde_json::from_str(written.trim()).expect("a response line was written");
            assert_response(&sent, 42);

            let late = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":43,\"method\":\"{method}\",\"params\":{{}}}}\n"
            );
            shared.deliver_line(late.as_bytes(), &stdin).await;
            assert!(shared.pending_server_calls.lock().await.is_empty());
            assert!(!queued(&shared)
                .await
                .iter()
                .any(|frame| matches!(frame, ControlBody::ServerCall { .. })));
            let written = read_agent_stdin(&stdin, &mut child).await;
            let sent: serde_json::Value =
                serde_json::from_str(written.trim()).expect("a detached response line was written");
            assert_response(&sent, 43);
        }
    }

    #[test]
    fn queue_budget_sheds_notifications_and_preserves_correlations() {
        let wire = |len| Arc::<[u8]>::from(vec![0; len]);
        let mut channel = ControlChannel::default();
        let push = |channel: &mut ControlChannel, kind, len| {
            channel.push(DeliveryScope::Persistent, kind, wire(len), 0, None)
        };
        push(&mut channel, QueuedKind::AgentReply, 16);
        push(&mut channel, QueuedKind::Notify, 8);
        push(&mut channel, QueuedKind::Notify, 8);
        push(&mut channel, QueuedKind::PromptCompleted, 16);

        assert!(channel.make_room(control_protocol::MAX_CONTROL_QUEUE_BYTES - 32));
        assert_eq!(channel.queued_bytes, 32);
        assert_eq!(channel.queue.len(), 2);
        assert!(channel
            .queue
            .iter()
            .all(|frame| frame.kind != QueuedKind::Notify));
        assert!(
            !channel.make_room(control_protocol::MAX_CONTROL_QUEUE_BYTES - 31),
            "correlation frames must apply backpressure rather than be evicted"
        );
    }

    /// The replay barrier follows the updates an agent sent before its session reply,
    /// which itself goes out first; an agent cannot forge it (#4016).
    #[tokio::test]
    async fn established_session_barrier_follows_its_replay() {
        let (shared, stdin, _child) = shared_with_stdin().await;
        let attachment = shared.begin_attachment().await;
        for line in [
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"text":"replayed"}}"#,
            r#"{"jsonrpc":"2.0","method":"_aoe/session_replayed","params":{}}"#,
        ] {
            shared.deliver_line(line.as_bytes(), &stdin).await;
        }
        let ready = ControlBody::SessionReady {
            acp_session_id: "s".into(),
            result: serde_json::json!({}),
            adapter_frames: 0,
            turn_signals_kept: true,
            wakeup_leases: None,
        };
        shared
            .enqueue_handshake(attachment, ready.clone(), true)
            .await;

        let mut sent = Vec::new();
        while let Some((id, wire)) = shared.next_outbound(attachment).await {
            sent.push(serde_json::from_slice::<ControlBody>(&wire[4..]).unwrap());
            shared.commit_outbound(attachment, id).await;
        }
        let notify = |method: &str, params| ControlBody::Notify {
            method: method.into(),
            params,
        };
        assert_eq!(
            sent,
            [
                ready,
                notify("session/update", serde_json::json!({"text":"replayed"})),
                notify("_aoe/session_replayed", serde_json::json!({})),
            ]
        );
    }

    #[tokio::test]
    async fn outbound_frame_remains_queued_until_write_commit() {
        let shared = RunnerShared::new(None);
        shared
            .enqueue(
                DeliveryScope::Persistent,
                QueuedKind::PromptCompleted,
                ControlBody::PromptCompleted {
                    prompt_req_id: 7,
                    outcome: PromptOutcome::Aborted,
                },
            )
            .await;
        let first_attachment = shared.begin_attachment().await;
        // A live completion arises in an established, announced session; the detached
        // backlog is otherwise held until SessionReady.
        shared.control.lock().await.session_announced = true;
        let (entry_id, first_wire) = shared
            .next_outbound(first_attachment)
            .await
            .expect("leased frame");

        shared.release_outbound(entry_id).await;
        let second_attachment = shared.begin_attachment().await;
        shared.control.lock().await.session_announced = true;
        let (retried_id, retried_wire) = shared
            .next_outbound(second_attachment)
            .await
            .expect("frame survives cancelled writer");
        assert_eq!(retried_id, entry_id);
        assert_eq!(retried_wire, first_wire);

        shared.commit_outbound(second_attachment, retried_id).await;
        let channel = shared.control.lock().await;
        assert!(channel.queue.is_empty());
        assert_eq!(channel.queued_bytes, 0);
    }

    #[tokio::test]
    async fn disconnect_purges_scoped_frames_and_late_forward_responses() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let old_attachment = shared.begin_attachment().await;
        assert!(
            shared
                .enqueue(
                    DeliveryScope::Attachment(old_attachment),
                    QueuedKind::Handshake,
                    ControlBody::Initialized {
                        result: serde_json::json!({}),
                    },
                )
                .await
        );
        shared
            .issue_agent_call(
                &stdin,
                old_attachment,
                9,
                "session/set_mode",
                serde_json::json!({}),
            )
            .await;
        let written = read_agent_stdin(&stdin, &mut child).await;
        let request: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
        let request_id = request["id"].as_i64().unwrap();

        shared.disconnect_control(old_attachment, &stdin, "s").await;
        let _new_attachment = shared.begin_attachment().await;
        assert!(
            !shared
                .enqueue(
                    DeliveryScope::Attachment(old_attachment),
                    QueuedKind::Handshake,
                    ControlBody::Initialized {
                        result: serde_json::json!({"stale": true}),
                    },
                )
                .await
        );
        let response = format!("{{\"jsonrpc\":\"2.0\",\"id\":{request_id},\"result\":{{}}}}\n");
        shared.deliver_line(response.as_bytes(), &stdin).await;

        assert!(shared.pending_agent_calls.lock().await.is_empty());
        assert!(queued(&shared).await.is_empty());
    }

    #[tokio::test]
    async fn detached_reset_response_refreshes_session_without_replaying_result() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let old_attachment = shared.begin_attachment().await;
        shared.handshake.lock().await.session = Some((
            "old-session".into(),
            serde_json::json!({"sessionId": "old-session"}),
        ));
        shared
            .issue_agent_call(
                &stdin,
                old_attachment,
                77,
                "session/new",
                serde_json::json!({"cwd": "/tmp"}),
            )
            .await;
        let written = read_agent_stdin(&stdin, &mut child).await;
        let sent: serde_json::Value =
            serde_json::from_str(written.trim()).expect("request written");
        assert_eq!(sent["method"], "session/new");
        let req_id = sent["id"].as_i64().expect("runner allocated a numeric id");

        shared
            .disconnect_control(old_attachment, &stdin, "session")
            .await;
        let _new_attachment = shared.begin_attachment().await;
        let resp = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"result\":{{\"sessionId\":\"new-session\"}}}}\n"
        );
        shared.deliver_line(resp.as_bytes(), &stdin).await;

        assert!(
            queued(&shared).await.is_empty(),
            "the detached daemon's AgentResult must not reach its replacement"
        );
        assert_eq!(
            shared.acp_session_id().await.as_deref(),
            Some("new-session"),
            "the runner cache must follow the completed reset across reattach"
        );
    }

    #[tokio::test]
    async fn duplicate_answer_for_a_resolved_call_is_dropped() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let attachment_id = shared.begin_attachment().await;
        let req = br#"{"jsonrpc":"2.0","id":3,"method":"fs/read_text_file","params":{}}
"#;
        shared.deliver_line(req, &stdin).await;
        let call_id = *shared
            .pending_server_calls
            .lock()
            .await
            .keys()
            .next()
            .expect("tracked");

        shared
            .resolve_server_call(
                &stdin,
                attachment_id,
                call_id,
                Ok(serde_json::json!({"content": "x"})),
                "s",
            )
            .await;
        shared
            .resolve_server_call(
                &stdin,
                attachment_id,
                call_id,
                Ok(serde_json::json!({"content": "y"})),
                "s",
            )
            .await;
        let written = read_agent_stdin(&stdin, &mut child).await;
        assert_eq!(
            written.trim().lines().count(),
            1,
            "exactly one response reached the agent: {written}"
        );
    }
}
