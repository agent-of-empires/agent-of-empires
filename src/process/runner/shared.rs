//! State shared by the control accept loop and the agent stdout fanout: the bounded
//! daemon-bound queue, request correlation, and the runner-owned ACP handshake.

use super::jsonrpc::{
    parse_agent_call_outcome, parse_native_message, parse_prompt_outcome, NativeMessage,
};
use crate::acp::aoe_meta;
use crate::acp::aoe_meta::lease::{LeaseNamespace, LeaseTable, MAX_RECOVERY_ID_BYTES};
use crate::acp::aoe_meta::ordering::{order_key, ArrivalOrder, OrderKey};
use crate::acp::control_protocol::{
    self, AgentErrorOrigin, ControlBody, HandshakeFailure, HandshakeFailureOrigin,
    NativeChannelAvailability, NativeChannelLossCause, NativeChannelLostMarker,
    NativeReplayDelivery, PromptCompletedMarker, SessionReplayed,
};
use crate::acp::establishment::{
    EstablishmentAttempt, EstablishmentBlockReason, EstablishmentPostimage,
    NativeEstablishmentOutcome, NativeEstablishmentReceipt,
};
use crate::process::worker_registry;
use agent_client_protocol::JsonRpcMessage;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWrite;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

#[cfg(any(test, debug_assertions))]
#[path = "../../../tests/integration/common/managed_runner.rs"]
pub mod managed_runner;

#[derive(Clone, Copy)]
enum NativeCallbackWritePurpose {
    Decision,
    ProtocolRefusal,
}

#[derive(Clone)]
enum NativeWriteScope {
    Pending(Arc<EstablishmentAttempt>),
    Applied {
        attempt: Arc<EstablishmentAttempt>,
        postimage: Arc<EstablishmentPostimage>,
    },
    Operation {
        receipt: Arc<NativeEstablishmentReceipt>,
        permission: Arc<crate::acp::establishment::NativeOperationPermission>,
    },
    Callback {
        attempt: Arc<EstablishmentAttempt>,
        context: Arc<crate::acp::establishment::NativeRequestContext>,
        call_id: u64,
        purpose: NativeCallbackWritePurpose,
    },
}

#[derive(Clone)]
struct NativeWriteAuthority {
    scope: NativeWriteScope,
    fence: Arc<crate::session::NativeInputFence>,
    owner: crate::acp::runner_lifecycle::RunnerIdentity,
    request_scope: crate::acp::establishment::NativeRequestScope,
    attachment: Option<u64>,
}

impl NativeWriteAuthority {
    fn attempt(&self) -> &EstablishmentAttempt {
        match &self.scope {
            NativeWriteScope::Pending(attempt)
            | NativeWriteScope::Applied { attempt, .. }
            | NativeWriteScope::Callback { attempt, .. } => attempt,
            NativeWriteScope::Operation { receipt, .. } => &receipt.attempt,
        }
    }

    fn callback(&self) -> Option<(u64, &Arc<crate::acp::establishment::NativeRequestContext>)> {
        match &self.scope {
            NativeWriteScope::Callback {
                call_id, context, ..
            } => Some((*call_id, context)),
            _ => None,
        }
    }

    fn callback_decision(&self) -> Option<&crate::acp::establishment::NativeRequestContext> {
        match &self.scope {
            NativeWriteScope::Callback {
                context,
                purpose: NativeCallbackWritePurpose::Decision,
                ..
            } => Some(context),
            _ => None,
        }
    }

    fn registry_matches(
        &self,
        registry: &worker_registry::RegistryGuard<'_>,
    ) -> anyhow::Result<bool> {
        let record = registry.record()?.ok_or(crate::session::SessionGone)?;
        Ok(self.owner.birth_fingerprint.is_some()
            && self.owner.pid == std::process::id()
            && registry.stop()?.is_none()
            && record.session_id == self.attempt().session_id
            && record.source_profile.as_deref() == Some(self.attempt().profile.as_str())
            && crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record) == self.owner)
    }

    fn matches(&self, row: &crate::session::Instance) -> bool {
        if row.ensure_startable().is_err() || !row.is_structured() || row.terminal_handoff.is_some()
        {
            return false;
        }
        match &self.scope {
            NativeWriteScope::Pending(attempt) => {
                matches!(&row.acp_establishment,
                Some(crate::acp::establishment::AcpEstablishment::Pending {
                    attempt: current,
                    dispatch: Some(dispatch),
                }) if current.as_ref() == attempt.as_ref()
                    && match dispatch {
                        crate::acp::establishment::EstablishmentDispatch::MayHaveIssued => true,
                        crate::acp::establishment::EstablishmentDispatch::MayHaveIssuedBy(owner) =>
                            *owner == self.owner,
                        crate::acp::establishment::EstablishmentDispatch::Unissued => false,
                    })
                    && attempt.allows_effects()
                    && attempt.destination.matches(row)
            }
            NativeWriteScope::Applied { postimage, .. } => {
                postimage.choice.matches(row)
                    && row.acp_establishment
                        == Some(crate::acp::establishment::AcpEstablishment::Applied {
                            attempt_id: postimage.attempt_id,
                        })
            }
            NativeWriteScope::Operation { permission, .. } => {
                permission.session.generation == row.lifecycle_generation
                    && permission.session.postimage.choice.matches(row)
                    && row.acp_establishment
                        == Some(crate::acp::establishment::AcpEstablishment::Applied {
                            attempt_id: permission.session.postimage.attempt_id,
                        })
            }
            NativeWriteScope::Callback { .. } => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeWriteOutcome {
    Written,
    Refused,
    Lost,
}

enum NativeWriteWait {
    Native,
    Registry,
    Callback,
    Ticket,
}

#[derive(Debug, Clone, Copy)]
enum EstablishmentWait {
    Handshake,
    Channel,
    Callbacks,
    Native,
    Registry,
}

struct LiveFreshPredecessor {
    cache: NativeSessionCache,
    history_fence: Option<Arc<crate::session::NativeInputFence>>,
    callback_original: Option<Arc<crate::acp::establishment::NativeCallbackOriginal>>,
    replay: Option<NativeReplayAccount>,
    autonomous_latest: Option<control_protocol::NativeAutonomousStamp>,
    autonomous: Option<Arc<control_protocol::NativeAutonomousSnapshot>>,
    autonomous_bytes: usize,
}

enum EstablishmentAdmission {
    Installed {
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        fence: Arc<crate::session::NativeInputFence>,
        scope: crate::acp::establishment::NativeRequestScope,
        predecessor: Option<LiveFreshPredecessor>,
    },
    Wait {
        reason: EstablishmentWait,
        previous: Option<NativeSessionCache>,
        store: Option<crate::session::ExecutionBinding>,
    },
}

enum NativeRequestFailure {
    NotIssued,
    OutcomeUnknown,
}

pub(super) struct RunnerShared {
    pub(super) control: Mutex<ControlChannel>,
    pub(super) control_wake: tokio::sync::Notify,
    pub(super) control_space: tokio::sync::Notify,
    /// Connection-bound frames and correlations are purged by this id on disconnect.
    pub(super) next_attachment_id: AtomicU64,
    pub(super) handshake: Mutex<RunnerHandshake>,
    /// Serializes handshake round trips without blocking stdout fanout.
    pub(super) handshake_gate: Mutex<()>,
    pub(super) next_req_id: AtomicI64,
    pub(super) pending_server_calls: Mutex<HashMap<u64, PendingServerCall>>,
    pub(super) next_call_id: AtomicU64,
    pub(super) registry_owner: Option<(String, u32)>,
    pub(super) transcript_cli_agent: Option<String>,
    /// A durability failure makes further runner state unsafe to expose.
    pub(super) fatal: AtomicBool,
    pub(super) fatal_wake: tokio::sync::Notify,
    native_channel: std::sync::Mutex<NativeChannelState>,
    native_changed: tokio::sync::Notify,
    native_dispatch_finished: tokio::sync::Notify,
    #[cfg(any(test, debug_assertions))]
    test_producer: std::sync::Mutex<Option<managed_runner::ProducerProbe>>,
    #[cfg(test)]
    test_native_registry_wait: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

pub(super) struct PendingServerCall {
    pub(super) agent_id: serde_json::Value,
    pub(super) method: String,
    pub(super) attachment_id: u64,
    authority: Option<NativeWriteAuthority>,
    resolving: bool,
}

enum NativeReplyTarget {
    Handshake(tokio::sync::oneshot::Sender<HandshakeResponse>),
    Prompt,
    Agent { call_id: u64, attachment_id: u64 },
}

struct NativePendingCall {
    target: NativeReplyTarget,
    scope: crate::acp::establishment::NativeRequestScope,
    receipt: Option<Arc<NativeEstablishmentReceipt>>,
    write: NativeWriteProgress,
    window: Option<NativePromptWindow>,
}

struct NativePromptWindow {
    id: crate::acp::protocol::AcpPromptWindowId,
    uncertain_output: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeWriteProgress {
    Pending,
    Prefix(usize),
    Complete,
}

/// Cancellation never turns an unterminated physical request into a reusable
/// native stream. Fully accepted originals remain pending until response/EOF.
struct NativePendingRegistration<'a> {
    shared: &'a RunnerShared,
    id: i64,
}

impl Drop for NativePendingRegistration<'_> {
    fn drop(&mut self) {
        let partial = {
            let mut native = self
                .shared
                .native_channel
                .lock()
                .expect("native channel lock");
            match native.calls.get(&self.id).map(|call| call.write) {
                Some(NativeWriteProgress::Pending) => {
                    native.calls.remove(&self.id);
                    false
                }
                Some(NativeWriteProgress::Prefix(_)) => true,
                Some(NativeWriteProgress::Complete) | None => false,
            }
        };
        if partial {
            self.shared
                .observe_native_loss(NativeChannelLossCause::WriteFailed);
        }
    }
}

/// A handshake response whose following stdout dispatch waits for publication.
pub(super) struct HandshakeResponse {
    pub(super) value: serde_json::Value,
    pub release: tokio::sync::oneshot::Sender<()>,
}

#[derive(Default)]
struct NativeChannelState {
    loss: Option<NativeChannelLossCause>,
    dispatching: bool,
    active_attachment: Option<u64>,
    /// These are the actual pending RPC records, not a second window registry.
    calls: HashMap<i64, NativePendingCall>,
    /// Immutable original custody for synchronous, pre-await ingress capture.
    receipt: Option<Arc<NativeEstablishmentReceipt>>,
    history_fence: Option<Arc<crate::session::NativeInputFence>>,
    postimage: Option<Arc<EstablishmentPostimage>>,
    /// Only this original's actual collector may fill its callback postimage.
    callback_original: Option<Arc<crate::acp::establishment::NativeCallbackOriginal>>,
    autonomous_negotiated: bool,
    autonomous_ordinal: u64,
    autonomous_latest: Option<control_protocol::NativeAutonomousStamp>,
}

impl NativeChannelState {
    fn autonomous_stamp(
        &mut self,
        phase: control_protocol::NativeAutonomousPhase,
        notification: &control_protocol::NativeAutonomousNotification,
    ) -> Option<control_protocol::NativeAutonomousStamp> {
        use control_protocol::NativeAutonomousPhase;
        let stamp = match (phase, self.autonomous_latest) {
            (NativeAutonomousPhase::Started, Some(previous))
                if previous.run_id == notification.run_id
                    && previous.source == notification.source
                    && previous.phase == NativeAutonomousPhase::Started =>
            {
                previous
            }
            (NativeAutonomousPhase::Started, previous) => {
                if previous.is_some_and(|previous| {
                    previous.phase == NativeAutonomousPhase::Started
                        || previous.run_id == notification.run_id
                }) {
                    return None;
                }
                self.autonomous_ordinal = self.autonomous_ordinal.checked_add(1)?;
                control_protocol::NativeAutonomousStamp {
                    run_id: notification.run_id,
                    ordinal: self.autonomous_ordinal,
                    source: notification.source,
                    phase,
                }
            }
            (NativeAutonomousPhase::Ended, Some(previous))
                if previous.run_id == notification.run_id
                    && previous.source == notification.source =>
            {
                control_protocol::NativeAutonomousStamp { phase, ..previous }
            }
            _ => return None,
        };
        self.autonomous_latest = Some(stamp);
        Some(stamp)
    }
}

/// Record runner receipt before authority checks or queue admission can block.
fn stamp_received_at(params: &mut serde_json::Value) {
    if aoe_meta::session_update_of(params).is_none() {
        return;
    }
    let meta = match params {
        serde_json::Value::Array(fields) => {
            if fields.len() < 3 {
                fields.resize(3, serde_json::Value::Null);
            }
            &mut fields[2]
        }
        fields => &mut fields["_meta"],
    };
    if !meta.is_object() {
        *meta = serde_json::json!({});
    }
    meta[aoe_meta::RECEIVED_AT_META] = crate::time::Timestamp::now().as_millis().into();
}

/// At most one entry per rate-limit window, plus one for the turn error.
const MAX_KEPT_TURN_SIGNALS: usize = 8;

struct TurnSignals {
    key: Option<OrderKey>,
    window_id: crate::acp::protocol::AcpPromptWindowId,
    turn_error: bool,
    rate_limit: Option<(String, bool)>,
    wire: Arc<[u8]>,
}

impl TurnSignals {
    fn supersedes(&self, older: &Self) -> bool {
        self.window_id == older.window_id
            && (!older.turn_error || self.turn_error)
            && older.rate_limit.as_ref().is_none_or(|(window, undated)| {
                self.rate_limit
                    .as_ref()
                    .is_some_and(|(new_window, new_undated)| {
                        new_window == window && (!new_undated || *undated)
                    })
            })
    }

    async fn from_notification(
        params: &serde_json::Value,
        evidence: control_protocol::NativeNotifyEvidence,
        handshake: &Mutex<RunnerHandshake>,
    ) -> Option<Self> {
        use crate::acp::protocol::AcpPromptObservation;
        let AcpPromptObservation::Written { window_id } = evidence.prompt_observation? else {
            return None;
        };
        evidence.physical_source?;
        let update = aoe_meta::session_update_of(params)?;
        let aoe = update.pointer("/_meta/aoe")?;
        let turn_error = !aoe["turn_error"].is_null();
        let limit = &aoe["rate_limit"];
        let rate_limit = (!limit.is_null()).then(|| {
            let window = limit["window"].as_str().unwrap_or_default().to_owned();
            let undated = limit["status"] == "rejected"
                && limit["overage"] != "allowed"
                && limit["resets_at"].is_null();
            (window, undated)
        });
        if !turn_error && rate_limit.is_none() {
            return None;
        }
        if aoe["ephemeral"] != true {
            let handshake = handshake.lock().await;
            let handles = handshake
                .initialized
                .as_ref()
                .and_then(|result| result.pointer("/_meta/aoe/proxy/handles"))
                .and_then(serde_json::Value::as_array);
            if handles.is_some_and(|handles| !handles.iter().any(|p| p == "ephemeral")) {
                return None;
            }
        }

        // Do not replay conversation content or mint new evidence or ordinals.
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
        let session = params
            .get("sessionId")
            .or_else(|| params.get(0))?
            .as_str()?;
        let mut replay_params = serde_json::json!({"sessionId": session, "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": ""},
            "_meta": {"aoe": copy},
        }});
        if let Some(at) = params
            .get("_meta")
            .or_else(|| params.get(2))
            .and_then(|meta| meta.get(aoe_meta::RECEIVED_AT_META))
        {
            replay_params["_meta"] = serde_json::json!({ aoe_meta::RECEIVED_AT_META: at });
        }
        let wire = control_protocol::encode_frame(&ControlBody::Notify {
            method: "session/update".into(),
            params: replay_params,
            replay: None,
            evidence: control_protocol::NativeNotifyEvidence {
                physical_source: evidence.physical_source,
                prompt_observation: evidence.prompt_observation,
                ..Default::default()
            },
        })
        .ok()?
        .into();
        Some(Self {
            key: aoe["key"].as_str().map(order_key),
            window_id,
            turn_error,
            rate_limit,
            wire,
        })
    }
}

struct KeptTurnSignal {
    signals: TurnSignals,
    adapter_frames: u64,
}

struct NativeIngressFrame {
    notification: Option<(String, serde_json::Value)>,
    request: Option<(serde_json::Value, String, serde_json::Value)>,
    response: Option<(i64, NativePendingCall, serde_json::Value)>,
    evidence: control_protocol::NativeNotifyEvidence,
    callback_authority: Option<NativeWriteAuthority>,
}

/// There is one stdout dispatcher. Its accepted message may finish publication
/// after a concurrent stdin failure, but unrelated commands cannot borrow it.
struct NativeDispatch<'a>(&'a RunnerShared);

impl Drop for NativeDispatch<'_> {
    fn drop(&mut self) {
        self.0
            .native_channel
            .lock()
            .expect("native channel lock")
            .dispatching = false;
        self.0.native_dispatch_finished.notify_waiters();
        self.0.control_wake.notify_one();
    }
}

#[derive(Default)]
pub(super) struct RunnerHandshake {
    pub(super) initialized: Option<serde_json::Value>,
    pub(super) session: Option<NativeSessionCache>,
}

#[derive(Clone)]
pub(super) struct NativeSessionCache {
    pub(super) receipt: Arc<NativeEstablishmentReceipt>,
    /// None means issued with an unknown result. It never grants a second RPC.
    pub(super) result: Option<Result<Arc<serde_json::Value>, Arc<serde_json::Value>>>,
    pub(super) postimage: Option<Arc<EstablishmentPostimage>>,
    failure_origin: HandshakeFailureOrigin,
    local_failure: Option<Arc<HandshakeFailure>>,
    unknown: Arc<serde_json::Value>,
    collector_finished: bool,
}

impl NativeSessionCache {
    fn accepts_live_fresh(
        &self,
        attempt: &EstablishmentAttempt,
        store: Option<&crate::session::ExecutionBinding>,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> bool {
        use crate::acp::establishment::{AuthorityPhase, EstablishmentOrigin, EstablishmentTarget};
        let Some(postimage) = self.postimage.as_ref() else {
            return false;
        };
        self.collector_finished
            && self.local_failure.is_none()
            && matches!(&self.result, Some(Ok(_)))
            && self.receipt.owner == owner
            && self.receipt.replay.closed
            && !self.receipt.replay.lost
            && self.receipt.session_id().is_some()
            && self.receipt.same_store(store)
            && postimage.attempt_id == self.receipt.attempt.id
            && attempt.id != self.receipt.attempt.id
            && attempt.origin == EstablishmentOrigin::LiveFresh
            && attempt.target == EstablishmentTarget::New
            && attempt.producer.is_some()
            && attempt.profile == self.receipt.attempt.profile
            && attempt.session_id == self.receipt.attempt.session_id
            && attempt.created_at == self.receipt.attempt.created_at
            && attempt.source_context == attempt.context
            && attempt.preimage == postimage.choice
            && attempt.preimage.authority.is_some_and(|authority| {
                authority.id == self.receipt.attempt.id
                    && authority.phase == AuthorityPhase::Applied
            })
    }

    pub(super) fn frame(
        &self,
        native_channel: NativeChannelAvailability,
        original_delivery: bool,
    ) -> ControlBody {
        match &self.result {
            Some(Ok(result)) => ControlBody::SessionReady {
                acp_session_id: self
                    .receipt
                    .session_id()
                    .expect("successful native result has a correlated identity")
                    .to_owned(),
                result: Arc::clone(result),
                native_channel,
                receipt: Arc::clone(&self.receipt),
                postimage: self.postimage.clone(),
                original_delivery,
                delivery: NativeReplayDelivery::original(self.receipt.replay),
                local_failure: self.local_failure.clone(),
                // Filled in under the queue lock at admission.
                adapter_frames: 0,
                turn_signals_kept: false,
                wakeup_leases: Vec::new(),
                wakeup_lease_order: None,
            },
            outcome => ControlBody::EstablishmentFailed {
                receipt: Arc::clone(&self.receipt),
                error: match outcome {
                    Some(Err(error)) => Arc::clone(error),
                    _ => Arc::clone(&self.unknown),
                },
                origin: self.failure_origin,
                original_delivery,
                delivery: NativeReplayDelivery::original(self.receipt.replay),
            },
        }
    }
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
    PromptCompleted(i64),
    Handshake,
    ServerCall,
    ServerCallSettled,
    AgentReply,
    // Not `Notify`: shedding it would leave the daemon's session/load waiting.
    SessionReplayed,
    /// Stands for adapter frames shed from the queue; never itself shed.
    AdapterFramesShed,
    NativeLoss,
    AutonomousLifecycle,
    TurnSignal,
    TurnReplay,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativePublication {
    Work,
    Dispatch,
    CachedReceipt,
    ReverseSettlement,
}

pub(super) struct QueuedControl {
    pub(super) id: u64,
    pub(super) scope: DeliveryScope,
    pub(super) kind: QueuedKind,
    pub(super) wire: Arc<[u8]>,
    replay: Option<control_protocol::NativeReplayFrame>,
    /// Adapter frames the daemon numbers on receiving this entry: 1 for an
    /// unanchored `session/update`, the shed count for a marker.
    pub(super) adapter_frames: u64,
    turn_signals: Option<TurnSignals>,
    lease_arrival: Option<LeaseArrival>,
}

struct LeaseArrival {
    session: OrderKey,
    source: Option<crate::acp::state::NativePhysicalSource>,
    key: OrderKey,
    anchor: Option<u64>,
    observation: Option<control_protocol::LeaseObservation>,
}

impl LeaseArrival {
    fn from_update(
        params: &serde_json::Value,
        source: Option<crate::acp::state::NativePhysicalSource>,
        live: bool,
    ) -> Option<Self> {
        let session = params
            .get("sessionId")
            .or_else(|| params.get(0))?
            .as_str()?;
        let envelope = aoe_meta::from_update_value(aoe_meta::session_update_of(params)?).ok()??;
        Some(Self {
            session: order_key(session),
            source,
            key: order_key(&envelope.key),
            anchor: envelope.after_adapter_sequence,
            observation: envelope
                .lease
                .filter(|lease| live && lease.id.len() <= MAX_RECOVERY_ID_BYTES)
                .map(|lease| control_protocol::LeaseObservation {
                    lease,
                    wakeup: envelope.wakeup.is_some(),
                }),
        })
    }
}

#[derive(Default)]
pub(super) struct ControlChannel {
    pub(super) queue: VecDeque<QueuedControl>,
    pub(super) queued_bytes: usize,
    pub(super) active_attachment: Option<u64>,
    pub(super) session_announced: bool,
    /// Transport ordering only: the SDK has received its original scope or result.
    pub(super) callbacks_announced: bool,
    pub(super) next_entry_id: u64,
    pub(super) in_flight: Option<u64>,
    pub(super) last_prompt_completion: Option<Arc<[u8]>>,
    kept_turn_signals: Vec<KeptTurnSignal>,
    kept_turn_bytes: usize,
    /// Every adapter frame observed, including those represented by shed markers.
    pub(super) adapter_frames: u64,
    /// The explicit leases of the named conversation, kept for the wakeup-only
    /// marks a reattaching daemon needs.
    leases: (String, LeaseTable),
    lease_order: ArrivalOrder<Option<control_protocol::LeaseObservation>>,
    lease_source: Option<crate::acp::state::NativePhysicalSource>,
    /// Updates and shed counts already written to the current attachment.
    attachment_adapter_frames: u64,
    prompt_head: Option<control_protocol::NativePromptHead>,
    native_loss: Option<QueuedControl>,
    native_loss_delivered: Option<u64>,
    replay: Option<NativeReplayAccount>,
    // The failed Fresh replay barrier is still sent, but is no longer the
    // selected session's history after a definite refusal.
    refused_fresh_replay: Option<NativeReplayAccount>,
    autonomous: Option<Arc<control_protocol::NativeAutonomousSnapshot>>,
    autonomous_bytes: usize,
}

struct NativeReplayAccount {
    attempt_id: crate::acp::establishment::AttemptId,
    notifications: u64,
    open: bool,
    lost: bool,
}

// Leave room for a tail marker if a full queue cannot accept an adapter update.
const MAX_SHED_MARKER_BYTES: usize =
    4 + br#"{"kind":"adapter_frames_shed","count":18446744073709551615}"#.len();

impl ControlChannel {
    fn observe_lease(&mut self, arrival: Option<LeaseArrival>, adapter_frames: u64, now_ms: i64) {
        let released = if let Some(arrival) = arrival
            .filter(|a| a.source == self.lease_source && a.session == order_key(&self.leases.0))
        {
            match self.lease_order.arrive_keyed(
                Some(arrival.key),
                arrival.anchor,
                arrival.observation,
            ) {
                Ok(released) => released,
                // The daemon loses primitive integration at the same hold limit.
                Err(_) => {
                    self.lease_order.session_reset();
                    self.leases.1.clear();
                    return;
                }
            }
        } else {
            self.lease_order.skip_frames(adapter_frames)
        };
        for observation in released.into_iter().flatten() {
            let ops = [(LeaseNamespace::Explicit, observation.lease)];
            if let Ok(was_open) = self.leases.1.apply_all(&ops, now_ms) {
                self.leases
                    .1
                    .classify(&ops[0].1, observation.wakeup, was_open[0]);
            }
        }
    }

    fn replay_delivery(&self, receipt: &NativeEstablishmentReceipt) -> NativeReplayDelivery {
        let mut delivery = NativeReplayDelivery {
            after: receipt.replay.notifications,
            through: receipt.replay.notifications,
            lost: receipt.replay.lost,
        };
        let mut previous: Option<u64> = None;
        for frame in self.queue.iter().filter_map(|entry| entry.replay) {
            if frame.attempt_id != receipt.attempt.id {
                continue;
            }
            if let Some(ordinal) = previous {
                if ordinal.checked_add(1) != Some(frame.ordinal) {
                    delivery.lost = true;
                }
            } else if let Some(after) = frame.ordinal.checked_sub(1) {
                delivery.after = after;
            } else {
                delivery.lost = true;
            }
            previous = Some(frame.ordinal);
        }
        if previous.is_some_and(|ordinal| ordinal != delivery.through)
            || self
                .replay
                .iter()
                .chain(&self.refused_fresh_replay)
                .all(|account| {
                    account.attempt_id != receipt.attempt.id
                        || account.notifications != delivery.through
                        || account.open
                        || account.lost
                })
        {
            delivery.lost = true;
        }
        delivery
    }

    fn refresh_handshake_accounting(&mut self, body: &mut ControlBody) -> bool {
        let (receipt, delivery, baseline_changed) = match body {
            ControlBody::SessionReady {
                acp_session_id,
                receipt,
                delivery,
                adapter_frames,
                turn_signals_kept,
                wakeup_leases,
                wakeup_lease_order,
                ..
            } => {
                let baseline = self.unreplayed_adapter_frames();
                let kept = !self.kept_turn_signals.is_empty();
                let changed = *adapter_frames != baseline || *turn_signals_kept != kept;
                *adapter_frames = baseline;
                *turn_signals_kept = kept;
                let (session, leases) = &mut self.leases;
                let source = crate::acp::state::NativePhysicalSource::from_receipt(receipt);
                if session != acp_session_id || self.lease_source != source {
                    leases.clear();
                    self.lease_order.session_reset();
                    session.clone_from(acp_session_id);
                    self.lease_source = source;
                }
                let mut marks = leases.wakeup_only_ids();
                marks.sort_unstable();
                let mut order = self.lease_order.snapshot(Clone::clone);
                // These synthetic turn signals must be delivered again.
                order.seen.retain(|key| {
                    !self
                        .kept_turn_signals
                        .iter()
                        .any(|entry| entry.signals.key.as_ref() == Some(key))
                });
                let stale = *wakeup_leases != marks || wakeup_lease_order.as_ref() != Some(&order);
                *wakeup_leases = marks;
                *wakeup_lease_order = Some(order);
                (receipt, delivery, changed || stale)
            }
            ControlBody::EstablishmentFailed {
                receipt, delivery, ..
            } => (receipt, delivery, false),
            _ => return false,
        };
        if !receipt.replay.closed {
            return baseline_changed;
        }
        let replay = self.replay_delivery(receipt);
        let changed = *delivery != replay;
        *delivery = replay;
        changed || baseline_changed
    }

    fn unprotect_superseded_turn_signals(&mut self, signals: &TurnSignals) {
        for frame in &mut self.queue {
            if frame.kind == QueuedKind::TurnSignal
                && self.in_flight != Some(frame.id)
                && frame
                    .turn_signals
                    .as_ref()
                    .is_some_and(|older| signals.supersedes(older))
            {
                self.queued_bytes -= frame.turn_signals.take().expect("checked above").wire.len();
                frame.kind = QueuedKind::Notify;
            }
        }
    }

    fn keep_turn_signal(&mut self, signals: TurnSignals, adapter_frames: u64) {
        if !self
            .prompt_head
            .as_ref()
            .is_some_and(|head| head.window_id == signals.window_id)
        {
            return;
        }
        self.kept_turn_signals.retain(|older| {
            if signals.supersedes(&older.signals) {
                self.kept_turn_bytes -= older.signals.wire.len();
                false
            } else {
                true
            }
        });
        self.kept_turn_bytes += signals.wire.len();
        self.kept_turn_signals.push(KeptTurnSignal {
            signals,
            adapter_frames,
        });

        let mut windows = Vec::new();
        let mut error = None;
        for entry in &self.kept_turn_signals {
            let window = entry.signals.rate_limit.as_ref().map(|(window, _)| window);
            if let Some(window) = window {
                windows.retain(|kept| *kept != window);
                windows.push(window);
            }
            if entry.signals.turn_error {
                error = Some(window);
            }
        }
        if windows.len() + usize::from(error.is_some()) > MAX_KEPT_TURN_SIGNALS {
            let stale = windows
                .into_iter()
                .find(|&window| Some(window) != error.flatten())
                .expect("at least two rate-limit windows above the retention bound")
                .clone();
            self.kept_turn_signals.retain(|entry| {
                if entry
                    .signals
                    .rate_limit
                    .as_ref()
                    .is_some_and(|(window, _)| *window == stale)
                {
                    self.kept_turn_bytes -= entry.signals.wire.len();
                    false
                } else {
                    true
                }
            });
        }
    }

    fn drop_turn_replay(&mut self, renumber: bool) {
        let mut index = 0;
        while let Some(frame) = self.queue.get(index) {
            if frame.kind != QueuedKind::TurnReplay || self.in_flight == Some(frame.id) {
                index += 1;
                continue;
            }
            let frame = self.remove_at(index);
            if renumber && frame.adapter_frames != 0 {
                self.record_shed(index, frame.scope, frame.adapter_frames);
            }
        }
    }

    fn reset_turn_replay(&mut self) {
        self.drop_turn_replay(self.active_attachment.is_some());
        for frame in &mut self.queue {
            if let Some(signals) = frame.turn_signals.take() {
                self.queued_bytes -= signals.wire.len();
                frame.kind = QueuedKind::Notify;
            }
        }
        self.kept_turn_signals.clear();
        self.kept_turn_bytes = 0;
        self.last_prompt_completion = None;
    }

    fn prepend_turn_replay(&mut self) {
        self.drop_turn_replay(false);
        if self.kept_turn_signals.is_empty() {
            return;
        }
        let frames = self
            .kept_turn_signals
            .iter()
            .map(|entry| (&entry.signals.wire, entry.adapter_frames))
            .chain(self.last_prompt_completion.as_ref().map(|wire| (wire, 0)));
        for (wire, adapter_frames) in frames.rev() {
            let id = self.next_entry_id;
            self.next_entry_id = id.wrapping_add(1);
            // The retained wire is already budgeted in kept_turn_bytes or
            // last_prompt_completion, and the queue only holds another Arc.
            self.queue.push_front(QueuedControl {
                id,
                scope: DeliveryScope::Persistent,
                kind: QueuedKind::TurnReplay,
                wire: Arc::clone(wire),
                replay: None,
                adapter_frames,
                turn_signals: None,
                lease_arrival: None,
            });
        }
    }

    pub(super) fn remove_at(&mut self, index: usize) -> QueuedControl {
        let frame = self.queue.remove(index).expect("queue index exists");
        if frame.kind != QueuedKind::TurnReplay {
            self.queued_bytes -= frame.wire.len()
                + frame
                    .turn_signals
                    .as_ref()
                    .map_or(0, |signals| signals.wire.len());
        }
        frame
    }

    pub(super) fn make_room(&mut self, kind: QueuedKind, incoming_bytes: usize) -> bool {
        let is_management =
            |kind| matches!(kind, QueuedKind::Handshake | QueuedKind::SessionReplayed);
        let management = is_management(kind);
        let bootstrap_slots = control_protocol::CONTROL_BOOTSTRAP_RESERVED_FRAMES;
        let frame_limit = control_protocol::MAX_CONTROL_QUEUE_FRAMES
            + if management { bootstrap_slots } else { 0 };
        // Account for the next attachment's replay even while detached. Replay
        // copies already prepended to the queue occupy their slots there.
        let unqueued_turn_frames = if self.kept_turn_signals.is_empty() {
            0
        } else {
            let retained =
                self.kept_turn_signals.len() + usize::from(self.last_prompt_completion.is_some());
            let enqueued = self
                .queue
                .iter()
                .take_while(|frame| frame.kind == QueuedKind::TurnReplay)
                .count();
            retained.saturating_sub(enqueued)
        };
        let mut management_slots_full = None;
        let mut scan_from = 0;
        loop {
            let frames_full = self.queue.len() + unqueued_turn_frames >= frame_limit;
            let bytes_full = self
                .queued_bytes
                .saturating_add(incoming_bytes)
                .saturating_add(
                    self.last_prompt_completion
                        .as_ref()
                        .map_or(0, |wire| wire.len()),
                )
                .saturating_add(self.autonomous_bytes)
                .saturating_add(self.kept_turn_bytes)
                > control_protocol::MAX_CONTROL_QUEUE_BYTES
                    - control_protocol::MAX_NATIVE_LOSS_FRAME_BYTES
                    - MAX_SHED_MARKER_BYTES;
            if !frames_full && !bytes_full {
                return true;
            }
            // Announced identity lets actual writes drain the immutable backlog.
            if self.active_attachment.is_some() && self.session_announced {
                return false;
            }
            // A bootstrap reply cannot wait behind persistent notifications
            // gated on that reply. But do not shed those notifications to make
            // more bootstrap slots when queued management can already drain.
            if management
                && frames_full
                && *management_slots_full.get_or_insert_with(|| {
                    self.queue
                        .iter()
                        .filter(|frame| is_management(frame.kind))
                        .nth(bootstrap_slots - 1)
                        .is_some()
                })
            {
                return false;
            }
            let sheddable = |frame: &QueuedControl| {
                frame.kind == QueuedKind::Notify && self.in_flight != Some(frame.id)
            };
            let Some((index, _)) =
                self.queue
                    .iter()
                    .enumerate()
                    .skip(scan_from)
                    .find(|&(index, frame)| {
                        sheddable(frame)
                            && (bytes_full || self.shedding_reclaims_slot(index, frame, sheddable))
                    })
            else {
                return false;
            };
            scan_from = index.saturating_sub(1);
            let removed = self.remove_at(index);
            if let Some(frame) = removed.replay {
                if let Some(replay) = self
                    .replay
                    .iter_mut()
                    .chain(&mut self.refused_fresh_replay)
                    .find(|replay| replay.attempt_id == frame.attempt_id)
                {
                    replay.lost = true;
                }
            }
            if removed.adapter_frames != 0 {
                self.record_shed(index, removed.scope, removed.adapter_frames);
            }
        }
    }

    fn shed_marker_matches(&self, index: usize, scope: DeliveryScope) -> bool {
        self.queue.get(index).is_some_and(|frame| {
            frame.kind == QueuedKind::AdapterFramesShed
                && frame.scope == scope
                && self.in_flight != Some(frame.id)
        })
    }

    fn shedding_reclaims_slot(
        &self,
        index: usize,
        frame: &QueuedControl,
        sheddable: impl Fn(&QueuedControl) -> bool,
    ) -> bool {
        // Replacing an isolated adapter notification with a marker does not
        // free a slot; only shed it for bytes or if the count can be merged.
        frame.adapter_frames == 0
            || index
                .checked_sub(1)
                .is_some_and(|i| self.shed_marker_matches(i, frame.scope))
            || self.shed_marker_matches(index + 1, frame.scope)
            || self.queue.get(index + 1).is_some_and(|next| {
                next.adapter_frames != 0 && next.scope == frame.scope && sheddable(next)
            })
    }

    /// Credit shed adapter frames to a marker at `index`, where they sat, so
    /// the daemon counts them in order.
    fn record_shed(&mut self, index: usize, scope: DeliveryScope, count: u64) {
        let Some(target) = index
            .checked_sub(1)
            .filter(|&i| self.shed_marker_matches(i, scope))
            .or_else(|| self.shed_marker_matches(index, scope).then_some(index))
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
                    replay: None,
                    wire,
                    adapter_frames: count,
                    turn_signals: None,
                    lease_arrival: None,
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

    fn count_adapter_frame(&mut self) {
        self.adapter_frames += 1;
        #[cfg(debug_assertions)]
        if let Some(path) = std::env::var_os("AOE_E2E_ADAPTER_FRAMES_FILE") {
            let staged = std::path::Path::new(&path).with_extension("staged");
            std::fs::write(&staged, self.adapter_frames.to_string())
                .and_then(|()| std::fs::rename(&staged, &path))
                .expect("publish e2e adapter frame count");
        }
    }

    /// The tail marker may borrow a replay slot if all ordinary slots are full.
    /// Credit an adapter frame dropped before admission, after the tail.
    fn record_dropped_adapter_frame(&mut self, scope: DeliveryScope) {
        self.count_adapter_frame();
        self.record_shed(self.queue.len(), scope, 1);
    }

    /// Adapter frames absent from this attachment's stream: exclude queued
    /// entries and anything it has already read before SessionReady.
    pub(super) fn unreplayed_adapter_frames(&self) -> u64 {
        let queued: u64 = self.queue.iter().map(|f| f.adapter_frames).sum();
        self.adapter_frames - queued - self.attachment_adapter_frames
    }

    pub(super) fn push(&mut self, scope: DeliveryScope, kind: QueuedKind, wire: Arc<[u8]>) {
        self.push_projected(scope, kind, wire, None, 0);
    }

    fn push_projected(
        &mut self,
        scope: DeliveryScope,
        kind: QueuedKind,
        wire: Arc<[u8]>,
        replay: Option<control_protocol::NativeReplayFrame>,
        adapter_frames: u64,
    ) {
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.wrapping_add(1);
        self.queued_bytes += wire.len();
        self.queue.push_back(QueuedControl {
            id,
            scope,
            kind,
            wire,
            replay,
            adapter_frames,
            turn_signals: None,
            lease_arrival: None,
        });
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
            self.attachment_adapter_frames = 0;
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
            control: Mutex::new(ControlChannel::default()),
            control_wake: tokio::sync::Notify::new(),
            control_space: tokio::sync::Notify::new(),
            next_attachment_id: AtomicU64::new(1),
            handshake: Mutex::new(RunnerHandshake::default()),
            handshake_gate: Mutex::new(()),
            next_req_id: AtomicI64::new(RUNNER_REQUEST_ID_BASE),
            pending_server_calls: Mutex::new(HashMap::new()),
            next_call_id: AtomicU64::new(1),
            registry_owner,
            transcript_cli_agent: None,
            fatal: AtomicBool::new(false),
            fatal_wake: tokio::sync::Notify::new(),
            native_channel: std::sync::Mutex::new(NativeChannelState::default()),
            native_changed: tokio::sync::Notify::new(),
            native_dispatch_finished: tokio::sync::Notify::new(),
            #[cfg(any(test, debug_assertions))]
            test_producer: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_native_registry_wait: std::sync::Mutex::new(None),
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) fn test_record_producer(&self, event: impl FnOnce() -> serde_json::Value) {
        if let Some(probe) = self.test_producer.lock().unwrap().as_mut() {
            probe.push(event());
        }
    }

    #[cfg(any(test, debug_assertions))]
    fn test_capture_original_prompt(
        &self,
        attachment: u64,
        params: &serde_json::Value,
        scope: &crate::acp::establishment::NativeRequestScope,
    ) {
        if let Some(probe) = self.test_producer.lock().unwrap().as_mut() {
            if probe.original.is_none() {
                probe.original = Some(managed_runner::ObservedOriginalPrompt {
                    attachment,
                    params: params.clone(),
                    scope: scope.clone(),
                });
            }
            probe.push(serde_json::json!({
                "stage": "admitted",
                "attachment": attachment,
                "params": params,
                "scope": scope,
            }));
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

    pub(super) fn native_loss(&self) -> Option<NativeChannelLossCause> {
        self.native_channel
            .lock()
            .expect("native channel lock")
            .loss
    }

    pub(super) fn native_availability(&self) -> NativeChannelAvailability {
        match self.native_loss() {
            Some(cause) => NativeChannelAvailability::Unavailable { cause },
            None => NativeChannelAvailability::Available,
        }
    }

    /// First loss closes native admission synchronously. No async queue or
    /// ordinary backlog is needed to retain the observation.
    pub(super) fn observe_native_loss(&self, cause: NativeChannelLossCause) {
        let mut native = self.native_channel.lock().expect("native channel lock");
        if native.loss.is_some() {
            return;
        }
        native.loss = Some(cause);
        drop(native);
        self.native_changed.notify_waiters();
        self.control_space.notify_waiters();
        self.control_wake.notify_one();
    }

    pub(super) async fn wait_native_loss(&self) -> NativeChannelLossCause {
        loop {
            let changed = self.native_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(cause) = self.native_loss() {
                return cause;
            }
            changed.await;
        }
    }

    /// A reaped Native still owns its queued Original output.
    pub(super) async fn wait_native_delivery(&self) {
        if self.next_attachment_id.load(Ordering::Relaxed) == 1 {
            return;
        }
        self.wait_native_loss().await;
        self.wait_native_dispatch().await;
        loop {
            let delivered = self.control_space.notified();
            tokio::pin!(delivered);
            delivered.as_mut().enable();
            let channel = self.control.lock().await;
            if channel.queue.is_empty()
                && channel.in_flight.is_none()
                && channel.native_loss_delivered.is_some()
            {
                return;
            }
            drop(channel);
            delivered.await;
        }
    }

    async fn wait_native_dispatch(&self) {
        loop {
            let finished = self.native_dispatch_finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if !self
                .native_channel
                .lock()
                .expect("native channel lock")
                .dispatching
            {
                return;
            }
            finished.await;
        }
    }

    fn begin_native_dispatch(&self) -> Option<NativeDispatch<'_>> {
        let mut native = self.native_channel.lock().expect("native channel lock");
        if native.loss.is_some() {
            return None;
        }
        debug_assert!(!native.dispatching, "stdout has one dispatcher");
        native.dispatching = true;
        Some(NativeDispatch(self))
    }

    /// Internal retirement only: dropping correlations does not invent a peer
    /// error, permission decision, aborted prompt, or process-exit observation.
    pub(super) async fn retire_native_waiters(&self) {
        self.wait_native_loss().await;
        self.wait_native_dispatch().await;
        self.native_channel
            .lock()
            .expect("native channel lock")
            .calls
            .clear();
        self.pending_server_calls.lock().await.clear();
    }
    fn capture_native_frame(&self, line: &[u8]) -> NativeIngressFrame {
        let (notification, request, response_value) = match parse_native_message(line) {
            Some(NativeMessage::Notification { method, mut params }) => {
                if method == "session/update" {
                    stamp_received_at(&mut params);
                }
                (Some((method, params)), None, None)
            }
            Some(NativeMessage::Request {
                agent_id,
                method,
                params,
            }) => (None, Some((agent_id, method, params)), None),
            Some(NativeMessage::Response { id, value }) => (None, None, Some((id, value))),
            None => (None, None, None),
        };
        let update = notification.as_ref().and_then(|(method, params)| {
            (method == "session/update")
                .then_some(params)
                .and_then(|params| params.get("update").or_else(|| params.get(1)))
        });
        let update_kind = update
            .and_then(|update| update.get("sessionUpdate"))
            .and_then(serde_json::Value::as_str);
        let autonomous = notification.as_ref().and_then(|(method, params)| {
            let phase = control_protocol::NativeAutonomousPhase::from_method(method)?;
            let notification: control_protocol::NativeAutonomousNotification =
                serde_json::from_value(params.clone()).ok()?;
            notification.validate(phase).ok()?;
            Some((phase, notification))
        });
        let is_content = matches!(
            update_kind,
            Some(
                "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "tool_call"
                    | "tool_call_update"
                    | "plan"
            )
        );
        let session_metadata = autonomous.is_some()
            || matches!(
                update_kind,
                Some(
                    "usage_update"
                        | "config_option_update"
                        | "current_mode_update"
                        | "available_commands_update"
                )
            );
        let mut needs_session = matches!(
            update_kind,
            Some(
                "usage_update"
                    | "config_option_update"
                    | "tool_call"
                    | "tool_call_update"
                    | "current_mode_update"
                    | "available_commands_update"
                    | "session_info_update"
            )
        ) || update
            .is_some_and(crate::acp::acp_client::native_compaction_cue)
            || notification
                .as_ref()
                .is_some_and(|(method, _)| method == crate::acp::state::AUTH_STATUS_UPDATE_METHOD)
            || autonomous.is_some()
            || request.is_some();
        let resource_start = update_kind == Some("tool_call_update")
            && notification
                .as_ref()
                .and_then(|(_, params)| params.get("update").or_else(|| params.get(1)))
                .is_some_and(|update| {
                    crate::acp::acp_client::native_resource_start_cue(update).is_some()
                });
        let reported_session = notification
            .as_ref()
            .map(|(_, params)| params)
            .or_else(|| request.as_ref().map(|(_, _, params)| params))
            .and_then(|params| params.get("sessionId").or_else(|| params.get(0)))
            .and_then(serde_json::Value::as_str);
        let decision_request = request.as_ref().is_some_and(|(_, method, _)| {
            matches!(
                method.as_str(),
                "session/request_permission" | "elicitation/create"
            )
        });
        let idle_content = matches!(
            update_kind,
            Some("agent_message_chunk" | "agent_thought_chunk" | "plan")
        );
        let source = if needs_session || resource_start || idle_content {
            let native = self.native_channel.lock().expect("native channel lock");
            // Ordinary Written-prompt text stays on the history fast path.
            // Legacy autonomous work needs a stamp captured at frame ingress,
            // not a current receipt retrofitted by the daemon after replay.
            if idle_content
                && native.postimage.is_some()
                && !native.autonomous_negotiated
                && !native.calls.values().any(|call| {
                    call.window.is_some() && call.write == NativeWriteProgress::Complete
                })
            {
                needs_session = true;
            }
            native
                .receipt
                .as_ref()
                .filter(|receipt| {
                    (needs_session || resource_start)
                        && (receipt.session_id().is_some_and(|sid| {
                            decision_request
                                || reported_session.is_none_or(|reported| reported == sid)
                        }) || (request.is_some()
                            && receipt.session_id().is_none()
                            && native.calls.values().any(|call| {
                                call.write == NativeWriteProgress::Complete
                                    && matches!(&call.target, NativeReplyTarget::Handshake(_))
                                    && call
                                        .receipt
                                        .as_ref()
                                        .is_some_and(|original| Arc::ptr_eq(original, receipt))
                                    && call.scope.origin(Some(receipt))
                                        == crate::acp::state::NativeEventOrigin::owned_attempt(
                                            &receipt.attempt,
                                            Some(receipt.owner),
                                        )
                            })))
                })
                .zip(native.history_fence.as_ref())
                .map(|(receipt, fence)| {
                    (
                        Arc::clone(receipt),
                        Arc::clone(fence),
                        native.postimage.clone(),
                    )
                })
        } else {
            None
        };
        let original_io = request.as_ref().is_some_and(|(_, method, _)| {
            method.starts_with("fs/") || method.starts_with("terminal/")
        });
        // Original I/O takes its effect guards outside the stdout reader.
        let held =
            source
                .as_ref()
                .filter(|_| !original_io)
                .and_then(|(receipt, fence, postimage)| {
                    let capture = || {
                        let (physical, stamps) = fence
                    .lock_original_history_project(|row, storage| {
                        // Select purpose from the checked durable phase, never
                        // from failure to reconstruct Current authorization.
                        if matches!(
                            row.acp_establishment,
                            Some(crate::acp::establishment::AcpEstablishment::Pending { .. })
                        ) {
                            let original_callback = request.as_ref().is_some_and(|(_, method, _)| {
                                matches!(
                                    method.as_str(),
                                    "session/request_permission" | "elicitation/create"
                                )
                            });
                            let resolved_metadata = session_metadata
                                && receipt.replay.closed
                                && !receipt.replay.lost
                                && receipt.session_id().is_some()
                                && receipt.session_id() == reported_session
                                && postimage.as_deref().is_some_and(|postimage| {
                                    receipt
                                        .postimage(receipt.attempt.context)
                                        .is_ok_and(|expected| &expected == postimage)
                                });
                            anyhow::ensure!(
                                original_callback || resolved_metadata,
                                crate::acp::establishment::EstablishmentRefusal::Unconfirmed
                            );
                            crate::acp::establishment::OriginalRequestStamp::capture(
                                receipt,
                                row,
                                storage,
                                if decision_request && receipt.session_id().is_some() {
                                    receipt.session_id()
                                } else {
                                    reported_session
                                },
                            )
                            .map(|stamp| (None, Some(stamp)))
                        } else {
                            let postimage = postimage.as_deref().ok_or(
                                crate::acp::establishment::EstablishmentRefusal::Unconfirmed,
                            )?;
                            crate::acp::establishment::NativeSessionPermission::capture_stamp(
                                receipt, postimage, row, storage,
                            )
                            .map(|stamp| (Some(stamp), None))
                        }
                    })
                    .ok()??;
                        let registry = loop {
                            if let Some(registry) =
                                worker_registry::try_registry_lock(&receipt.attempt.session_id)
                                    .ok()?
                            {
                                break registry;
                            }
                            #[cfg(test)]
                            if let Some(waiting) =
                                self.test_native_registry_wait.lock().unwrap().take()
                            {
                                _ = waiting.send(());
                            }
                            // Keep the selected phase and stamps under lifecycle exclusion.
                            drop(
                                worker_registry::acquire_registry_lock(&receipt.attempt.session_id)
                                    .ok()?,
                            );
                        };
                        crate::acp::establishment::NativeSessionPermission::check_stamp_owner(
                            receipt, &registry,
                        )
                        .ok()?;
                        Some((physical, registry, stamps))
                    };
                    // Framing precedes queue admission. Written prompt content does
                    // not enter this blocking check just to prove idle activity.
                    match tokio::runtime::Handle::try_current()
                        .map(|handle| handle.runtime_flavor())
                    {
                        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => {
                            tokio::task::block_in_place(capture)
                        }
                        _ => capture(),
                    }
                });
        let mut native = self.native_channel.lock().expect("native channel lock");
        let source_current = source.as_ref().is_some_and(|(receipt, fence, postimage)| {
            native.loss.is_none()
                && native
                    .receipt
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, receipt))
                && native
                    .history_fence
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, fence))
                && match (&native.postimage, postimage) {
                    (Some(current), Some(captured)) => Arc::ptr_eq(current, captured),
                    (None, None) => true,
                    _ => false,
                }
        });
        let captured_stamp = source_current
            .then(|| held.as_ref().and_then(|(_, _, stamps)| stamps.0))
            .flatten();
        let session_stamp = needs_session.then_some(captured_stamp).flatten();
        let resource_start_stamp = resource_start.then_some(captured_stamp).flatten();
        let original_request_stamp = source_current
            .then(|| held.as_ref().and_then(|(_, _, stamps)| stamps.1))
            .flatten();
        let callback_original = source_current
            .then(|| native.callback_original.clone())
            .flatten();
        let physical_receipt = if request.is_some() {
            source
                .as_ref()
                .filter(|(receipt, _, _)| source_current && !receipt.replay.lost)
                .map(|(receipt, _, _)| receipt.as_ref())
        } else {
            native.receipt.as_deref()
        };
        let physical_source = native
            .loss
            .is_none()
            .then(|| {
                physical_receipt.and_then(crate::acp::state::NativePhysicalSource::from_receipt)
            })
            .flatten();
        let mut first_window = None;
        let mut windows = 0;
        let mut first_child_window = None;
        let mut child_windows = 0;
        let may_be_child_update = notification
            .as_ref()
            .is_some_and(|(method, _)| method == "session/update")
            && reported_session.is_some()
            && physical_source.is_some();
        let available = native.loss.is_none();
        for call in native.calls.values_mut() {
            if !available || call.write != NativeWriteProgress::Complete {
                continue;
            }
            let Some(receipt) = call.receipt.as_ref() else {
                continue;
            };
            if call.scope.origin(Some(receipt)).is_none() {
                continue;
            }
            let Some(window) = call.window.as_mut() else {
                continue;
            };
            if reported_session.is_none() || receipt.session_id() != reported_session {
                if may_be_child_update
                    && receipt.session_id().is_some()
                    && crate::acp::state::NativePhysicalSource::from_receipt(receipt)
                        == physical_source
                {
                    child_windows += 1;
                    first_child_window.get_or_insert(window.id);
                }
                continue;
            }
            windows += 1;
            first_window.get_or_insert(window.id);
            if is_content {
                window.uncertain_output = true;
            }
        }
        let prompt_observation = reported_session.map(|_| match windows {
            0 => crate::acp::protocol::AcpPromptObservation::NoWrittenPrompt,
            1 => crate::acp::protocol::AcpPromptObservation::Written {
                window_id: first_window.expect("one qualified written original"),
            },
            _ => crate::acp::protocol::AcpPromptObservation::Ambiguous,
        });
        let autonomous_expected = native.autonomous_negotiated
            && source_current
            && (session_stamp.is_some() || original_request_stamp.is_some());
        let autonomous_stamp = autonomous
            .as_ref()
            .filter(|_| autonomous_expected)
            .and_then(|(phase, notification)| native.autonomous_stamp(*phase, notification));
        let autonomous_conflict =
            autonomous.is_some() && autonomous_expected && autonomous_stamp.is_none();
        let response = response_value
            .and_then(|(id, value)| native.calls.remove(&id).map(|call| (id, call, value)));
        let premature = response
            .as_ref()
            .is_some_and(|(_, call, _)| call.write != NativeWriteProgress::Complete);
        drop(native);
        drop(held);
        let observed_parent = source
            .as_ref()
            .and_then(|(receipt, _, _)| receipt.session_id().map(Arc::from));
        let callback_authority = request
            .as_ref()
            .filter(|(_, method, _)| {
                matches!(
                    method.as_str(),
                    "session/request_permission" | "elicitation/create"
                ) && (session_stamp.is_some() || original_request_stamp.is_some())
            })
            .and_then(|_| {
                let (receipt, fence, _) = source.as_ref()?;
                let context = crate::acp::establishment::NativeRequestContext::callback(
                    callback_original?,
                    session_stamp,
                    original_request_stamp,
                    observed_parent,
                    reported_session.map(Arc::from),
                )
                .ok()?;
                Some(NativeWriteAuthority {
                    scope: NativeWriteScope::Callback {
                        attempt: Arc::clone(&receipt.attempt),
                        context: Arc::new(context),
                        call_id: 0,
                        purpose: NativeCallbackWritePurpose::Decision,
                    },
                    fence: Arc::clone(fence),
                    owner: receipt.owner,
                    request_scope: crate::acp::establishment::NativeRequestScope::Observation,
                    attachment: None,
                })
            });
        if autonomous_conflict {
            self.observe_native_loss(NativeChannelLossCause::ProtocolEnded);
        }
        if premature {
            self.observe_native_loss(NativeChannelLossCause::ProtocolEnded);
        }
        NativeIngressFrame {
            notification,
            request,
            response: response.filter(|_| !premature),
            callback_authority,
            evidence: control_protocol::NativeNotifyEvidence {
                physical_source,
                session_stamp,
                original_request_stamp,
                resource_start_stamp,
                prompt_observation,
                child_prompt_window_id: first_child_window.filter(|_| child_windows == 1),
                autonomous: autonomous_stamp,
            },
        }
    }

    pub(super) fn deliver_line<'a>(
        &'a self,
        line: &'a [u8],
        agent_stdin: &'a Mutex<tokio::process::ChildStdin>,
    ) -> impl std::future::Future<Output = ()> + Send + 'a {
        let dispatch = self.begin_native_dispatch();
        let captured = dispatch.as_ref().map(|_| self.capture_native_frame(line));
        async move {
            let Some(_dispatch) = dispatch else {
                return;
            };
            self.deliver_captured(agent_stdin, captured.expect("accepted native frame"))
                .await;
        }
    }

    async fn deliver_captured(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        captured: NativeIngressFrame,
    ) {
        let NativeIngressFrame {
            notification,
            request,
            response,
            callback_authority,
            evidence,
        } = captured;
        if let Some((id, pending, value)) = response {
            match pending.target {
                NativeReplyTarget::Handshake(tx) => {
                    let (release, released) = tokio::sync::oneshot::channel();
                    if tx.send(HandshakeResponse { value, release }).is_ok() {
                        // Original handshake publication precedes the next callback.
                        _ = released.await;
                    }
                }
                NativeReplyTarget::Prompt => match parse_prompt_outcome(value) {
                    Ok(outcome) => {
                        let completion = pending
                            .scope
                            .origin(pending.receipt.as_deref())
                            .zip(pending.window)
                            .zip(pending.receipt)
                            .map(|((origin, window), receipt)| {
                                Box::new(control_protocol::NativePromptCompletionEvidence {
                                    origin,
                                    prompt_req_id: id,
                                    scope: pending.scope,
                                    receipt,
                                    window_id: window.id,
                                    uncertain_output: window.uncertain_output,
                                })
                            });
                        self.enqueue_native(
                            DeliveryScope::Persistent,
                            QueuedKind::PromptCompleted(id),
                            ControlBody::PromptCompleted {
                                prompt_req_id: id,
                                outcome,
                                evidence: completion,
                            },
                            NativePublication::Dispatch,
                        )
                        .await;
                    }
                    Err(_) => self.observe_native_loss(NativeChannelLossCause::ProtocolEnded),
                },
                NativeReplyTarget::Agent {
                    call_id,
                    attachment_id,
                } => {
                    let frame = match parse_agent_call_outcome(value) {
                        Ok(Ok(result)) => ControlBody::AgentResult { call_id, result },
                        Ok(Err(error)) => ControlBody::AgentError {
                            call_id,
                            error,
                            origin: AgentErrorOrigin::Adapter,
                        },
                        Err(_) => {
                            self.observe_native_loss(NativeChannelLossCause::ProtocolEnded);
                            return;
                        }
                    };
                    self.enqueue_native(
                        DeliveryScope::Attachment(attachment_id),
                        QueuedKind::AgentReply,
                        frame,
                        NativePublication::Dispatch,
                    )
                    .await;
                }
            }
            return;
        }

        if let Some((agent_id, method, params)) = request {
            self.forward_server_call(
                agent_id,
                method,
                params,
                agent_stdin,
                evidence,
                callback_authority,
            )
            .await;
            return;
        }

        if let Some((method, params)) = notification {
            if SessionReplayed::matches_method(&method)
                || PromptCompletedMarker::matches_method(&method)
                || NativeChannelLostMarker::matches_method(&method)
                || method == "_aoe/adapter_frames_shed"
                || method == control_protocol::NATIVE_AUTONOMOUS_SNAPSHOT_METHOD
            {
                return;
            }
            let replay = {
                let mut channel = self.control.lock().await;
                let replay = channel
                    .replay
                    .as_mut()
                    .filter(|replay| replay.open)
                    .and_then(|replay| match replay.notifications.checked_add(1) {
                        Some(ordinal) => {
                            replay.notifications = ordinal;
                            Some(control_protocol::NativeReplayFrame {
                                attempt_id: replay.attempt_id,
                                ordinal,
                            })
                        }
                        None => {
                            replay.lost = true;
                            None
                        }
                    });
                replay
            };
            let kind = if control_protocol::NativeAutonomousPhase::from_method(&method).is_some() {
                QueuedKind::AutonomousLifecycle
            } else {
                QueuedKind::Notify
            };
            let enqueued = self
                .enqueue_native(
                    DeliveryScope::Persistent,
                    kind,
                    ControlBody::Notify {
                        method,
                        params,
                        replay,
                        evidence,
                    },
                    NativePublication::Dispatch,
                )
                .await;
            if !enqueued {
                let mut channel = self.control.lock().await;
                if let Some(account) = channel.replay.as_mut().filter(|account| {
                    replay.is_some_and(|frame| frame.attempt_id == account.attempt_id)
                }) {
                    account.lost = true;
                }
            }
        }
    }

    async fn forward_server_call(
        &self,
        agent_id: serde_json::Value,
        method: String,
        params: serde_json::Value,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        evidence: control_protocol::NativeNotifyEvidence,
        mut authority: Option<NativeWriteAuthority>,
    ) {
        let Some(attachment_id) = self.control.lock().await.active_attachment else {
            self.answer_agent(
                agent_stdin,
                &agent_id,
                disconnected_server_call_outcome(&method),
            )
            .await;
            return;
        };
        let session_scoped = control_protocol::session_scoped_callback(&method, &params);
        if session_scoped {
            loop {
                let changed = self.control_space.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let usable = match self.handshake.lock().await.session.as_ref() {
                    Some(cache) => match &cache.result {
                        // A pending constructor can itself depend on this callback.
                        None => break,
                        Some(result) => result.is_ok(),
                    },
                    None => false,
                };
                if !usable {
                    self.answer_agent(
                        agent_stdin,
                        &agent_id,
                        Err(control_protocol::JsonRpcError::new(
                            -32602,
                            "the original native callback scope is unavailable",
                        )),
                    )
                    .await;
                    return;
                }
                {
                    let channel = self.control.lock().await;
                    if channel.active_attachment != Some(attachment_id)
                        || channel.callbacks_announced
                        || self.native_loss().is_some()
                    {
                        break;
                    }
                }
                // Closed results precede their following callbacks in the shim.
                changed.await;
            }
        }
        if self.native_loss().is_some() {
            return;
        }
        let call_id = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        if let Some(authority) = &mut authority {
            authority.attachment = Some(attachment_id);
            let NativeWriteScope::Callback {
                call_id: ticket, ..
            } = &mut authority.scope
            else {
                unreachable!("only frozen callbacks accompany reverse requests");
            };
            *ticket = call_id;
        }
        let body = ControlBody::ServerCall {
            call_id,
            method: method.clone(),
            params,
            evidence,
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
        if self.native_loss().is_some() {
            return;
        }
        if pending.len() >= MAX_OUTSTANDING_REQUESTS
            || !channel.make_room(QueuedKind::ServerCall, wire.len())
        {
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
                authority,
                resolving: false,
            },
        );
        channel.push(
            DeliveryScope::Attachment(attachment_id),
            QueuedKind::ServerCall,
            wire,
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
        self.answer_agent_scoped(agent_stdin, agent_id, outcome, None)
            .await
    }

    async fn answer_agent_scoped(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        agent_id: &serde_json::Value,
        outcome: Result<serde_json::Value, control_protocol::JsonRpcError>,
        authority: Option<&NativeWriteAuthority>,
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
        match authority {
            Some(authority) => {
                self.write_agent_line_scoped(agent_stdin, &response, Some(authority))
                    .await
                    == NativeWriteOutcome::Written
            }
            None => self.write_agent_line(agent_stdin, &response).await,
        }
    }

    /// False requires closing this attachment: its terminal settlement could not queue.
    pub(super) async fn resolve_server_call(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        call_id: u64,
        outcome: Result<serde_json::Value, control_protocol::JsonRpcError>,
        session_id: &str,
    ) -> bool {
        let pending = {
            let mut pending = self.pending_server_calls.lock().await;
            match pending.get_mut(&call_id) {
                Some(call) if call.attachment_id == attachment_id && !call.resolving => {
                    call.resolving = true;
                    Some((
                        call.agent_id.clone(),
                        call.method.clone(),
                        call.authority.clone(),
                    ))
                }
                _ => None,
            }
        };
        let Some((agent_id, method, mut authority)) = pending else {
            debug!(
                target: "acp.runner",
                session = %session_id,
                call_id,
                "ignoring answer for an unknown or detached reverse call"
            );
            return true;
        };
        let human_decision = matches!(
            method.as_str(),
            "session/request_permission" | "elicitation/create"
        );
        if outcome.is_err() {
            if let Some(NativeWriteAuthority {
                scope: NativeWriteScope::Callback { purpose, .. },
                ..
            }) = &mut authority
            {
                // Refusal retains the exact physical ticket and attachment, not decision authority.
                *purpose = NativeCallbackWritePurpose::ProtocolRefusal;
            }
        }
        let written = if human_decision && authority.is_none() && outcome.is_ok() {
            false
        } else {
            self.answer_agent_scoped(agent_stdin, &agent_id, outcome, authority.as_ref())
                .await
        };
        self.pending_server_calls.lock().await.remove(&call_id);
        self.control_space.notify_waiters();
        if !written {
            warn!(
                target: "acp.runner",
                session = %session_id,
                call_id,
                method = %method,
                "agent stdin write failed answering a reverse call"
            );
        }
        // Release daemon callback custody only after the actual write attempt ends.
        // This reports settlement, not successful delivery or decision authority.
        self.enqueue_native(
            DeliveryScope::Attachment(attachment_id),
            QueuedKind::ServerCallSettled,
            ControlBody::ServerCallSettled { call_id },
            NativePublication::ReverseSettlement,
        )
        .await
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
            channel.purge_attachment(attachment_id);
            drained
        };
        self.control_space.notify_waiters();
        if self.native_loss().is_some() {
            return;
        }
        if !drained.is_empty() {
            info!(
                target: "acp.runner",
                session = %session_id,
                count = drained.len(),
                "synthesising responses for reverse calls on control disconnect"
            );
        }
        for (_, pending) in drained {
            if pending.resolving {
                continue;
            }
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

    pub(super) async fn enqueue(
        &self,
        scope: DeliveryScope,
        kind: QueuedKind,
        body: ControlBody,
    ) -> bool {
        self.enqueue_native(scope, kind, body, NativePublication::Work)
            .await
    }

    /// Only current dispatch, cached management receipts, and terminal reverse
    /// settlements may publish after loss. None permits new native work.
    async fn enqueue_native(
        &self,
        scope: DeliveryScope,
        kind: QueuedKind,
        mut body: ControlBody,
        publication: NativePublication,
    ) -> bool {
        self.enqueue_native_body(scope, kind, &mut body, publication)
            .await
    }

    async fn enqueue_native_body(
        &self,
        scope: DeliveryScope,
        kind: QueuedKind,
        body: &mut ControlBody,
        publication: NativePublication,
    ) -> bool {
        if publication == NativePublication::Work && self.native_loss().is_some() {
            return false;
        }
        let announces_session = matches!(&*body,
            ControlBody::SessionReady { receipt, .. }
            | ControlBody::EstablishmentFailed { receipt, .. } if receipt.replay.closed);
        let replay = match &*body {
            ControlBody::Notify { replay, .. } => *replay,
            _ => None,
        };
        let adapter_frame = matches!(&*body, ControlBody::Notify { method, params, .. }
            if method == "session/update"
                && aoe_meta::session_update_of(params).is_some_and(|u| !aoe_meta::is_anchored(u)));
        if matches!(
            body,
            ControlBody::SessionReady { .. } | ControlBody::EstablishmentFailed { .. }
        ) {
            self.control.lock().await.refresh_handshake_accounting(body);
        }
        let mut lease_arrival = match &*body {
            ControlBody::Notify {
                method,
                params,
                replay,
                evidence,
            } if method == "session/update" => {
                LeaseArrival::from_update(params, evidence.physical_source, replay.is_none())
            }
            _ => None,
        };
        let mut turn_signals = match &*body {
            ControlBody::Notify {
                method,
                params,
                evidence,
                replay: None,
            } if publication == NativePublication::Dispatch && method == "session/update" => {
                TurnSignals::from_notification(params, *evidence, &self.handshake).await
            }
            _ => None,
        };
        let mut wire: Arc<[u8]> = match control_protocol::encode_frame(body) {
            Ok(frame) => frame.into(),
            Err(error) => {
                warn!(target: "acp.runner", %error, "dropping unrepresentable control frame");
                if adapter_frame {
                    let mut channel = self.control.lock().await;
                    if matches!(scope, DeliveryScope::Persistent)
                        || channel
                            .active_attachment
                            .is_some_and(|id| scope == DeliveryScope::Attachment(id))
                    {
                        channel.record_dropped_adapter_frame(scope);
                        self.control_wake.notify_one();
                    }
                }
                return false;
            }
        };
        let lifecycle = match &*body {
            ControlBody::Notify {
                params, evidence, ..
            } if kind == QueuedKind::AutonomousLifecycle => {
                match serde_json::from_value::<control_protocol::NativeAutonomousNotification>(
                    params.clone(),
                ) {
                    Ok(notification) if evidence.autonomous.is_some() => {
                        Some(Arc::new(control_protocol::NativeAutonomousFrame {
                            notification,
                            evidence: *evidence,
                        }))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let retained = if let Some(frame) = &lifecycle {
            let previous = self.control.lock().await.autonomous.clone();
            match control_protocol::NativeAutonomousSnapshot::next(
                previous.as_deref(),
                Arc::clone(frame),
            ) {
                Ok(snapshot) => {
                    let Ok(bytes) = snapshot.encoded_bytes() else {
                        return false;
                    };
                    if bytes.saturating_add(wire.len())
                        > control_protocol::MAX_CONTROL_QUEUE_BYTES
                            - control_protocol::MAX_NATIVE_LOSS_FRAME_BYTES
                            - MAX_SHED_MARKER_BYTES
                    {
                        self.observe_native_loss(NativeChannelLossCause::ProtocolEnded);
                        return false;
                    }
                    Some((Arc::new(snapshot), bytes))
                }
                Err(_) => {
                    self.observe_native_loss(NativeChannelLossCause::ProtocolEnded);
                    return false;
                }
            }
        } else {
            None
        };
        loop {
            let space = self.control_space.notified();
            tokio::pin!(space);
            space.as_mut().enable();
            {
                let mut channel = self.control.lock().await;
                if let DeliveryScope::Attachment(attachment_id) = scope {
                    if channel.active_attachment != Some(attachment_id) {
                        return false;
                    }
                }
                let native = self.native_channel.lock().expect("native channel lock");
                if native.loss.is_some() && publication == NativePublication::Work {
                    return false;
                }
                let retain = lifecycle.as_ref().is_some_and(|frame| {
                    native.loss.is_none()
                        && native.receipt.as_ref().and_then(|receipt| {
                            crate::acp::state::NativePhysicalSource::from_receipt(receipt)
                        }) == frame.evidence.physical_source
                });
                let retained_delta = retained
                    .as_ref()
                    .filter(|_| retain)
                    .map_or(0, |(_, bytes)| {
                        bytes.saturating_sub(channel.autonomous_bytes)
                    });
                let turn = turn_signals.as_ref().filter(|signals| {
                    channel
                        .prompt_head
                        .as_ref()
                        .is_some_and(|head| head.window_id == signals.window_id)
                });
                let (kind, turn_bytes) = if let Some(signals) = turn {
                    channel.unprotect_superseded_turn_signals(signals);
                    (QueuedKind::TurnSignal, signals.wire.len())
                } else {
                    (kind, 0)
                };
                let incoming_bytes = wire
                    .len()
                    .saturating_add(retained_delta)
                    .saturating_add(turn_bytes);
                if channel.make_room(kind, incoming_bytes) {
                    // Shedding preserves the proxy baseline through ordered
                    // markers, but can change the independently numbered native replay.
                    let mut reencode = channel.refresh_handshake_accounting(body);
                    if let ControlBody::SessionReady { native_channel, .. } = body {
                        if let Some(cause) = native.loss {
                            let unavailable = NativeChannelAvailability::Unavailable { cause };
                            reencode |= *native_channel != unavailable;
                            *native_channel = unavailable;
                        }
                    }
                    if reencode {
                        drop(native);
                        drop(channel);
                        // Queue state can change while encoding. Recheck it
                        // before admitting the frame with the new wire length.
                        wire = match control_protocol::encode_frame(body) {
                            Ok(frame) => frame.into(),
                            Err(_) => return false,
                        };
                        continue;
                    }
                    if adapter_frame {
                        channel.count_adapter_frame();
                    }
                    channel.push_projected(
                        scope,
                        kind,
                        Arc::clone(&wire),
                        replay,
                        u64::from(adapter_frame),
                    );
                    if kind == QueuedKind::TurnSignal {
                        channel.queued_bytes += turn_bytes;
                    }
                    let queued = channel.queue.back_mut().expect("just queued");
                    queued.lease_arrival = lease_arrival.take();
                    if kind == QueuedKind::TurnSignal {
                        queued.turn_signals = turn_signals.take();
                    }
                    if let Some((snapshot, bytes)) = retained.as_ref().filter(|_| retain) {
                        channel.autonomous = Some(Arc::clone(snapshot));
                        channel.autonomous_bytes = *bytes;
                    }
                    #[cfg(any(test, debug_assertions))]
                    self.test_record_producer(|| serde_json::json!({
                        "stage": "queued",
                        "body": serde_json::from_slice::<serde_json::Value>(&wire[4..]).unwrap(),
                    }));
                    if announces_session {
                        channel.session_announced = true;
                        channel.callbacks_announced =
                            matches!(body, ControlBody::SessionReady { .. });
                    }
                    drop(native);
                    #[cfg(debug_assertions)]
                    if matches!(kind, QueuedKind::PromptCompleted(_)) {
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
                if publication == NativePublication::ReverseSettlement {
                    // Do not park daemon callback custody behind a full queue.
                    // The caller closes this exact attachment on failure.
                    return false;
                }
                if matches!(kind, QueuedKind::Notify | QueuedKind::TurnSignal)
                    && !(channel.active_attachment.is_some()
                        && channel.session_announced
                        && !channel.queue.is_empty())
                {
                    if adapter_frame {
                        channel.record_dropped_adapter_frame(scope);
                        self.control_wake.notify_one();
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
        mut frame: ControlBody,
        before_loss: bool,
    ) {
        let scope = DeliveryScope::Attachment(attachment_id);
        let publication = if before_loss {
            NativePublication::Dispatch
        } else if matches!(
            &frame,
            ControlBody::Initialized { .. }
                | ControlBody::SessionReady { .. }
                | ControlBody::EstablishmentFailed { .. }
        ) {
            NativePublication::CachedReceipt
        } else {
            NativePublication::Work
        };
        if self
            .enqueue_native_body(scope, QueuedKind::Handshake, &mut frame, publication)
            .await
        {
            // Mirror the replay range frozen at the reply's actual admission.
            if let ControlBody::SessionReady {
                receipt, delivery, ..
            }
            | ControlBody::EstablishmentFailed {
                receipt, delivery, ..
            } = frame
            {
                if !receipt.replay.closed {
                    return;
                }
                let marker = SessionReplayed {
                    attempt_id: receipt.attempt.id,
                    closure: receipt.replay,
                    delivery,
                };
                self.enqueue_native(
                    scope,
                    QueuedKind::SessionReplayed,
                    ControlBody::Notify {
                        method: marker.method().into(),
                        params: serde_json::to_value(marker)
                            .expect("private replay marker serializes"),
                        replay: None,
                        evidence: control_protocol::NativeNotifyEvidence::default(),
                    },
                    publication,
                )
                .await;
            }
        }
    }

    pub(super) async fn begin_attachment(&self) -> u64 {
        let attachment_id = self.next_attachment_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut channel = self.control.lock().await;
            self.native_channel
                .lock()
                .expect("native channel lock")
                .active_attachment = Some(attachment_id);
            channel.active_attachment = Some(attachment_id);
            channel.attachment_adapter_frames = 0;
            channel.session_announced = false;
            channel.callbacks_announced = false;
            channel.prepend_turn_replay();
        }
        self.control_space.notify_waiters();
        self.control_wake.notify_one();
        attachment_id
    }
    pub(super) async fn prompt_attachment_snapshot(
        &self,
    ) -> (
        Option<control_protocol::NativePromptHead>,
        Option<Arc<[u8]>>,
        Option<Arc<control_protocol::NativeAutonomousSnapshot>>,
    ) {
        let channel = self.control.lock().await;
        (
            channel.prompt_head.clone(),
            channel
                .last_prompt_completion
                .as_ref()
                .filter(|_| channel.kept_turn_signals.is_empty())
                .cloned(),
            channel.autonomous.clone(),
        )
    }

    pub(super) async fn install_control(
        &self,
        out: &mut Option<tokio::net::unix::OwnedWriteHalf>,
        session_id: &str,
        prompt_head: Option<control_protocol::NativePromptHead>,
        native_autonomous: Option<Arc<control_protocol::NativeAutonomousSnapshot>>,
    ) -> bool {
        let hello = ControlBody::Hello {
            control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
            session_id: session_id.to_string(),
            prompt_head,
            native_autonomous,
        };
        write_control_frame(out.as_mut().expect("write half present"), &hello).await
    }

    pub(super) async fn next_outbound(&self, attachment_id: u64) -> Option<(u64, Arc<[u8]>)> {
        let mut channel = self.control.lock().await;
        if channel.active_attachment != Some(attachment_id) || channel.in_flight.is_some() {
            return None;
        }
        let (loss, dispatching) = {
            let native = self.native_channel.lock().expect("native channel lock");
            (native.loss, native.dispatching)
        };
        let selected = if let Some(cause) = loss {
            if !dispatching && channel.native_loss.is_none() {
                let cached_session = self.handshake.lock().await.session.is_some();
                let wire: Arc<[u8]> =
                    control_protocol::encode_frame(&ControlBody::NativeChannelLost {
                        cause,
                        cached_session,
                    })
                    .expect("bounded native loss frame serializes")
                    .into();
                assert!(wire.len() <= control_protocol::MAX_NATIVE_LOSS_FRAME_BYTES);
                let id = channel.next_entry_id;
                channel.next_entry_id = id.wrapping_add(1);
                channel.native_loss = Some(QueuedControl {
                    id,
                    scope: DeliveryScope::Persistent,
                    kind: QueuedKind::NativeLoss,
                    wire,
                    replay: None,
                    adapter_frames: 0,
                    turn_signals: None,
                    lease_arrival: None,
                });
            }
            // Management replies retain their routing priority. Buffered native
            // updates still drain before loss, without requiring SessionReady.
            channel
                .queue
                .iter()
                .find(|frame| frame.kind == QueuedKind::Handshake)
                .or_else(|| channel.queue.front())
                .or_else(|| {
                    (!dispatching && channel.native_loss_delivered != Some(attachment_id))
                        .then_some(channel.native_loss.as_ref())
                        .flatten()
                })
        } else {
            let announced = channel.session_announced;
            channel
                .queue
                .iter()
                .find(|frame| frame.kind == QueuedKind::Handshake)
                .or_else(|| {
                    channel.queue.iter().find(|frame| {
                        announced || !matches!(frame.scope, DeliveryScope::Persistent)
                    })
                })
        };
        let frame = selected?;
        let (id, wire) = (frame.id, Arc::clone(&frame.wire));
        channel.in_flight = Some(id);
        Some((id, wire))
    }

    pub(super) async fn commit_outbound(&self, attachment_id: u64, entry_id: u64) {
        let mut channel = self.control.lock().await;
        if channel.active_attachment == Some(attachment_id) && channel.in_flight == Some(entry_id) {
            #[cfg(any(test, debug_assertions))]
            if let Some(frame) = channel
                .queue
                .iter()
                .find(|frame| frame.id == entry_id)
                .or_else(|| {
                    channel
                        .native_loss
                        .as_ref()
                        .filter(|frame| frame.id == entry_id)
                })
            {
                self.test_record_producer(|| serde_json::json!({
                    "stage": "committed",
                    "attachment": attachment_id,
                    "body": serde_json::from_slice::<serde_json::Value>(&frame.wire[4..]).unwrap(),
                }));
            }
            if channel
                .native_loss
                .as_ref()
                .is_some_and(|frame| frame.id == entry_id)
            {
                channel.native_loss_delivered = Some(attachment_id);
            }
            if let Some(index) = channel.queue.iter().position(|frame| frame.id == entry_id) {
                if matches!(channel.queue[index].kind, QueuedKind::PromptCompleted(id)
                    if channel.prompt_head.as_ref().is_some_and(|head| head.prompt_req_id == id))
                {
                    channel.last_prompt_completion = Some(Arc::clone(&channel.queue[index].wire));
                }
                let written = channel.remove_at(index);
                channel.attachment_adapter_frames += written.adapter_frames;
                if written.kind != QueuedKind::TurnReplay {
                    channel.observe_lease(
                        written.lease_arrival,
                        written.adapter_frames,
                        crate::time::Timestamp::now().as_millis(),
                    );
                }
                if let Some(signals) = written.turn_signals {
                    channel.keep_turn_signal(signals, written.adapter_frames);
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
        self.write_agent_line_scoped(agent_stdin, value, None).await == NativeWriteOutcome::Written
    }

    fn refused_native_write(&self, written: usize) -> NativeWriteOutcome {
        if written == 0 {
            NativeWriteOutcome::Refused
        } else {
            self.observe_native_loss(NativeChannelLossCause::ProtocolEnded);
            NativeWriteOutcome::Lost
        }
    }

    async fn write_agent_line_scoped(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        value: &serde_json::Value,
        authority: Option<&NativeWriteAuthority>,
    ) -> NativeWriteOutcome {
        use std::task::Poll;
        if self.native_loss().is_some() {
            return NativeWriteOutcome::Lost;
        }
        let mut bytes = match serde_json::to_vec(value) {
            Ok(bytes) => bytes,
            _ => return NativeWriteOutcome::Refused,
        };
        bytes.push(b'\n');
        #[cfg(any(test, debug_assertions))]
        self.test_record_producer(|| {
            serde_json::json!({
                "stage": "write-lock",
                "id": value.get("id"),
                "method": value.get("method"),
            })
        });
        let mut stdin = tokio::select! {
            biased;
            _ = self.wait_native_loss() => return NativeWriteOutcome::Lost,
            stdin = agent_stdin.lock() => stdin,
        };
        let mut written = 0;
        let mut registry_deadline = None;
        loop {
            let guarded = std::future::poll_fn(|cx| {
                let callback = authority.and_then(NativeWriteAuthority::callback);
                let _callback_source = match authority
                    .and_then(NativeWriteAuthority::callback_decision)
                    .filter(|_| written < bytes.len())
                {
                    Some(context) => match context.try_decision_guard() {
                        Ok(guards) => Some(guards),
                        Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                            return Poll::Ready(Err(NativeWriteWait::Callback));
                        }
                        Err(_) => return Poll::Ready(Ok(self.refused_native_write(written))),
                    },
                    None => None,
                };
                let _lifecycle =
                    match authority.filter(|_| written < bytes.len() && callback.is_none()) {
                        Some(authority) => match authority
                            .fence
                            .try_lock_observation_matching(|row| authority.matches(row))
                        {
                            Ok(Some(guard)) => Some(guard),
                            Ok(None) => return Poll::Ready(Err(NativeWriteWait::Native)),
                            Err(_) => return Poll::Ready(Ok(self.refused_native_write(written))),
                        },
                        None => None,
                    };
                let _registry = match authority
                    .filter(|_| written < bytes.len() && callback.is_none())
                {
                    Some(authority) => {
                        match worker_registry::try_registry_lock(&authority.attempt().session_id) {
                            Ok(Some(registry))
                                if authority.registry_matches(&registry).unwrap_or(false) =>
                            {
                                Some(registry)
                            }
                            Ok(None) => return Poll::Ready(Err(NativeWriteWait::Registry)),
                            _ => return Poll::Ready(Ok(self.refused_native_write(written))),
                        }
                    }
                    None => None,
                };
                let _callback_ticket = match callback.filter(|_| written < bytes.len()) {
                    Some((call_id, context)) => match self.pending_server_calls.try_lock() {
                        Ok(pending)
                            if pending.get(&call_id).is_some_and(|call| {
                                call.resolving
                                    && Some(call.attachment_id)
                                        == authority.and_then(|a| a.attachment)
                                    && call
                                        .authority
                                        .as_ref()
                                        .and_then(NativeWriteAuthority::callback)
                                        .is_some_and(|(_, captured)| Arc::ptr_eq(captured, context))
                            }) =>
                        {
                            Some(pending)
                        }
                        Ok(_) => return Poll::Ready(Ok(self.refused_native_write(written))),
                        Err(_) => return Poll::Ready(Err(NativeWriteWait::Ticket)),
                    },
                    None => None,
                };
                let mut native = self.native_channel.lock().expect("native channel lock");
                if native.loss.is_some() {
                    return Poll::Ready(Ok(NativeWriteOutcome::Lost));
                }
                if authority
                    .and_then(|authority| authority.attachment)
                    .is_some_and(|attachment| native.active_attachment != Some(attachment))
                    && written < bytes.len()
                {
                    drop(native);
                    return Poll::Ready(Ok(self.refused_native_write(written)));
                }
                while written < bytes.len() {
                    match std::pin::Pin::new(&mut *stdin).poll_write(cx, &bytes[written..]) {
                        Poll::Ready(Ok(0)) | Poll::Ready(Err(_)) => {
                            #[cfg(any(test, debug_assertions))]
                            self.test_record_producer(|| {
                                serde_json::json!({
                                    "stage": "write-failed",
                                    "id": value.get("id"),
                                    "method": value.get("method"),
                                    "accepted_bytes": written,
                                })
                            });
                            drop(native);
                            self.observe_native_loss(NativeChannelLossCause::WriteFailed);
                            return Poll::Ready(Ok(NativeWriteOutcome::Lost));
                        }
                        Poll::Ready(Ok(count)) => {
                            written += count;
                            if let Some(id) = value
                                .get("method")
                                .and_then(|_| value.get("id"))
                                .and_then(serde_json::Value::as_i64)
                            {
                                if let Some(call) = native.calls.get_mut(&id) {
                                    call.write = if written == bytes.len() {
                                        NativeWriteProgress::Complete
                                    } else {
                                        NativeWriteProgress::Prefix(written)
                                    };
                                    if matches!(call.write, NativeWriteProgress::Complete) {
                                        self.control_space.notify_waiters();
                                    }
                                }
                            }
                            #[cfg(any(test, debug_assertions))]
                            if written == bytes.len() {
                                self.test_record_producer(|| {
                                    serde_json::json!({
                                        "stage": "written",
                                        "id": value.get("id"),
                                        "method": value.get("method"),
                                    })
                                });
                            }
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                match std::pin::Pin::new(&mut *stdin).poll_flush(cx) {
                    Poll::Ready(Ok(())) => Poll::Ready(Ok(NativeWriteOutcome::Written)),
                    Poll::Ready(Err(_)) => {
                        drop(native);
                        self.observe_native_loss(NativeChannelLossCause::WriteFailed);
                        Poll::Ready(Ok(NativeWriteOutcome::Lost))
                    }
                    Poll::Pending => Poll::Pending,
                }
            });
            let result = tokio::select! {
                biased;
                _ = self.wait_native_loss() => return NativeWriteOutcome::Lost,
                result = guarded => result,
            };
            let wait = match result {
                Ok(outcome) => return outcome,
                Err(wait) => wait,
            };
            let authority = authority
                .expect("only a native permit reports contention")
                .clone();
            let waited = match wait {
                NativeWriteWait::Native => tokio::task::spawn_blocking(move || {
                    drop(
                        authority
                            .fence
                            .lock_observation_matching(|row| authority.matches(row))?,
                    );
                    anyhow::Ok(())
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result),
                NativeWriteWait::Registry => {
                    let deadline = *registry_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_secs(3)
                    });
                    tokio::select! {
                        biased;
                        _ = self.wait_native_loss() => return NativeWriteOutcome::Lost,
                        result = worker_registry::registry_lock_until(&authority.attempt().session_id, deadline) => result.map(drop),
                    }
                }
                NativeWriteWait::Callback => {
                    #[cfg(test)]
                    let mut registry_wait = self.test_native_registry_wait.lock().unwrap().take();
                    tokio::task::spawn_blocking(move || {
                        let NativeWriteScope::Callback {
                            attempt, context, ..
                        } = authority.scope
                        else {
                            unreachable!("only callback source validation reports this wait");
                        };
                        loop {
                            match context.decision_guard(false) {
                                Ok(guards) => {
                                    drop(guards);
                                    return anyhow::Ok(());
                                }
                                Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                                    // The failed guard has dropped Native exclusion. No
                                    // revalidation can reacquire it until this raw wait ends.
                                    #[cfg(test)]
                                    if let Some(waiting) = registry_wait.take() {
                                        _ = waiting.send(());
                                    }
                                    drop(worker_registry::acquire_registry_lock(
                                        &attempt.session_id,
                                    )?);
                                }
                                Err(error) => return Err(error),
                            }
                        }
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                }
                NativeWriteWait::Ticket => {
                    drop(self.pending_server_calls.lock().await);
                    Ok(())
                }
            };
            if waited.is_err() {
                return self.refused_native_write(written);
            }
        }
    }

    async fn agent_request(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        method: &str,
        params: serde_json::Value,
        dispatch_release: &mut Option<tokio::sync::oneshot::Sender<()>>,
        authority: Option<&NativeWriteAuthority>,
    ) -> Result<serde_json::Value, NativeRequestFailure> {
        let (id, rx) = {
            let mut native = self.native_channel.lock().expect("native channel lock");
            if native.loss.is_some() {
                return Err(NativeRequestFailure::OutcomeUnknown);
            }
            let id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let scope = authority.map_or(
                crate::acp::establishment::NativeRequestScope::Observation,
                |authority| authority.request_scope.clone(),
            );
            let receipt = native
                .receipt
                .as_ref()
                .filter(|receipt| scope.origin(Some(receipt)).is_some())
                .cloned();
            native.calls.insert(
                id,
                NativePendingCall {
                    target: NativeReplyTarget::Handshake(tx),
                    scope,
                    receipt,
                    write: NativeWriteProgress::Pending,
                    window: None,
                },
            );
            (id, rx)
        };
        let _registration = NativePendingRegistration { shared: self, id };
        let written = self
            .write_agent_line_scoped(agent_stdin, &rpc_request(id, method, params), authority)
            .await;
        if written != NativeWriteOutcome::Written
            && self
                .native_channel
                .lock()
                .expect("native channel lock")
                .calls
                .remove(&id)
                .is_some()
        {
            return Err(match written {
                NativeWriteOutcome::Refused => NativeRequestFailure::NotIssued,
                _ => NativeRequestFailure::OutcomeUnknown,
            });
        }
        let response = tokio::select! {
            biased;
            response = rx => response.map_err(|_| NativeRequestFailure::OutcomeUnknown)?,
            _ = async {
                self.wait_native_loss().await;
                self.wait_native_dispatch().await;
            } => return Err(NativeRequestFailure::OutcomeUnknown),
        };
        let HandshakeResponse {
            value: response,
            release,
        } = response;
        *dispatch_release = Some(release);
        Ok(response)
    }

    async fn user_authority(
        &self,
        session_id: Option<&str>,
        scope: crate::acp::establishment::NativeRequestScope,
        attachment_id: u64,
    ) -> Result<NativeWriteAuthority, ()> {
        let (receipt, postimage) = {
            let handshake = self.handshake.lock().await;
            let cached = handshake.session.as_ref().ok_or(())?;
            let postimage = cached.postimage.as_ref().ok_or(())?;
            if session_id.is_none() || session_id != postimage.choice.acp_session_id.as_deref() {
                return Err(());
            }
            (Arc::clone(&cached.receipt), Arc::clone(postimage))
        };
        let original_attempt = Arc::clone(&receipt.attempt);
        let mut prepare = move || -> anyhow::Result<NativeWriteAuthority> {
            match &scope {
                crate::acp::establishment::NativeRequestScope::Operation { permission } => {
                    let fence = permission.session.effect_fence(&receipt)?;
                    Ok(NativeWriteAuthority {
                        owner: permission.session.owner,
                        request_scope: scope.clone(),
                        attachment: Some(attachment_id),
                        scope: NativeWriteScope::Operation {
                            receipt: Arc::clone(&receipt),
                            permission: Arc::clone(permission),
                        },
                        fence,
                    })
                }
                crate::acp::establishment::NativeRequestScope::Original { .. } => {
                    {
                        let _effect = scope.effect_guard(&receipt)?;
                    }
                    let fence = receipt.attempt.applied_fence(&postimage)?;
                    Ok(NativeWriteAuthority {
                        scope: NativeWriteScope::Applied {
                            attempt: Arc::clone(&receipt.attempt),
                            postimage: Arc::clone(&postimage),
                        },
                        fence,
                        owner: receipt.owner,
                        request_scope: scope.clone(),
                        attachment: Some(attachment_id),
                    })
                }
                // A server callback ticket or an observation is not authority
                // for a new client-to-agent business request.
                _ => anyhow::bail!("native request has no business authority"),
            }
        };
        let mut registry_deadline = None;
        loop {
            let (result, next_prepare) = tokio::task::spawn_blocking(move || (prepare(), prepare))
                .await
                .map_err(|_| ())?;
            match result {
                Ok(authority) => return Ok(authority),
                Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                    // The failed guard released lifecycle exclusion. Wait only for
                    // contention, then check the same receipt and frozen scope again.
                    #[cfg(test)]
                    if let Some(waiting) = self.test_native_registry_wait.lock().unwrap().take() {
                        _ = waiting.send(());
                    }
                    let deadline = *registry_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_secs(3)
                    });
                    tokio::select! {
                        biased;
                        _ = self.wait_native_loss() => return Err(()),
                        result = worker_registry::registry_lock_until(&original_attempt.session_id, deadline) => {
                            drop(result.map_err(|_| ())?);
                        }
                    }
                    prepare = next_prepare;
                }
                Err(_) => return Err(()),
            }
        }
    }

    async fn refuse_prompt(&self, id: i64) {
        if self
            .native_channel
            .lock()
            .expect("native channel lock")
            .calls
            .remove(&id)
            .is_none()
        {
            return;
        }
        self.enqueue(
            DeliveryScope::Persistent,
            QueuedKind::PromptCompleted(id),
            ControlBody::PromptCompleted {
                prompt_req_id: id,
                outcome: control_protocol::PromptOutcome::Error {
                    code: control_protocol::INVALID_PARAMS as i32,
                    message: "native conversation establishment is unresolved or changed".into(),
                    data: None,
                },
                evidence: None,
            },
        )
        .await;
    }

    pub(super) async fn agent_prompt(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        params: serde_json::Value,
        scope: crate::acp::establishment::NativeRequestScope,
    ) -> Option<i64> {
        #[cfg(any(test, debug_assertions))]
        self.test_capture_original_prompt(attachment_id, &params, &scope);
        let id = {
            let native = self.native_channel.lock().expect("native channel lock");
            if native.loss.is_some() {
                return None;
            }
            self.next_req_id.fetch_add(1, Ordering::Relaxed)
        };
        let window_id = crate::acp::protocol::AcpPromptWindowId::new();
        let correlation = scope.correlation();
        if !self
            .enqueue(
                DeliveryScope::Attachment(attachment_id),
                QueuedKind::PromptStarted,
                ControlBody::PromptStarted {
                    prompt_req_id: id,
                    correlation,
                    window_id,
                },
            )
            .await
        {
            return None;
        }
        {
            let mut channel = self.control.lock().await;
            let mut native = self.native_channel.lock().expect("native channel lock");
            if native.loss.is_some() {
                return None;
            }
            channel.reset_turn_replay();
            channel.prompt_head = Some(control_protocol::NativePromptHead {
                prompt_req_id: id,
                scope: scope.clone(),
                window_id,
            });
            let receipt = native
                .receipt
                .as_ref()
                .filter(|receipt| scope.origin(Some(receipt)).is_some())
                .cloned();
            native.calls.insert(
                id,
                NativePendingCall {
                    target: NativeReplyTarget::Prompt,
                    scope: scope.clone(),
                    receipt,
                    write: NativeWriteProgress::Pending,
                    window: Some(NativePromptWindow {
                        id: window_id,
                        uncertain_output: false,
                    }),
                },
            );
        }
        let _registration = NativePendingRegistration { shared: self, id };
        self.control_space.notify_waiters();
        let authority = match self
            .user_authority(
                params.get("sessionId").and_then(serde_json::Value::as_str),
                scope,
                attachment_id,
            )
            .await
        {
            Ok(authority) => authority,
            Err(()) => {
                self.refuse_prompt(id).await;
                return Some(id);
            }
        };
        match self
            .write_agent_line_scoped(
                agent_stdin,
                &rpc_request(id, PROMPT_METHOD, params),
                Some(&authority),
            )
            .await
        {
            NativeWriteOutcome::Written => {}
            NativeWriteOutcome::Refused => self.refuse_prompt(id).await,
            NativeWriteOutcome::Lost => {
                self.native_channel
                    .lock()
                    .expect("native channel lock")
                    .calls
                    .remove(&id);
                return None;
            }
        }
        Some(id)
    }

    pub(super) async fn agent_cancel(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        parent_session_id: &str,
        acp_session_id: &str,
        scope: crate::acp::establishment::NativeRequestScope,
    ) {
        let Ok(authority) = self
            .user_authority(Some(parent_session_id), scope, attachment_id)
            .await
        else {
            return;
        };
        let note = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": acp_session_id },
        });
        if self
            .write_agent_line_scoped(agent_stdin, &note, Some(&authority))
            .await
            != NativeWriteOutcome::Written
        {
            warn!(target: "acp.runner", acp_session_id, "failed to deliver session/cancel to agent");
        }
    }

    pub(super) async fn run_or_replay_initialize(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        request: serde_json::Value,
        dispatch_release: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<serde_json::Value, HandshakeFailure> {
        let _gate = self.handshake_gate.lock().await;
        if let Some(cached) = self.handshake.lock().await.initialized.clone() {
            return Ok(cached);
        }
        if self.native_loss().is_some() {
            return Err(HandshakeFailure::new(
                HandshakeFailureOrigin::LocalTransport,
                transport_error("native channel unavailable"),
            ));
        }
        let autonomous_requested = request
            .pointer("/clientCapabilities/_meta/ompAutonomousTurns/version")
            .and_then(serde_json::Value::as_u64)
            == Some(1);
        let response = self
            .agent_request(agent_stdin, "initialize", request, dispatch_release, None)
            .await
            .map_err(|_| {
                HandshakeFailure::new(
                    HandshakeFailureOrigin::LocalTransport,
                    transport_error("agent closed before answering initialize"),
                )
            })?;
        let result = handshake_result(response)?;
        self.native_channel
            .lock()
            .expect("native channel lock")
            .autonomous_negotiated = autonomous_requested
            && result
                .pointer("/_meta/ompAutonomousTurns/version")
                .and_then(serde_json::Value::as_u64)
                == Some(1);
        self.handshake.lock().await.initialized = Some(result.clone());
        Ok(result)
    }

    /// Admission records issuance before native I/O. The original request is
    /// runner-owned, not attachment-owned, so a disconnected daemon cannot
    /// cancel its result collection or make the same key emit another RPC.
    pub(super) async fn start_or_replay_session(
        self: &Arc<Self>,
        agent_stdin: Arc<Mutex<tokio::process::ChildStdin>>,
        attachment_id: u64,
        method: String,
        request: serde_json::Value,
        attempt: Arc<EstablishmentAttempt>,
        store: Option<crate::session::ExecutionBinding>,
    ) {
        let _gate = self.handshake_gate.lock().await;
        let mut cached = self.handshake.lock().await.session.clone();
        if let Some(cached) = &cached {
            if cached.receipt.attempt.id == attempt.id {
                let identical = cached.receipt.attempt.as_ref() == attempt.as_ref()
                    && cached.receipt.same_store(store.as_ref())
                    && attempt.target.accepts_request(&method, &request);
                let frame = if identical {
                    cached.frame(self.native_availability(), false)
                } else {
                    HandshakeFailure::new(
                        HandshakeFailureOrigin::LocalState,
                        transport_error("establishment key reused for a different request"),
                    )
                    .into_frame(&method)
                };
                self.enqueue_handshake(attachment_id, frame, false).await;
                return;
            }
            if cached.result.is_none() {
                self.enqueue_handshake(
                    attachment_id,
                    HandshakeFailure::new(
                        HandshakeFailureOrigin::LocalState,
                        transport_error("the original native establishment is still unresolved"),
                    )
                    .into_frame(&method),
                    false,
                )
                .await;
                return;
            }
        }
        if !attempt.target.accepts_request(&method, &request) || self.native_loss().is_some() {
            self.enqueue_handshake(
                attachment_id,
                HandshakeFailure::new(
                    HandshakeFailureOrigin::LocalState,
                    transport_error("native establishment request has no matching authority"),
                )
                .into_frame(&method),
                false,
            )
            .await;
            return;
        }
        let mut store = store;
        let mut registry_deadline = None;
        let (owner, fence, scope, predecessor) = loop {
            let shared = Arc::clone(self);
            let original = Arc::clone(&attempt);
            let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                // Keep native and registry exclusion through the durable claim and cache swap.
                let fence = original.effect_fence()?;
                let storage = crate::session::Storage::open_reference(&original.profile)?;
                let _native = fence.lock_observation_matching(|row| {
                    row.ensure_startable().is_ok()
                        && row.is_structured()
                        && row.terminal_handoff.is_none()
                        && original.matches_pending(row, &storage).unwrap_or(false)
                        && cached.as_ref().is_none_or(|old| {
                            old.receipt
                                .attempt
                                .matches_physical_source(row, &storage)
                                .unwrap_or(false)
                        })
                })?;
                let (id, pid) = shared
                    .registry_owner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("runner ownership unavailable"))?;
                let Some(registry) = worker_registry::try_registry_lock(id)? else {
                    return Ok(EstablishmentAdmission::Wait {
                        reason: EstablishmentWait::Registry,
                        previous: cached,
                        store,
                    });
                };
                let record = registry.record()?.ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    registry.stop()?.is_none()
                        && record.pid == *pid
                        && *pid == std::process::id()
                        && record.session_id == original.session_id
                        && record.source_profile.as_deref() == Some(original.profile.as_str()),
                    "runner establishment owner changed"
                );
                let owner = crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record);
                let birth = crate::process::process_birth_identity(*pid)?
                    .map(|identity| crate::process::process_birth_fingerprint(&identity));
                anyhow::ensure!(
                    owner.birth_fingerprint.is_some() && owner.birth_fingerprint == birth,
                    "runner establishment birth is unconfirmed"
                );
                let mut handshake = match shared.handshake.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Ok(EstablishmentAdmission::Wait {
                            reason: EstablishmentWait::Handshake,
                            previous: cached,
                            store,
                        })
                    }
                };
                let mut channel = match shared.control.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Ok(EstablishmentAdmission::Wait {
                            reason: EstablishmentWait::Channel,
                            previous: cached,
                            store,
                        })
                    }
                };
                let callbacks = match shared.pending_server_calls.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Ok(EstablishmentAdmission::Wait {
                            reason: EstablishmentWait::Callbacks,
                            previous: cached,
                            store,
                        })
                    }
                };
                let mut native = match shared.native_channel.try_lock() {
                    Ok(guard) => guard,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        return Ok(EstablishmentAdmission::Wait {
                            reason: EstablishmentWait::Native,
                            previous: cached,
                            store,
                        });
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        anyhow::bail!("native channel custody is unconfirmed")
                    }
                };
                anyhow::ensure!(native.loss.is_none(), "native channel ended");
                match (&handshake.session, &cached) {
                    (None, None) => {}
                    (Some(current), Some(previous)) => {
                        anyhow::ensure!(
                            native.calls.values().all(|call| {
                                call.write == NativeWriteProgress::Complete
                                    && call.window.is_some()
                                    && call.receipt.as_ref().is_some_and(|receipt| {
                                        receipt.replay.closed
                                            && !receipt.replay.lost
                                            && receipt.session_id().is_some()
                                            && call.scope.origin(Some(receipt)).is_some()
                                    })
                            }) && callbacks.is_empty()
                                && !native.dispatching,
                            "native outcomes are still owned"
                        );
                        anyhow::ensure!(
                            Arc::ptr_eq(&current.receipt, &previous.receipt)
                                && current.accepts_live_fresh(&original, store.as_ref(), owner)
                                && channel.queue.is_empty()
                                && channel.in_flight.is_none()
                                && channel.replay.as_ref().is_some_and(|replay| {
                                    replay.attempt_id == current.receipt.attempt.id
                                        && !replay.open
                                        && !replay.lost
                                }),
                            "the exact Applied predecessor is not fully consumed"
                        );
                    }
                    _ => anyhow::bail!("native establishment cache changed"),
                }
                original.persist_dispatch(&storage, Some(owner))?;
                let scope = crate::acp::establishment::NativeRequestScope::Original {
                    attempt: Arc::clone(&original),
                    owner,
                    store: store.clone().map(Arc::new),
                    operation: None,
                };
                let predecessor = handshake.session.take().map(|cache| LiveFreshPredecessor {
                    cache,
                    history_fence: native.history_fence.take(),
                    callback_original: native.callback_original.take(),
                    replay: channel.replay.take(),
                    autonomous_latest: native.autonomous_latest.take(),
                    autonomous: channel.autonomous.take(),
                    autonomous_bytes: channel.autonomous_bytes,
                });
                handshake.session = Some(NativeSessionCache {
                    receipt: Arc::new(NativeEstablishmentReceipt {
                        attempt: Arc::clone(&original),
                        transcript_shared_with_cli: Some(
                            shared.transcript_cli_agent.as_deref().is_some_and(|agent| {
                                store.as_ref().is_none_or(|store| store.agent == agent)
                            }),
                        ),
                        owner,
                        store,
                        outcome: NativeEstablishmentOutcome::Failed {
                            reason: EstablishmentBlockReason::OutcomeUnknown,
                        },
                        replay: crate::acp::establishment::NativeReplayClosure {
                            notifications: 0,
                            closed: false,
                            lost: false,
                        },
                    }),
                    result: None,
                    postimage: None,
                    failure_origin: HandshakeFailureOrigin::LocalState,
                    unknown: Arc::new(transport_error(
                        "original native establishment outcome is unknown",
                    )),
                    local_failure: None,
                    collector_finished: false,
                });
                native.receipt = handshake
                    .session
                    .as_ref()
                    .map(|cached| Arc::clone(&cached.receipt));
                native.history_fence = Some(Arc::clone(&fence));
                native.postimage = None;
                native.autonomous_latest = None;
                let original_receipt = native.receipt.as_ref().expect("installed original receipt");
                native.callback_original = Some(Arc::new(
                    crate::acp::establishment::NativeCallbackOriginal {
                        attempt: Arc::clone(&original_receipt.attempt),
                        owner: original_receipt.owner,
                        store: original_receipt.store.clone(),
                        postimage: std::sync::OnceLock::new(),
                        notification_scope: std::sync::Mutex::new(None),
                    },
                ));
                channel.reset_turn_replay();
                channel.prompt_head = None;
                channel.autonomous = None;
                channel.autonomous_bytes = 0;
                channel.session_announced = false;
                channel.callbacks_announced = channel.active_attachment == Some(attachment_id);
                channel.replay = Some(NativeReplayAccount {
                    attempt_id: original.id,
                    notifications: 0,
                    open: true,
                    lost: false,
                });
                Ok(EstablishmentAdmission::Installed {
                    owner,
                    fence,
                    scope,
                    predecessor,
                })
            })
            .await;
            match prepared {
                Ok(Ok(EstablishmentAdmission::Installed {
                    owner,
                    fence,
                    scope,
                    predecessor,
                })) => break (owner, fence, scope, predecessor),
                Ok(Ok(EstablishmentAdmission::Wait {
                    reason,
                    previous,
                    store: retained_store,
                })) => {
                    cached = previous;
                    store = retained_store;
                    // No native, registry, or runner-state guard survives this await.
                    let waiting = async {
                        match reason {
                            EstablishmentWait::Handshake => drop(self.handshake.lock().await),
                            EstablishmentWait::Channel => drop(self.control.lock().await),
                            EstablishmentWait::Callbacks => {
                                drop(self.pending_server_calls.lock().await)
                            }
                            EstablishmentWait::Registry => {
                                let deadline = *registry_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + Duration::from_secs(3)
                                });
                                drop(
                                    worker_registry::registry_lock_until(
                                        &attempt.session_id,
                                        deadline,
                                    )
                                    .await?,
                                );
                            }
                            EstablishmentWait::Native => {
                                let shared = Arc::clone(self);
                                tokio::task::spawn_blocking(move || {
                                    drop(
                                        shared.native_channel.lock().expect("native channel lock"),
                                    );
                                })
                                .await?;
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    };
                    let waited = tokio::select! {
                        biased;
                        _ = self.wait_native_loss() => false,
                        result = waiting => result.is_ok(),
                    };
                    if waited {
                        continue;
                    }
                }
                Ok(Err(error)) => {
                    warn!(target: "acp.runner", %error, "native establishment admission refused");
                }
                Err(error) => {
                    warn!(target: "acp.runner", %error, "native establishment admission task failed");
                }
            }
            self.enqueue_handshake(
                attachment_id,
                HandshakeFailure::new(
                    HandshakeFailureOrigin::LocalState,
                    transport_error("native establishment admission is unconfirmed"),
                )
                .into_frame(&method),
                false,
            )
            .await;
            return;
        };
        self.control_space.notify_waiters();
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let mut dispatch_release = None;
            let authority = NativeWriteAuthority {
                scope: NativeWriteScope::Pending(Arc::clone(&attempt)),
                fence,
                owner,
                request_scope: scope,
                attachment: Some(attachment_id),
            };
            let response = shared
                .agent_request(
                    &agent_stdin,
                    &method,
                    request,
                    &mut dispatch_release,
                    Some(&authority),
                )
                .await;
            let closure = {
                let mut channel = shared.control.lock().await;
                let replay = channel
                    .replay
                    .as_mut()
                    .expect("original native replay is retained");
                assert_eq!(replay.attempt_id, attempt.id);
                replay.open = false;
                crate::acp::establishment::NativeReplayClosure {
                    notifications: replay.notifications,
                    closed: response.is_ok(),
                    lost: replay.lost,
                }
            };
            let (outcome, result, failure_origin) = match response {
                Ok(response) => match handshake_result(response) {
                    Ok(result) => match attempt.target.resulting_session_id(&result) {
                        Ok(id) => (
                            NativeEstablishmentOutcome::Succeeded {
                                session_id: id.to_owned(),
                            },
                            Ok(Arc::new(result)),
                            HandshakeFailureOrigin::NativeResponse,
                        ),
                        Err(_) => (
                            NativeEstablishmentOutcome::Failed {
                                reason: EstablishmentBlockReason::OutcomeUnknown,
                            },
                            Err(Arc::new(transport_error(
                                "native result did not identify the selected conversation",
                            ))),
                            HandshakeFailureOrigin::LocalResult,
                        ),
                    },
                    Err(failure) => {
                        let reason = if failure.origin == HandshakeFailureOrigin::NativeResponse {
                            if failure
                                .error
                                .get("code")
                                .and_then(serde_json::Value::as_i64)
                                == Some(-32601)
                            {
                                EstablishmentBlockReason::Unsupported
                            } else {
                                EstablishmentBlockReason::Rejected
                            }
                        } else {
                            EstablishmentBlockReason::OutcomeUnknown
                        };
                        (
                            NativeEstablishmentOutcome::Failed { reason },
                            Err(Arc::new(failure.error)),
                            failure.origin,
                        )
                    }
                },
                Err(NativeRequestFailure::NotIssued) => (
                    NativeEstablishmentOutcome::Failed {
                        reason: EstablishmentBlockReason::NotIssued,
                    },
                    Err(Arc::new(transport_error(
                        "native establishment was refused before emission",
                    ))),
                    HandshakeFailureOrigin::LocalState,
                ),
                Err(NativeRequestFailure::OutcomeUnknown) => (
                    NativeEstablishmentOutcome::Failed {
                        reason: EstablishmentBlockReason::OutcomeUnknown,
                    },
                    Err(Arc::new(transport_error(
                        "native establishment ended without a result",
                    ))),
                    HandshakeFailureOrigin::LocalTransport,
                ),
            };
            let predecessor = predecessor.filter(|_| {
                closure.closed
                    && !closure.lost
                    && matches!(
                        (&outcome, failure_origin),
                        (
                            NativeEstablishmentOutcome::Failed {
                                reason: EstablishmentBlockReason::Rejected
                                    | EstablishmentBlockReason::Unsupported,
                            },
                            HandshakeFailureOrigin::NativeResponse,
                        ) | (
                            NativeEstablishmentOutcome::Failed {
                                reason: EstablishmentBlockReason::NotIssued,
                            },
                            HandshakeFailureOrigin::LocalState,
                        )
                    )
            });
            let restored = predecessor.is_some();
            let frame = {
                let mut handshake = shared.handshake.lock().await;
                let cached = handshake
                    .session
                    .as_mut()
                    .expect("issued native attempt is retained");
                assert_eq!(cached.receipt.attempt.id, attempt.id);
                let mut receipt = cached.receipt.as_ref().clone();
                receipt.outcome = outcome;
                receipt.replay = closure;
                cached.receipt = Arc::new(receipt);
                cached.result = Some(result);
                cached.failure_origin = failure_origin;
                cached.postimage = cached.receipt.postimage(attempt.context).ok().map(Arc::new);
                {
                    let mut native = shared.native_channel.lock().expect("native channel lock");
                    native.receipt = Some(Arc::clone(&cached.receipt));
                    native.postimage = cached.postimage.clone();
                    if let (Some(original), Some(postimage)) =
                        (&native.callback_original, &cached.postimage)
                    {
                        assert!(original.attempt.same_source(&cached.receipt.attempt));
                        _ = original.postimage.get_or_init(|| Arc::clone(postimage));
                    }
                }
                if let Some(sid) = cached.receipt.session_id() {
                    if let Err(error) = shared.persist_acp_session_id(sid) {
                        cached.local_failure = Some(Arc::new(HandshakeFailure::new(
                            HandshakeFailureOrigin::LocalState,
                            serde_json::to_value(error).expect("JSON-RPC error serializes"),
                        )));
                    }
                }
                let frame = cached.frame(shared.native_availability(), true);
                if let Some(previous) = predecessor {
                    let mut channel = shared.control.lock().await;
                    let mut native = shared.native_channel.lock().expect("native channel lock");
                    native.receipt = Some(Arc::clone(&previous.cache.receipt));
                    native.history_fence = previous.history_fence;
                    native.postimage = previous.cache.postimage.clone();
                    native.callback_original = previous.callback_original;
                    native.autonomous_latest = previous.autonomous_latest;
                    channel.refused_fresh_replay =
                        std::mem::replace(&mut channel.replay, previous.replay);
                    channel.autonomous = previous.autonomous;
                    channel.autonomous_bytes = previous.autonomous_bytes;
                    handshake.session = Some(previous.cache);
                }
                frame
            };
            shared.control_space.notify_waiters();
            shared
                .enqueue_handshake(attachment_id, frame, dispatch_release.is_some())
                .await;
            if restored {
                shared.control.lock().await.refused_fresh_replay = None;
            } else {
                let mut handshake = shared.handshake.lock().await;
                let cached = handshake
                    .session
                    .as_mut()
                    .expect("original cache is retained");
                assert_eq!(cached.receipt.attempt.id, attempt.id);
                cached.collector_finished = true;
            }
            drop(dispatch_release);
            shared.control_space.notify_waiters();
        });
    }

    /// Read-only adoption waits for the original runner-owned collection, never
    /// issuing initialize/load/fork/new. Attachment closure cancels this waiter.
    pub(super) async fn resume_session(
        &self,
        attachment_id: u64,
    ) -> Option<(NativeSessionCache, bool)> {
        let original = loop {
            let changed = self.control_space.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let original = {
                let handshake = self.handshake.lock().await;
                let cache = handshake.session.as_ref()?;
                let native = self.native_channel.lock().expect("native channel lock");
                if cache.result.is_some() || native.loss.is_some() {
                    return Some((cache.clone(), false));
                }
                if cache.collector_finished {
                    return None;
                }
                let mut originals = native.calls.values().filter(|call| {
                    let NativeReplyTarget::Handshake(_) = &call.target else {
                        return false;
                    };
                    let crate::acp::establishment::NativeRequestScope::Original {
                        attempt,
                        owner,
                        store,
                        operation: None,
                    } = &call.scope
                    else {
                        return false;
                    };
                    attempt.as_ref() == cache.receipt.attempt.as_ref()
                        && *owner == cache.receipt.owner
                        && cache.receipt.same_store(store.as_deref())
                });
                let issued = match (originals.next(), originals.next()) {
                    (Some(call), None) => {
                        let NativeReplyTarget::Handshake(sender) = &call.target else {
                            unreachable!()
                        };
                        matches!(call.write, NativeWriteProgress::Complete)
                            && !sender.is_closed()
                            && call
                                .receipt
                                .as_ref()
                                .is_some_and(|receipt| Arc::ptr_eq(receipt, &cache.receipt))
                            && native
                                .receipt
                                .as_ref()
                                .is_some_and(|receipt| Arc::ptr_eq(receipt, &cache.receipt))
                    }
                    _ => false,
                };
                issued.then(|| Arc::clone(&cache.receipt))
            };
            if let Some(original) = original {
                break original;
            }
            tokio::select! {
                _ = changed => {}
                _ = self.wait_native_loss() => {}
            }
        };
        if !self
            .enqueue_native(
                DeliveryScope::Attachment(attachment_id),
                QueuedKind::Handshake,
                ControlBody::OriginalEstablishment {
                    invocation: Arc::clone(&original),
                },
                NativePublication::CachedReceipt,
            )
            .await
        {
            return None;
        }
        {
            let mut channel = self.control.lock().await;
            if channel.active_attachment != Some(attachment_id) {
                return None;
            }
            // Handshake priority sends the descriptor before any newly released call.
            channel.callbacks_announced = true;
        }
        self.control_space.notify_waiters();
        loop {
            let changed = self.control_space.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let handshake = self.handshake.lock().await;
                match &handshake.session {
                    Some(cache) if cache.receipt.attempt.as_ref() == original.attempt.as_ref() => {
                        if cache.result.is_some() || self.native_loss().is_some() {
                            return Some((cache.clone(), true));
                        }
                    }
                    _ => return None,
                }
            }
            tokio::select! {
                _ = changed => {}
                _ = self.wait_native_loss() => {}
            }
        }
    }

    pub(super) async fn acp_session_id(&self) -> Option<String> {
        self.handshake
            .lock()
            .await
            .session
            .as_ref()
            .and_then(|cached| cached.receipt.session_id().map(str::to_owned))
    }
    pub(super) async fn issue_agent_call(
        &self,
        agent_stdin: &Mutex<tokio::process::ChildStdin>,
        attachment_id: u64,
        call_id: u64,
        method: &str,
        params: serde_json::Value,
        scope: crate::acp::establishment::NativeRequestScope,
    ) {
        if matches!(method, "session/new" | "session/load" | "session/fork") {
            self.enqueue(
                DeliveryScope::Attachment(attachment_id),
                QueuedKind::AgentReply,
                ControlBody::AgentError {
                    call_id,
                    error: control_protocol::JsonRpcError::new(
                        control_protocol::INVALID_PARAMS,
                        "native establishment requires correlated authority",
                    ),
                    origin: AgentErrorOrigin::Runner,
                },
            )
            .await;
            return;
        }
        let authority = if method == "session/list" {
            None
        } else {
            match self
                .user_authority(
                    params.get("sessionId").and_then(serde_json::Value::as_str),
                    scope.clone(),
                    attachment_id,
                )
                .await
            {
                Ok(authority) => Some(authority),
                Err(()) => {
                    self.enqueue(
                        DeliveryScope::Attachment(attachment_id),
                        QueuedKind::AgentReply,
                        ControlBody::AgentError {
                            call_id,
                            error: control_protocol::JsonRpcError::new(
                                control_protocol::INVALID_PARAMS,
                                "native conversation establishment is unresolved or changed",
                            ),
                            origin: AgentErrorOrigin::Runner,
                        },
                    )
                    .await;
                    return;
                }
            }
        };
        let req_id = {
            let mut native = self.native_channel.lock().expect("native channel lock");
            if native.loss.is_some() {
                return;
            }
            let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
            let receipt = native
                .receipt
                .as_ref()
                .filter(|receipt| scope.origin(Some(receipt)).is_some())
                .cloned();
            native.calls.insert(
                req_id,
                NativePendingCall {
                    target: NativeReplyTarget::Agent {
                        call_id,
                        attachment_id,
                    },
                    scope,
                    receipt,
                    write: NativeWriteProgress::Pending,
                    window: (method == PROMPT_METHOD).then(|| NativePromptWindow {
                        id: crate::acp::protocol::AcpPromptWindowId::new(),
                        uncertain_output: false,
                    }),
                },
            );
            req_id
        };
        let _registration = NativePendingRegistration {
            shared: self,
            id: req_id,
        };
        if self
            .write_agent_line_scoped(
                agent_stdin,
                &rpc_request(req_id, method, params),
                authority.as_ref(),
            )
            .await
            != NativeWriteOutcome::Written
        {
            if self
                .native_channel
                .lock()
                .expect("native channel lock")
                .calls
                .remove(&req_id)
                .is_none()
            {
                return; // The agent already answered while the write was finishing.
            }
            if self.native_loss().is_some() {
                return;
            }
            self.enqueue(
                DeliveryScope::Attachment(attachment_id),
                QueuedKind::AgentReply,
                ControlBody::AgentError {
                    call_id,
                    error: control_protocol::JsonRpcError::new(
                        control_protocol::INVALID_PARAMS,
                        "native conversation establishment is unresolved or changed",
                    ),
                    origin: AgentErrorOrigin::Runner,
                },
            )
            .await;
        }
    }
}

pub(super) fn rpc_request(id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub(super) fn handshake_result(
    mut response: serde_json::Value,
) -> Result<serde_json::Value, HandshakeFailure> {
    let invalid = || {
        HandshakeFailure::new(
            HandshakeFailureOrigin::LocalResult,
            transport_error("invalid native handshake response"),
        )
    };
    if response.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0") {
        return Err(invalid());
    }
    let object = response.as_object_mut().ok_or_else(invalid)?;
    let result = object.remove("result");
    if let Some(error) = object.remove("error") {
        let valid = result.is_none()
            && error.as_object().is_some_and(|error| {
                error
                    .get("code")
                    .and_then(serde_json::Value::as_i64)
                    .is_some_and(|code| i32::try_from(code).is_ok())
                    && error
                        .get("message")
                        .is_some_and(serde_json::Value::is_string)
            });
        return Err(if valid {
            HandshakeFailure::new(HandshakeFailureOrigin::NativeResponse, error)
        } else {
            invalid()
        });
    }
    result.ok_or_else(invalid)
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

    #[tokio::test]
    async fn native_updates_replace_adapter_receipt_times() {
        use serde_json::json;
        let (shared, stdin, _child) = shared_with_stdin().await;
        let update = json!({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "hello"}});
        let meta = json!({aoe_meta::RECEIVED_AT_META: 1, "other": true});
        for params in [
            json!({"sessionId": "s", "update": update, "_meta": meta}),
            json!(["s", update, meta, "tail"]),
        ] {
            let line = json!({"jsonrpc": "2.0", "method": "session/update", "params": params});
            shared
                .deliver_line(line.to_string().as_bytes(), &stdin)
                .await;
        }
        let frames = queued(&shared).await;
        for frame in &frames {
            let ControlBody::Notify { params, .. } = frame else {
                panic!("{frame:?}");
            };
            let meta = params.get("_meta").or_else(|| params.get(2)).unwrap();
            assert!(meta[aoe_meta::RECEIVED_AT_META].as_i64() > Some(1_000_000_000_000));
            assert_eq!(meta["other"], true);
            if params.is_array() {
                assert_eq!(params[3], "tail");
            }
        }
        assert_eq!(frames.len(), 2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_load_recovers_only_a_sealed_result_after_producer_exit() {
        use super::super::test_support::OwnedNativeFixture;
        use crate::acp::establishment::AcpEstablishment;
        use crate::acp::event_sender::{EventSender, ProjectionState};
        use crate::acp::event_store::{EventStore, ReplayCommit};

        let mut fixture = OwnedNativeFixture::load("sealed-load");
        fixture.begin().await;
        let load = fixture.read_request().await;
        fixture
            .deliver(&serde_json::json!({"jsonrpc":"2.0","id":load["id"],"result":{}}))
            .await;
        let ControlBody::SessionReady {
            receipt,
            delivery,
            original_delivery,
            ..
        } = fixture
            .wait_for_frame(|frame| matches!(frame, ControlBody::SessionReady { .. }))
            .await
        else {
            unreachable!()
        };
        let projection = Arc::new(ProjectionState::new(Some(fixture.attempt.clone())));
        assert!(projection.receipt(receipt.clone(), original_delivery, delivery));
        projection.close_wire(receipt.attempt.id, receipt.replay, delivery);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sender = EventSender::tracked(tx, projection, Some(receipt.owner));
        let completed = sender.close_establishment(None).await.unwrap();
        let db = tempfile::tempdir().unwrap();
        let open =
            || EventStore::open(&db.path().join("events.sqlite"), 100, Arc::default()).unwrap();
        let id = &fixture.attempt.session_id;
        {
            let _guard = fixture.storage.acquire_instance_lifecycle_lock(id).unwrap();
            let journal = open();
            let mut rejected = ReplayCommit::new(fixture.attempt.clone(), completed.first);
            rejected.reject();
            assert!(journal.seal_establishment(&rejected, &completed).is_err());
            assert!(journal.establishment_seal(&receipt).is_err());
            let replay = ReplayCommit::new(fixture.attempt.clone(), completed.first);
            journal.seal_establishment(&replay, &completed).unwrap();
        }
        fixture.assert_no_requests_before_fence().await;
        // Lose the process and journal handle between the durable seal and the row CAS.
        fixture.kill_native();
        let id = &fixture.attempt.session_id;
        let _guard = fixture.storage.acquire_instance_lifecycle_lock(id).unwrap();
        let journal = open();
        let seal = journal.establishment_seal(&receipt).unwrap();
        fixture
            .storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| &row.id == id).unwrap();
                assert!(matches!(
                    row.acp_establishment,
                    Some(AcpEstablishment::Pending { .. })
                ));
                row.commit_acp_establishment(
                    &fixture.storage,
                    &receipt,
                    &seal,
                    receipt.attempt.context,
                )?;
                Ok(())
            })
            .unwrap();
        let row = fixture
            .storage
            .load_instances_complete()
            .unwrap()
            .into_iter()
            .find(|row| &row.id == id)
            .unwrap();
        assert_eq!(row.acp_session_id.as_deref(), Some("sealed-load"));
        assert_eq!(
            row.acp_establishment,
            Some(AcpEstablishment::Applied {
                attempt_id: receipt.attempt.id
            })
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sealed_fork_keeps_terminal_binding_if_launch_does_not_share_transcripts() {
        use super::super::test_support::OwnedNativeFixture;
        use crate::acp::event_sender::{EventSender, ProjectionState};
        use crate::acp::event_store::{EventStore, ReplayCommit};

        for shared in [false, true] {
            let mut fixture =
                OwnedNativeFixture::fork_with_terminal_conversation("acp-parent", shared);
            fixture.begin().await;
            let request = fixture.read_request().await;
            fixture
                .deliver(&serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {"sessionId": "acp-child"}
                }))
                .await;
            let ControlBody::SessionReady {
                receipt,
                delivery,
                original_delivery,
                ..
            } = fixture
                .wait_for_frame(|frame| matches!(frame, ControlBody::SessionReady { .. }))
                .await
            else {
                unreachable!()
            };
            let projection = Arc::new(ProjectionState::new(Some(fixture.attempt.clone())));
            assert!(projection.receipt(receipt.clone(), original_delivery, delivery));
            projection.close_wire(receipt.attempt.id, receipt.replay, delivery);
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let sender = EventSender::tracked(tx, projection, Some(receipt.owner));
            let completed = sender.close_establishment(None).await.unwrap();
            let replay = ReplayCommit::new(fixture.attempt.clone(), completed.first);
            let db = tempfile::tempdir().unwrap();
            let journal =
                EventStore::open(&db.path().join("events.sqlite"), 100, Arc::default()).unwrap();
            let id = &fixture.attempt.session_id;
            let _guard = fixture.storage.acquire_instance_lifecycle_lock(id).unwrap();
            journal.seal_establishment(&replay, &completed).unwrap();
            let seal = journal.establishment_seal(&receipt).unwrap();
            fixture
                .storage
                .update(|rows, _| {
                    let row = rows.iter_mut().find(|row| &row.id == id).unwrap();
                    row.commit_acp_establishment(
                        &fixture.storage,
                        &receipt,
                        &seal,
                        receipt.attempt.context,
                    )?;
                    Ok(())
                })
                .unwrap();
            let row = fixture
                .storage
                .load_instances_complete()
                .unwrap()
                .into_iter()
                .find(|row| &row.id == id)
                .unwrap();
            assert_eq!(row.acp_session_id.as_deref(), Some("acp-child"));
            let terminal_sid = if shared {
                "acp-child"
            } else {
                "terminal-original"
            };
            assert_eq!(row.agent_session_id.as_deref(), Some(terminal_sid));
            assert_eq!(
                row.agent_session_binding
                    .as_ref()
                    .map(|binding| binding.session_id.as_str()),
                Some(terminal_sid),
            );
            receipt
                .current_applied_postimage(&row, &fixture.storage, &receipt.owner)
                .unwrap();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn prompt_waits_for_registry_contention_and_rechecks_frozen_permission() {
        use super::super::test_support::OwnedNativeFixture;
        use crate::acp::establishment::{
            NativeOperationCorrelation, NativeOperationPermission, NativeRequestScope,
        };
        use crate::acp::event_sender::{EventSender, ProjectionState};
        use crate::acp::event_store::{EventStore, ReplayCommit};

        for invalidate in [false, true] {
            let mut fixture = OwnedNativeFixture::load("prompt-registry-contention");
            fixture.begin().await;
            let load = fixture.read_request().await;
            fixture
                .deliver(&serde_json::json!({"jsonrpc":"2.0","id":load["id"],"result":{}}))
                .await;
            let ControlBody::SessionReady {
                acp_session_id,
                receipt,
                delivery,
                original_delivery,
                ..
            } = fixture
                .wait_for_frame(|frame| matches!(frame, ControlBody::SessionReady { .. }))
                .await
            else {
                unreachable!()
            };
            let projection = Arc::new(ProjectionState::new(Some(Arc::clone(&fixture.attempt))));
            assert!(projection.receipt(Arc::clone(&receipt), original_delivery, delivery));
            projection.close_wire(receipt.attempt.id, receipt.replay, delivery);
            let (sender, _receiver) = tokio::sync::mpsc::channel(1);
            let sender = EventSender::tracked(sender, projection, Some(receipt.owner));
            let completed = sender.close_establishment(None).await.unwrap();
            let replay = ReplayCommit::new(Arc::clone(&fixture.attempt), completed.first);
            let db = tempfile::tempdir().unwrap();
            let journal =
                EventStore::open(&db.path().join("events.sqlite"), 100, Arc::default()).unwrap();
            let id = &fixture.attempt.session_id;
            {
                let _native = fixture.storage.acquire_instance_lifecycle_lock(id).unwrap();
                let seal = journal.seal_establishment(&replay, &completed).unwrap();
                fixture
                    .storage
                    .update(|rows, _| {
                        let row = rows.iter_mut().find(|row| &row.id == id).unwrap();
                        row.commit_acp_establishment(
                            &fixture.storage,
                            &receipt,
                            &seal,
                            receipt.attempt.context,
                        )?;
                        Ok(())
                    })
                    .unwrap();
            }
            let permission = NativeOperationPermission::capture_owned(
                &receipt,
                receipt.owner,
                NativeOperationCorrelation::new(None),
                tokio::time::Instant::now() + Duration::from_secs(3),
            )
            .await
            .unwrap();
            let registry = worker_registry::acquire_registry_lock(id).unwrap();
            let (waiting, waited) = std::sync::mpsc::channel();
            *fixture.shared.test_native_registry_wait.lock().unwrap() = Some(waiting);
            let input = Arc::clone(&fixture.stdin);
            let shared = Arc::clone(&fixture.shared);
            let attachment = shared.control.lock().await.active_attachment.unwrap();
            let prompt = tokio::spawn(async move {
                shared
                    .agent_prompt(
                        &input,
                        attachment,
                        serde_json::json!({"sessionId":acp_session_id,"prompt":[]}),
                        NativeRequestScope::Operation {
                            permission: Arc::new(permission),
                        },
                    )
                    .await
            });
            tokio::task::spawn_blocking(move || waited.recv_timeout(Duration::from_secs(3)))
                .await
                .unwrap()
                .expect("prompt must wait on transient registry contention");
            let native = fixture
                .storage
                .try_acquire_instance_lifecycle_lock(id)
                .unwrap()
                .expect("registry wait must release lifecycle exclusion");
            if invalidate {
                fixture
                    .storage
                    .update(|rows, _| {
                        rows.iter_mut().find(|row| &row.id == id).unwrap().status =
                            crate::session::Status::Stopped;
                        Ok(())
                    })
                    .unwrap();
            }
            drop(native);
            drop(registry);
            let prompt_id = prompt.await.unwrap().unwrap();
            if invalidate {
                fixture
                    .wait_for_frame(|frame| {
                        matches!(frame,
                            ControlBody::PromptCompleted {
                                prompt_req_id,
                                outcome: PromptOutcome::Error { code: -32602, .. },
                                ..
                            } if *prompt_req_id == prompt_id)
                    })
                    .await;
                fixture.assert_no_requests_before_fence().await;
            } else {
                let sent = fixture.read_request().await;
                assert_eq!(sent["id"], prompt_id);
                assert_eq!(sent["method"], "session/prompt");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn original_io_framing_progresses_while_lifecycle_admission_is_blocked() {
        use super::super::test_support::OwnedNativeFixture;

        let mut fixture = OwnedNativeFixture::load("original-io-framing");
        fixture.begin().await;
        assert_eq!(fixture.read_request().await["method"], "session/load");
        let lifecycle = fixture
            .storage
            .acquire_instance_lifecycle_lock(&fixture.attempt.session_id)
            .unwrap();
        let shared = Arc::clone(&fixture.shared);
        let (framed, observed) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let frames = [
                "fs/read_text_file",
                "fs/write_text_file",
                "terminal/create",
                "terminal/output",
                "terminal/release",
                "terminal/wait_for_exit",
                "terminal/kill",
            ]
            .map(|method| {
                let line = serde_json::to_vec(&serde_json::json!({
                    "jsonrpc": "2.0", "id": method, "method": method,
                    "params": {"sessionId": "original-io-framing"},
                }))
                .unwrap();
                shared.capture_native_frame(&line)
            });
            _ = framed.send(());
            frames
        });
        let progress = observed.recv_timeout(Duration::from_secs(10));
        drop(lifecycle);
        let frames = reader.join().unwrap();
        progress.expect("Original IO must not block subsequent Native stdout frames");
        for frame in frames {
            assert!(frame.evidence.physical_source.is_some());
            assert!(frame.evidence.session_stamp.is_none());
            assert!(frame.evidence.original_request_stamp.is_none());
            assert!(frame.callback_authority.is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn native_callback_framing_waits_for_registry_without_changing_original_stamp() {
        use super::super::test_support::OwnedNativeFixture;
        use crate::acp::establishment::OriginalRequestStamp;
        use std::sync::mpsc;

        for multithread in [false, true] {
            let mut builder = if multithread {
                let mut builder = tokio::runtime::Builder::new_multi_thread();
                builder.worker_threads(2);
                builder
            } else {
                tokio::runtime::Builder::new_current_thread()
            };
            builder.enable_all().build().unwrap().block_on(async {
                for method in ["session/request_permission", "elicitation/create"] {
                    let mut fixture = OwnedNativeFixture::load("original-registry-wait");
                    fixture.begin().await;
                    let request = fixture.read_request().await;
                    assert_eq!(request["method"], "session/load");
                    let receipt = fixture
                        .shared
                        .native_channel
                        .lock()
                        .unwrap()
                        .receipt
                        .clone()
                        .unwrap();
                    let row = fixture
                        .storage
                        .load_instances_complete()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == fixture.attempt.session_id)
                        .unwrap();
                    let expected = OriginalRequestStamp::capture(
                        &receipt,
                        &row,
                        &fixture.storage,
                        Some("original-registry-wait"),
                    )
                    .unwrap();
                    let (waiting, waited) = mpsc::channel();
                    *fixture.shared.test_native_registry_wait.lock().unwrap() = Some(waiting);
                    let (locked, acquired) = mpsc::channel();
                    let shared = Arc::clone(&fixture.shared);
                    let id = fixture.attempt.session_id.clone();
                    let profile = fixture.attempt.profile.clone();
                    let holder = std::thread::spawn(move || {
                        let registry = worker_registry::acquire_registry_lock(&id).unwrap();
                        locked.send(()).unwrap();
                        waited.recv_timeout(Duration::from_secs(10)).unwrap();
                        let storage = crate::session::Storage::open_reference(&profile).unwrap();
                        assert!(storage
                            .try_acquire_instance_lifecycle_lock(&id)
                            .unwrap()
                            .is_none());
                        assert!(shared.native_channel.try_lock().is_ok());
                        assert!(shared.pending_server_calls.try_lock().is_ok());
                        drop(registry);
                    });
                    acquired.recv_timeout(Duration::from_secs(10)).unwrap();
                    let line = serde_json::to_vec(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 19,
                        "method": method,
                        "params": {"sessionId": "original-registry-wait"},
                    }))
                    .unwrap();
                    let captured = fixture.shared.capture_native_frame(&line);
                    holder.join().unwrap();
                    assert_eq!(captured.evidence.original_request_stamp, Some(expected));
                    assert_eq!(captured.evidence.session_stamp, None);
                    assert_eq!(captured.evidence.resource_start_stamp, None);
                    assert_eq!(
                        captured.evidence.physical_source,
                        crate::acp::state::NativePhysicalSource::from_receipt(&receipt),
                    );
                    assert_eq!(captured.request.unwrap().1, method);
                }
            });
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn decision_wire_rechecks_source_after_stdin_wait() {
        use super::super::test_support::OwnedNativeFixture;
        use crate::acp::event_sender::{EventSender, ProjectionState};
        use crate::acp::event_store::{EventStore, ReplayCommit};
        use std::sync::mpsc;

        for (method, case) in ["session/request_permission", "elicitation/create"]
            .into_iter()
            .flat_map(|method| {
                [
                    "live",
                    "registry-busy",
                    "extra-pane-closed",
                    "owner-revoked",
                    "applied-extra-pane-closed",
                    "applied-owner-revoked",
                    "owner-revoked-refusal",
                    "foreign-refusal",
                ]
                .map(|case| (method, case))
            })
        {
            let mut fixture = OwnedNativeFixture::load("original-wire-source");
            fixture.begin().await;
            let load = fixture.read_request().await;
            let applied = case.starts_with("applied-");
            if applied {
                fixture
                    .deliver(&serde_json::json!({"jsonrpc":"2.0","id":load["id"],"result":{}}))
                    .await;
                let ControlBody::SessionReady {
                    receipt,
                    delivery,
                    original_delivery,
                    ..
                } = fixture
                    .wait_for_frame(|frame| matches!(frame, ControlBody::SessionReady { .. }))
                    .await
                else {
                    unreachable!()
                };
                let projection = Arc::new(ProjectionState::new(Some(fixture.attempt.clone())));
                assert!(projection.receipt(receipt.clone(), original_delivery, delivery));
                projection.close_wire(receipt.attempt.id, receipt.replay, delivery);
                let (tx, _rx) = tokio::sync::mpsc::channel(1);
                let sender = EventSender::tracked(tx, projection, Some(receipt.owner));
                let completed = sender.close_establishment(None).await.unwrap();
                let db = tempfile::tempdir().unwrap();
                let journal =
                    EventStore::open(&db.path().join("events.sqlite"), 100, Arc::default())
                        .unwrap();
                let replay = ReplayCommit::new(fixture.attempt.clone(), completed.first);
                journal.seal_establishment(&replay, &completed).unwrap();
                let seal = journal.establishment_seal(&receipt).unwrap();
                let _lifecycle = fixture
                    .storage
                    .acquire_instance_lifecycle_lock(&fixture.attempt.session_id)
                    .unwrap();
                fixture
                    .storage
                    .update(|rows, _| {
                        rows[0].commit_acp_establishment(
                            &fixture.storage,
                            &receipt,
                            &seal,
                            receipt.attempt.context,
                        )?;
                        Ok(())
                    })
                    .unwrap();
            }
            let sid = if case == "foreign-refusal" {
                "foreign-native"
            } else {
                "original-wire-source"
            };
            fixture
                .deliver(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 27,
                    "method": method,
                    "params": {"sessionId": sid},
                }))
                .await;
            let (call_id, attachment_id) = {
                let pending = fixture.shared.pending_server_calls.lock().await;
                let (&id, call) = pending.iter().next().expect("actual callback ticket");
                assert_eq!(call.authority.is_some(), case != "foreign-refusal");
                if let Some((_, context)) = call
                    .authority
                    .as_ref()
                    .and_then(NativeWriteAuthority::callback)
                {
                    assert_eq!(context.has_current_callback(), applied);
                }
                (id, call.attachment_id)
            };
            let stdin = fixture.stdin.lock().await;
            let shared = Arc::clone(&fixture.shared);
            let input = Arc::clone(&fixture.stdin);
            let id = fixture.attempt.session_id.clone();
            let decision = if method == "session/request_permission" {
                serde_json::json!({
                    "outcome": {"outcome": "selected", "optionId": "allow"}
                })
            } else {
                serde_json::json!({"action": "accept", "content": {}})
            };
            let refusal = matches!(case, "owner-revoked-refusal" | "foreign-refusal");
            let refusal_message = if case == "foreign-refusal" {
                "foreign callback source"
            } else {
                "native callback scope is no longer active"
            };
            let outcome = if refusal {
                Err(control_protocol::JsonRpcError::new(-32602, refusal_message))
            } else {
                Ok(decision.clone())
            };
            let response = tokio::spawn(async move {
                shared
                    .resolve_server_call(&input, attachment_id, call_id, outcome, &id)
                    .await;
            });
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if fixture
                        .shared
                        .pending_server_calls
                        .lock()
                        .await
                        .get(&call_id)
                        .is_some_and(|call| call.resolving)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                !response.is_finished(),
                "stdin gate retains actual response ticket"
            );
            let holder = if case == "registry-busy" {
                let (waiting, waited) = mpsc::channel();
                *fixture.shared.test_native_registry_wait.lock().unwrap() = Some(waiting);
                let (locked, acquired) = mpsc::channel();
                let id = fixture.attempt.session_id.clone();
                let profile = fixture.attempt.profile.clone();
                let shared = Arc::clone(&fixture.shared);
                let holder = std::thread::spawn(move || {
                    let registry = worker_registry::acquire_registry_lock(&id).unwrap();
                    locked.send(()).unwrap();
                    // The callback worker has dropped its failed decision guard and
                    // cannot revalidate while this thread retains the registry lock.
                    waited.recv_timeout(Duration::from_secs(10)).unwrap();
                    let storage = crate::session::Storage::open_reference(&profile).unwrap();
                    assert!(storage
                        .try_acquire_instance_lifecycle_lock(&id)
                        .unwrap()
                        .is_some());
                    let pending = shared.pending_server_calls.try_lock().unwrap();
                    assert!(pending.get(&call_id).is_some_and(|call| call.resolving));
                    drop(pending);
                    assert!(shared.native_channel.try_lock().is_ok());
                    drop(registry);
                });
                acquired.recv_timeout(Duration::from_secs(10)).unwrap();
                Some(holder)
            } else {
                None
            };
            if matches!(
                case,
                "extra-pane-closed"
                    | "owner-revoked"
                    | "applied-extra-pane-closed"
                    | "applied-owner-revoked"
            ) {
                // Use the same reserve/release transition as closing a host terminal.
                let _lifecycle = fixture
                    .storage
                    .acquire_instance_lifecycle_lock(&fixture.attempt.session_id)
                    .unwrap();
                let mut row = fixture.storage.load().unwrap().remove(0);
                let before = row.lifecycle_generation;
                row.acquire_lifecycle_reservation(
                    &fixture.storage,
                    crate::session::LifecycleOperation::Stop,
                    None,
                )
                .unwrap();
                row.release_lifecycle_reservation(
                    &fixture.storage,
                    crate::session::LifecycleOperation::Stop,
                )
                .unwrap();
                assert!(row.lifecycle_generation > before);
            }
            if matches!(
                case,
                "owner-revoked" | "applied-owner-revoked" | "owner-revoked-refusal"
            ) {
                let mut replacement = fixture.record.clone();
                replacement.generation += 1;
                worker_registry::save(&replacement).unwrap();
            }
            drop(stdin);
            tokio::time::timeout(Duration::from_secs(10), response)
                .await
                .unwrap()
                .unwrap();
            if let Some(holder) = holder {
                holder.join().unwrap();
            }
            assert!(fixture.shared.pending_server_calls.lock().await.is_empty());
            let fence = serde_json::json!({"jsonrpc": "2.0", "method": "__wire_fence"});
            assert!(
                fixture
                    .shared
                    .write_agent_line(&fixture.stdin, &fence)
                    .await
            );
            let sent = fixture.read_request().await;
            if matches!(case, "owner-revoked" | "applied-owner-revoked") {
                assert_eq!(sent, fence, "revoked source cannot write a decision");
            } else {
                assert_eq!(sent["id"], 27);
                if refusal {
                    assert_eq!(sent["error"]["code"], -32602);
                    assert_eq!(sent["error"]["message"], refusal_message);
                    assert!(
                        sent.get("result").is_none(),
                        "protocol refusal never grants allow or accept"
                    );
                } else {
                    assert_eq!(sent["result"], decision);
                }
                assert_eq!(fixture.read_request().await, fence);
            }
        }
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
    #[serial_test::serial]
    async fn fork_failure_origin_requires_the_correlated_native_response() {
        use super::super::test_support::OwnedNativeFixture;
        let read_sessions_json = |fixture: &OwnedNativeFixture| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(fixture.storage.sessions_path()).unwrap())
                .unwrap()
        };
        for (code, expected_origin, expected_reason) in [
            (
                serde_json::json!(-32603),
                HandshakeFailureOrigin::NativeResponse,
                EstablishmentBlockReason::Rejected,
            ),
            (
                serde_json::json!(-32601),
                HandshakeFailureOrigin::NativeResponse,
                EstablishmentBlockReason::Unsupported,
            ),
            (
                serde_json::json!("invalid"),
                HandshakeFailureOrigin::LocalResult,
                EstablishmentBlockReason::OutcomeUnknown,
            ),
        ] {
            let mut fixture = OwnedNativeFixture::fork("original-parent");
            let mut expected = read_sessions_json(&fixture);
            let dispatch = &mut expected[0]["acp_establishment"]["dispatch"];
            assert_eq!(*dispatch, serde_json::json!("unissued"));
            *dispatch = serde_json::json!("may_have_issued");
            fixture.begin().await;
            let sent = fixture.read_request().await;
            assert_eq!(sent["method"], "session/fork");
            assert_eq!(sent["params"]["sessionId"], "original-parent");
            let id = sent["id"].as_i64().unwrap();
            fixture
                .deliver(&serde_json::json!({
                    "jsonrpc":"2.0","id":id + 100,
                    "error":{"code":-32603,"message":"unrelated native rejection"}
                }))
                .await;
            assert!(fixture
                .shared
                .native_channel
                .lock()
                .unwrap()
                .calls
                .contains_key(&id));
            {
                let handshake = fixture.shared.handshake.lock().await;
                let cached = handshake
                    .session
                    .as_ref()
                    .expect("original attempt is retained");
                assert_eq!(cached.receipt.attempt.as_ref(), fixture.attempt.as_ref());
                assert!(
                    cached.result.is_none(),
                    "an unrelated response cannot finish the fork"
                );
            }
            let response = serde_json::json!({
                "jsonrpc":"2.0","id":id,
                "error":{"code":code,"message":"native fork rejected",
                    "data":{"origin":"native_response","method":"session/fork"}}
            });
            fixture.deliver(&response).await;
            let ControlBody::EstablishmentFailed {
                receipt,
                error,
                origin,
                original_delivery,
                delivery,
            } = fixture
                .wait_for_frame(|frame| matches!(frame, ControlBody::EstablishmentFailed { .. }))
                .await
            else {
                unreachable!()
            };
            assert_eq!(origin, expected_origin);
            assert_eq!(receipt.attempt.as_ref(), fixture.attempt.as_ref());
            assert_eq!(
                receipt.owner,
                crate::acp::runner_lifecycle::RunnerIdentity::from_record(&fixture.record),
            );
            assert!(receipt.owner.birth_fingerprint.is_some());
            assert!(receipt.same_store(Some(&fixture.store)));
            assert_eq!(
                receipt.outcome,
                NativeEstablishmentOutcome::Failed {
                    reason: expected_reason,
                }
            );
            assert!(original_delivery);
            assert!(receipt.replay.closed);
            assert!(!receipt.replay.lost);
            assert_eq!(receipt.replay.notifications, 0);
            assert!(delivery.matches(receipt.replay));
            if expected_origin == HandshakeFailureOrigin::NativeResponse {
                assert_eq!(error.as_ref(), &response["error"]);
            } else {
                assert_eq!(error["message"], "invalid native handshake response");
            }
            fixture.wait_for_frame(|frame| matches!(frame,
                ControlBody::Notify { method, .. } if SessionReplayed::matches_method(method)
            )).await;
            {
                let handshake = fixture.shared.handshake.lock().await;
                let cached = handshake
                    .session
                    .as_ref()
                    .expect("failure must retain the original cache");
                assert_eq!(cached.receipt.as_ref(), receipt.as_ref());
                assert!(matches!(&cached.result, Some(Err(cached_error))
                    if cached_error.as_ref() == error.as_ref()));
            }
            assert!(fixture
                .shared
                .native_channel
                .lock()
                .unwrap()
                .calls
                .is_empty());
            assert!(fixture.shared.acp_session_id().await.is_none());
            assert_eq!(read_sessions_json(&fixture), expected);
            fixture.replay_same_request().await;
            fixture.assert_no_requests_before_fence().await;
            assert!(fixture
                .shared
                .native_channel
                .lock()
                .unwrap()
                .calls
                .is_empty());
            let current = worker_registry::load_strict(&fixture.record.session_id)
                .unwrap()
                .unwrap();
            assert_eq!(
                crate::acp::runner_lifecycle::RunnerIdentity::from_record(&current),
                receipt.owner,
            );
        }

        let mut fixture = OwnedNativeFixture::fork("original-parent");
        let mut expected = read_sessions_json(&fixture);
        expected[0]["acp_establishment"]["dispatch"] = serde_json::json!("may_have_issued");
        fixture.kill_native();
        fixture.begin().await;
        let ControlBody::EstablishmentFailed {
            receipt, origin, ..
        } = fixture
            .wait_for_frame(|frame| matches!(frame, ControlBody::EstablishmentFailed { .. }))
            .await
        else {
            unreachable!()
        };
        assert_eq!(origin, HandshakeFailureOrigin::LocalTransport);
        assert_eq!(
            receipt.outcome,
            NativeEstablishmentOutcome::Failed {
                reason: EstablishmentBlockReason::OutcomeUnknown,
            }
        );
        assert_eq!(receipt.attempt.as_ref(), fixture.attempt.as_ref());
        assert!(receipt.same_store(Some(&fixture.store)));
        assert!(!receipt.replay.closed);
        assert!(fixture
            .shared
            .native_channel
            .lock()
            .unwrap()
            .calls
            .is_empty());
        assert!(fixture.shared.acp_session_id().await.is_none());
        {
            let handshake = fixture.shared.handshake.lock().await;
            let cached = handshake
                .session
                .as_ref()
                .expect("transport failure retains the attempt");
            assert!(matches!(&cached.result, Some(Err(_))));
        }
        let failures = |frames: Vec<ControlBody>| {
            frames
                .into_iter()
                .filter(|frame| {
                    matches!(frame, ControlBody::EstablishmentFailed {
                    receipt: replay, origin: HandshakeFailureOrigin::LocalTransport, ..
                } if replay.attempt.id == receipt.attempt.id)
                })
                .count()
        };
        let before = failures(fixture.frames().await);
        fixture.replay_same_request().await;
        assert_eq!(failures(fixture.frames().await), before + 1);
        assert_eq!(read_sessions_json(&fixture), expected);
    }

    #[test]
    fn handshake_failure_origin_requires_a_genuine_error_response() {
        let rejected = handshake_result(serde_json::json!({
            "jsonrpc":"2.0","id":1,
            "error":{"code":-32603,"message":"native rejection","data":{"origin":"local_transport"}}
        }))
        .unwrap_err();
        assert_eq!(rejected.origin, HandshakeFailureOrigin::NativeResponse);
        assert_eq!(rejected.error["message"], "native rejection");
        for invalid in [
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32603,"message":"ambiguous"}}),
            serde_json::json!({"jsonrpc":"2.0","id":1,"error":{"code":"-32603","message":"invalid","data":{"origin":"native_response"}}}),
            serde_json::json!({"id":1,"error":{"code":-32603,"message":"invalid protocol"}}),
            serde_json::json!({"jsonrpc":"2.0","id":1}),
        ] {
            assert_eq!(
                handshake_result(invalid).unwrap_err().origin,
                HandshakeFailureOrigin::LocalResult
            );
        }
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
        channel.push(DeliveryScope::Persistent, QueuedKind::AgentReply, wire(16));
        channel.push(DeliveryScope::Persistent, QueuedKind::Notify, wire(8));
        channel.push(DeliveryScope::Persistent, QueuedKind::Notify, wire(8));
        channel.push(
            DeliveryScope::Persistent,
            QueuedKind::PromptCompleted(7),
            wire(16),
        );
        let budget = control_protocol::MAX_CONTROL_QUEUE_BYTES
            - control_protocol::MAX_NATIVE_LOSS_FRAME_BYTES
            - MAX_SHED_MARKER_BYTES;

        assert!(channel.make_room(QueuedKind::AgentReply, budget - 32));
        assert_eq!(channel.queued_bytes, 32);
        assert_eq!(channel.queue.len(), 2);
        assert!(channel
            .queue
            .iter()
            .all(|frame| frame.kind != QueuedKind::Notify));
        assert!(
            !channel.make_room(QueuedKind::AgentReply, budget - 31),
            "correlation frames must apply backpressure rather than be evicted"
        );
    }

    #[test]
    fn shed_adapter_frames_keep_position_but_do_not_replay_native_ordinals() {
        let attempt_id = uuid::Uuid::new_v4().to_string().parse().unwrap();
        let mut channel = ControlChannel {
            adapter_frames: 5,
            replay: Some(NativeReplayAccount {
                attempt_id,
                notifications: 2,
                open: false,
                lost: false,
            }),
            ..ControlChannel::default()
        };
        let scope = DeliveryScope::Persistent;
        let wire = Arc::<[u8]>::from(vec![0; 128]);
        channel.push_projected(
            scope,
            QueuedKind::Notify,
            Arc::clone(&wire),
            Some(control_protocol::NativeReplayFrame {
                attempt_id,
                ordinal: 1,
            }),
            1,
        );
        channel.push(scope, QueuedKind::Notify, Arc::clone(&wire));
        channel.push_projected(
            scope,
            QueuedKind::Notify,
            wire,
            Some(control_protocol::NativeReplayFrame {
                attempt_id,
                ordinal: 2,
            }),
            1,
        );
        let budget = control_protocol::MAX_CONTROL_QUEUE_BYTES
            - control_protocol::MAX_NATIVE_LOSS_FRAME_BYTES
            - MAX_SHED_MARKER_BYTES;
        assert!(channel.make_room(QueuedKind::AgentReply, budget - 256 - MAX_SHED_MARKER_BYTES));
        assert_eq!(channel.unreplayed_adapter_frames(), 3);
        assert_eq!(channel.queue.len(), 3);
        let marker = &channel.queue[0];
        assert_eq!(marker.kind, QueuedKind::AdapterFramesShed);
        assert_eq!(marker.replay, None);
        assert_eq!(
            serde_json::from_slice::<ControlBody>(&marker.wire[4..]).unwrap(),
            ControlBody::AdapterFramesShed { count: 1 },
        );
        assert_eq!(channel.queue[1].adapter_frames, 0);
        assert_eq!(channel.queue[2].replay.unwrap().ordinal, 2);
        assert!(channel.replay.unwrap().lost);
    }

    /// Every adapter frame the daemon is told about: the reply's offset, the
    /// frames it receives, and the counts its markers carry.
    async fn replayed_adapter_frames(shared: &RunnerShared, attachment: u64) -> (u64, bool) {
        let mut total = 0;
        let mut replay_barrier = false;
        while let Some((id, wire)) = shared.next_outbound(attachment).await {
            match serde_json::from_slice(&wire[4..]).unwrap() {
                ControlBody::SessionReady { adapter_frames, .. } => total += adapter_frames,
                ControlBody::AdapterFramesShed { count } => total += count,
                ControlBody::Notify { method, params, .. }
                    if method == "session/update"
                        && aoe_meta::session_update_of(&params)
                            .is_some_and(|u| !aoe_meta::is_anchored(u)) =>
                {
                    total += 1;
                }
                ControlBody::Notify { method, .. } if SessionReplayed::matches_method(&method) => {
                    replay_barrier = true;
                }
                _ => {}
            }
            shared.commit_outbound(attachment, id).await;
        }
        (total, replay_barrier)
    }

    fn adapter_frame() -> ControlBody {
        ControlBody::Notify {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId":"s","update":{
                "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}}}),
            replay: None,
            evidence: Default::default(),
        }
    }

    async fn enqueue_adapter_frames(shared: &RunnerShared, count: usize) {
        let frame = adapter_frame();
        for _ in 0..count {
            shared
                .enqueue(DeliveryScope::Persistent, QueuedKind::Notify, frame.clone())
                .await;
        }
    }

    fn ready_frame(fixture: &super::super::test_support::OwnedNativeFixture) -> ControlBody {
        let replay = crate::acp::establishment::NativeReplayClosure {
            notifications: 0,
            closed: true,
            lost: false,
        };
        let receipt = Arc::new(NativeEstablishmentReceipt {
            attempt: Arc::clone(&fixture.attempt),
            owner: crate::acp::runner_lifecycle::RunnerIdentity::from_record(&fixture.record),
            store: Some(fixture.store.clone()),
            transcript_shared_with_cli: Some(true),
            outcome: NativeEstablishmentOutcome::Succeeded {
                session_id: "s".into(),
            },
            replay,
        });
        ControlBody::SessionReady {
            acp_session_id: "s".into(),
            result: Arc::new(serde_json::json!({})),
            native_channel: NativeChannelAvailability::Available,
            postimage: receipt
                .postimage(fixture.attempt.context)
                .ok()
                .map(Arc::new),
            receipt,
            original_delivery: false,
            delivery: NativeReplayDelivery::original(replay),
            local_failure: None,
            adapter_frames: 0,
            turn_signals_kept: false,
            wakeup_leases: Vec::new(),
            wakeup_lease_order: None,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn child_heartbeat_is_observed_only_for_a_unique_written_root_prompt() {
        use crate::acp::establishment::NativeRequestScope;
        use crate::acp::protocol::{AcpPromptObservation, AcpPromptWindowId};

        let fixture = super::super::test_support::OwnedNativeFixture::load("s");
        let shared = &fixture.shared;
        let ControlBody::SessionReady { receipt, .. } = ready_frame(&fixture) else {
            unreachable!()
        };
        let window_id = AcpPromptWindowId::new();
        let pending = |write| NativePendingCall {
            target: NativeReplyTarget::Prompt,
            scope: NativeRequestScope::Original {
                attempt: Arc::clone(&receipt.attempt),
                owner: receipt.owner,
                store: receipt.store.clone().map(Arc::new),
                operation: None,
            },
            receipt: Some(Arc::clone(&receipt)),
            write,
            window: Some(NativePromptWindow {
                id: window_id,
                uncertain_output: false,
            }),
        };
        {
            let mut native = shared.native_channel.lock().unwrap();
            native.receipt = Some(Arc::clone(&receipt));
            native
                .calls
                .insert(1, pending(NativeWriteProgress::Prefix(1)));
        }
        let child = br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"child"}}}}"#;
        let old_evidence = shared.capture_native_frame(child).evidence;
        assert!(old_evidence.child_prompt_window_id.is_none());
        let serialized = serde_json::to_value(old_evidence).unwrap();
        assert!(serialized.get("child_prompt_window_id").is_none());
        assert_eq!(
            serde_json::from_value::<control_protocol::NativeNotifyEvidence>(serialized).unwrap(),
            old_evidence,
        );

        shared
            .native_channel
            .lock()
            .unwrap()
            .calls
            .get_mut(&1)
            .unwrap()
            .write = NativeWriteProgress::Complete;
        let evidence = shared.capture_native_frame(child).evidence;
        assert_eq!(evidence.child_prompt_window_id, Some(window_id));
        assert_eq!(
            evidence.prompt_observation,
            Some(AcpPromptObservation::NoWrittenPrompt)
        );
        assert!(
            !shared.native_channel.lock().unwrap().calls[&1]
                .window
                .as_ref()
                .unwrap()
                .uncertain_output
        );

        shared
            .native_channel
            .lock()
            .unwrap()
            .calls
            .insert(2, pending(NativeWriteProgress::Complete));
        assert!(shared
            .capture_native_frame(child)
            .evidence
            .child_prompt_window_id
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_turn_replays_dated_and_latest_undated_with_receipt_evidence() {
        use crate::acp::establishment::NativeRequestScope;
        use crate::acp::protocol::{AcpPromptObservation, AcpPromptWindowId};
        use serde_json::json;

        let fixture = super::super::test_support::OwnedNativeFixture::load("s");
        let shared = &fixture.shared;
        let ControlBody::SessionReady { receipt, .. } = ready_frame(&fixture) else {
            unreachable!()
        };
        let window_id = AcpPromptWindowId::new();
        let evidence = control_protocol::NativeNotifyEvidence {
            physical_source: crate::acp::state::NativePhysicalSource::from_receipt(&receipt),
            prompt_observation: Some(AcpPromptObservation::Written { window_id }),
            ..Default::default()
        };
        let attachment = shared.begin_attachment().await;
        {
            let mut channel = shared.control.lock().await;
            channel.session_announced = true;
            channel.prompt_head = Some(control_protocol::NativePromptHead {
                prompt_req_id: 1,
                scope: NativeRequestScope::Observation,
                window_id,
            });
        }
        for (at, limit) in [
            (
                1000_i64,
                json!({"status": "rejected", "resets_at": "2100-01-01T00:00:00Z"}),
            ),
            (2000, json!({"status": "rejected"})),
            (3000, json!({"status": "rejected", "window": ""})),
        ] {
            let params = json!(["s", {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "do not replay this"},
                "_meta": {"aoe": {"v": 4, "rate_limit": limit}}
            }, {aoe_meta::RECEIVED_AT_META: at}]);
            assert!(
                shared
                    .enqueue_native(
                        DeliveryScope::Persistent,
                        QueuedKind::Notify,
                        ControlBody::Notify {
                            method: "session/update".into(),
                            params,
                            replay: None,
                            evidence,
                        },
                        NativePublication::Dispatch,
                    )
                    .await
            );
            let (entry, _) = shared.next_outbound(attachment).await.unwrap();
            shared.commit_outbound(attachment, entry).await;
        }
        shared
            .disconnect_control(attachment, &fixture.stdin, "s")
            .await;
        shared.begin_attachment().await;
        let frames = queued(shared).await;
        let times: Vec<_> = frames
            .iter()
            .map(|frame| {
                let ControlBody::Notify {
                    params,
                    evidence: replay_evidence,
                    replay: None,
                    ..
                } = frame
                else {
                    panic!("{frame:?}");
                };
                assert_eq!(*replay_evidence, evidence);
                assert_eq!(params["update"]["content"]["text"], "");
                params["_meta"][aoe_meta::RECEIVED_AT_META]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        assert_eq!(times, [1000, 3000]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn full_detached_backlog_preserves_reattach_with_kept_turn_signals() {
        use super::super::connection::handle_control_connection;
        use super::super::test_support::OwnedNativeFixture;
        use crate::acp::establishment::NativeRequestScope;
        use crate::acp::protocol::{AcpPromptObservation, AcpPromptWindowId};
        use serde_json::json;

        let mut fixture = OwnedNativeFixture::load("s");
        let shared = Arc::clone(&fixture.shared);
        let initialized = json!({"protocolVersion": 1});
        shared.handshake.lock().await.initialized = Some(initialized.clone());
        fixture.begin().await;
        let load = fixture.read_request().await;
        assert_eq!(load["method"], "session/load");
        fixture
            .deliver(&json!({"jsonrpc": "2.0", "id": load["id"], "result": {}}))
            .await;

        let original = shared.control.lock().await.active_attachment.unwrap();
        let (id, wire) = shared.next_outbound(original).await.unwrap();
        let ControlBody::SessionReady { receipt, .. } = serde_json::from_slice(&wire[4..]).unwrap()
        else {
            panic!("expected the original establishment receipt");
        };
        shared.commit_outbound(original, id).await;
        assert_eq!(replayed_adapter_frames(&shared, original).await, (0, true));

        let window_id = AcpPromptWindowId::new();
        let prompt_req_id = 17;
        shared.control.lock().await.prompt_head = Some(control_protocol::NativePromptHead {
            prompt_req_id,
            scope: NativeRequestScope::Observation,
            window_id,
        });
        let evidence = control_protocol::NativeNotifyEvidence {
            physical_source: crate::acp::state::NativePhysicalSource::from_receipt(&receipt),
            prompt_observation: Some(AcpPromptObservation::Written { window_id }),
            ..Default::default()
        };
        let scope = DeliveryScope::Persistent;
        let windows = ["5h", "7d"];
        for window in windows {
            assert!(
                shared
                    .enqueue_native(
                        scope,
                        QueuedKind::Notify,
                        ControlBody::Notify {
                            method: "session/update".into(),
                            params: json!({"sessionId": "s", "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": "already delivered"},
                                "_meta": {"aoe": {"v": 4, "rate_limit": {
                                    "status": "rejected", "window": window
                                }}}
                            }}),
                            replay: None,
                            evidence,
                        },
                        NativePublication::Dispatch,
                    )
                    .await
            );
            let (id, _) = shared.next_outbound(original).await.unwrap();
            shared.commit_outbound(original, id).await;
        }
        let completion = ControlBody::PromptCompleted {
            prompt_req_id,
            outcome: PromptOutcome::Aborted,
            evidence: None,
        };
        assert!(
            shared
                .enqueue(
                    scope,
                    QueuedKind::PromptCompleted(prompt_req_id),
                    completion.clone(),
                )
                .await
        );
        let (id, _) = shared.next_outbound(original).await.unwrap();
        shared.commit_outbound(original, id).await;
        shared
            .disconnect_control(original, &fixture.stdin, "s")
            .await;

        let cap = control_protocol::MAX_CONTROL_QUEUE_FRAMES;
        enqueue_adapter_frames(&shared, cap).await;
        let (queued_frames, _) = shared.control_queue_depth().await;
        let (socket, mut daemon) = tokio::net::UnixStream::pair().unwrap();
        let runner = tokio::spawn(handle_control_connection(
            socket,
            Arc::clone(&shared),
            Arc::clone(&fixture.stdin),
            "s".into(),
        ));

        tokio::time::timeout(Duration::from_secs(10), async {
            use control_protocol::{read_frame, write_frame};
            assert!(matches!(
                read_frame(&mut daemon).await.unwrap().unwrap(),
                ControlBody::Hello { prompt_head: Some(head), .. } if head.window_id == window_id
            ));
            write_frame(
                &mut daemon,
                &ControlBody::Attach {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                },
            )
            .await
            .unwrap();
            write_frame(&mut daemon, &ControlBody::Initialize { request: json!({}) })
                .await
                .unwrap();
            assert_eq!(
                read_frame(&mut daemon).await.unwrap().unwrap(),
                ControlBody::Initialized {
                    result: initialized
                }
            );
            write_frame(&mut daemon, &ControlBody::ResumeSession)
                .await
                .unwrap();
            let ready = read_frame(&mut daemon).await.unwrap().unwrap();
            let ControlBody::SessionReady {
                receipt: resumed,
                delivery,
                turn_signals_kept: true,
                adapter_frames: 0,
                original_delivery: false,
                ..
            } = ready
            else {
                panic!("expected the cached session before buffered output, got {ready:?}");
            };
            assert_eq!(resumed, receipt);
            assert!(delivery.matches(receipt.replay) && !delivery.lost);

            for window in windows {
                let frame = read_frame(&mut daemon).await.unwrap().unwrap();
                let ControlBody::Notify {
                    method,
                    params,
                    replay: None,
                    evidence: retained,
                } = frame
                else {
                    panic!("expected retained turn metadata, got {frame:?}");
                };
                assert_eq!(method, "session/update");
                assert_eq!(retained, evidence);
                assert_eq!(params["update"]["content"]["text"], "");
                assert_eq!(
                    params["update"]["_meta"]["aoe"]["rate_limit"]["window"],
                    window
                );
            }
            assert_eq!(read_frame(&mut daemon).await.unwrap().unwrap(), completion);

            let mut updates = 0;
            let mut shed = 0;
            loop {
                match read_frame(&mut daemon).await.unwrap().unwrap() {
                    ControlBody::AdapterFramesShed { count } => shed += count,
                    ControlBody::Notify {
                        method,
                        params,
                        replay: None,
                        ..
                    } if SessionReplayed::matches_method(&method) => {
                        let marker: SessionReplayed = serde_json::from_value(params).unwrap();
                        assert_eq!(marker.attempt_id, receipt.attempt.id);
                        assert_eq!(marker.closure, receipt.replay);
                        assert_eq!(marker.delivery, delivery);
                        break;
                    }
                    frame => {
                        assert_eq!(frame, adapter_frame());
                        updates += 1;
                    }
                }
            }
            assert_eq!(queued_frames + windows.len() + 1, cap);
            assert!(shed > 0 && updates > 0);
            assert_eq!(updates + shed, cap as u64);
            drop(daemon);
            assert!(!runner.await.unwrap());
        })
        .await
        .expect("full replay must not block reattach");
        fixture.assert_no_requests_before_fence().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn detached_adapter_shedding_survives_the_session_reply_and_replay_barrier() {
        let fixture = super::super::test_support::OwnedNativeFixture::load("s");
        let shared = &fixture.shared;
        let cap = control_protocol::MAX_CONTROL_QUEUE_FRAMES;
        enqueue_adapter_frames(shared, cap + 10).await;
        let attachment = shared.begin_attachment().await;
        shared
            .enqueue_handshake(attachment, ready_frame(&fixture), false)
            .await;

        // Count a blocked update only when admitted, not ahead of the backlog.
        let pending = shared.enqueue(
            DeliveryScope::Persistent,
            QueuedKind::Notify,
            adapter_frame(),
        );
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("full announced attachment must apply backpressure"),
            _ = std::future::ready(()) => {}
        }

        let produced = shared.control.lock().await.adapter_frames;
        assert_eq!(produced, cap as u64 + 10);
        let (id, wire) = shared.next_outbound(attachment).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<ControlBody>(&wire[4..]).unwrap(),
            ControlBody::SessionReady {
                adapter_frames: 0,
                ..
            }
        ));
        shared.commit_outbound(attachment, id).await;
        let (id, wire) = shared.next_outbound(attachment).await.unwrap();
        let ControlBody::AdapterFramesShed { count } = serde_json::from_slice(&wire[4..]).unwrap()
        else {
            panic!("the shed prefix must precede unshed updates and the barrier");
        };
        shared.commit_outbound(attachment, id).await;
        let (replayed, replay_barrier) = replayed_adapter_frames(shared, attachment).await;
        assert!(replay_barrier);
        assert_eq!(count + replayed, produced);
        assert!(pending.await);
        assert_eq!(
            replayed_adapter_frames(shared, attachment).await,
            (1, false)
        );
        assert_eq!(shared.control.lock().await.adapter_frames, produced + 1);
    }

    #[tokio::test]
    async fn a_full_unsheddable_queue_keeps_a_bounded_tail_marker() {
        let shared = RunnerShared::new(None);
        let cap = control_protocol::MAX_CONTROL_QUEUE_FRAMES;
        let scope = DeliveryScope::Persistent;
        let wire = Arc::<[u8]>::from(&[0; 8][..]);
        {
            let mut channel = shared.control.lock().await;
            for _ in 0..cap {
                channel.push(scope, QueuedKind::AgentReply, Arc::clone(&wire));
            }
        }
        enqueue_adapter_frames(&shared, 2).await;
        let channel = shared.control.lock().await;
        assert_eq!(channel.queue.len(), cap + 1);
        assert_eq!(channel.adapter_frames, 2);
        assert_eq!(channel.unreplayed_adapter_frames(), 0);
        let tail = channel.queue.back().unwrap();
        assert_eq!(tail.kind, QueuedKind::AdapterFramesShed);
        assert_eq!(
            serde_json::from_slice::<ControlBody>(&tail.wire[4..]).unwrap(),
            ControlBody::AdapterFramesShed { count: 2 }
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_ready_excludes_frames_flushed_to_the_current_attachment_before_reply() {
        let fixture = super::super::test_support::OwnedNativeFixture::load("s");
        let shared = &fixture.shared;
        let scope = DeliveryScope::Persistent;
        let first = shared.begin_attachment().await;
        shared.control.lock().await.session_announced = true;
        enqueue_adapter_frames(shared, 1).await;
        let (id, _) = shared.next_outbound(first).await.unwrap();
        shared.commit_outbound(first, id).await;
        shared.control.lock().await.purge_attachment(first);

        let second = shared.begin_attachment().await;
        enqueue_adapter_frames(shared, 1).await;
        shared
            .control
            .lock()
            .await
            .record_dropped_adapter_frame(scope);
        enqueue_adapter_frames(shared, 1).await;
        assert!(shared.next_outbound(second).await.is_none());

        // Native loss lifts the SessionReady gate so buffered updates can
        // drain even when a cached result has not yet been requested.
        shared.observe_native_loss(NativeChannelLossCause::StdoutEof);
        let (id, wire) = shared.next_outbound(second).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<ControlBody>(&wire[4..]).unwrap(),
            ControlBody::Notify { method, .. } if method == "session/update"
        ));
        shared.commit_outbound(second, id).await;
        let (id, wire) = shared.next_outbound(second).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<ControlBody>(&wire[4..]).unwrap(),
            ControlBody::AdapterFramesShed { count: 1 }
        );
        shared.commit_outbound(second, id).await;

        shared
            .enqueue_handshake(second, ready_frame(&fixture), false)
            .await;
        let (id, wire) = shared.next_outbound(second).await.unwrap();
        assert!(matches!(
            serde_json::from_slice::<ControlBody>(&wire[4..]).unwrap(),
            ControlBody::SessionReady {
                adapter_frames: 1,
                ..
            }
        ));
        shared.commit_outbound(second, id).await;
        assert_eq!(replayed_adapter_frames(shared, second).await, (1, true));
    }

    #[tokio::test]
    async fn outbound_frame_remains_queued_until_write_commit() {
        let shared = RunnerShared::new(None);
        shared
            .enqueue(
                DeliveryScope::Persistent,
                QueuedKind::PromptCompleted(7),
                ControlBody::PromptCompleted {
                    prompt_req_id: 7,
                    outcome: PromptOutcome::Aborted,
                    evidence: None,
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
    async fn disconnect_fences_late_replies_without_consuming_the_new_observation() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let old_attachment = shared.begin_attachment().await;
        assert!(
            shared
                .enqueue(
                    DeliveryScope::Attachment(old_attachment),
                    QueuedKind::Handshake,
                    ControlBody::Initialized {
                        result: serde_json::json!({})
                    },
                )
                .await
        );
        shared
            .issue_agent_call(
                &stdin,
                old_attachment,
                9,
                "session/list",
                serde_json::json!({}),
                crate::acp::establishment::NativeRequestScope::Observation,
            )
            .await;
        let first = read_agent_stdin(&stdin, &mut child).await;
        let first: serde_json::Value = serde_json::from_str(first.trim()).unwrap();
        let first_id = first["id"].as_i64().unwrap();
        shared.disconnect_control(old_attachment, &stdin, "s").await;
        let current_attachment = shared.begin_attachment().await;
        assert!(
            !shared
                .enqueue(
                    DeliveryScope::Attachment(old_attachment),
                    QueuedKind::Handshake,
                    ControlBody::Initialized {
                        result: serde_json::json!({"stale": true})
                    },
                )
                .await
        );
        shared
            .issue_agent_call(
                &stdin,
                current_attachment,
                5,
                "session/list",
                serde_json::json!({}),
                crate::acp::establishment::NativeRequestScope::Observation,
            )
            .await;
        let second = read_agent_stdin(&stdin, &mut child).await;
        let second: serde_json::Value = serde_json::from_str(second.trim()).unwrap();
        let second_id = second["id"].as_i64().unwrap();
        assert_ne!(first_id, second_id);
        let old = serde_json::json!({"jsonrpc":"2.0","id":first_id,
            "error":{"code":-32001,"message":"old attachment"}});
        shared
            .deliver_line(&serde_json::to_vec(&old).unwrap(), &stdin)
            .await;
        assert!(queued(&shared).await.is_empty());
        assert!(shared
            .native_channel
            .lock()
            .unwrap()
            .calls
            .contains_key(&second_id));
        let current = serde_json::json!({"jsonrpc":"2.0","id":second_id,
            "error":{"code":-32000,"message":"current observation failed"}});
        shared
            .deliver_line(&serde_json::to_vec(&current).unwrap(), &stdin)
            .await;
        let frames = queued(&shared).await;
        assert!(matches!(frames.as_slice(),
            [ControlBody::AgentError { call_id: 5, error, origin: AgentErrorOrigin::Adapter }] if error.code == -32000));
        assert!(shared.native_channel.lock().unwrap().calls.is_empty());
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
                attachment_id.wrapping_add(1),
                call_id,
                Ok(serde_json::json!({"content": "wrong attachment"})),
                "s",
            )
            .await;
        let held_stdin = stdin.lock().await;
        let first = shared.resolve_server_call(
            &stdin,
            attachment_id,
            call_id,
            Ok(serde_json::json!({"content": "x"})),
            "s",
        );
        tokio::pin!(first);
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(!queued(&shared)
            .await
            .iter()
            .any(|frame| matches!(frame, ControlBody::ServerCallSettled { .. })));
        drop(held_stdin);
        assert!(first.await);
        shared
            .resolve_server_call(
                &stdin,
                attachment_id,
                call_id,
                Ok(serde_json::json!({"content": "y"})),
                "s",
            )
            .await;
        let frames = queued(&shared).await;
        let settlements: Vec<_> = frames
            .iter()
            .filter_map(|frame| match frame {
                ControlBody::ServerCallSettled { call_id } => Some(*call_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            settlements,
            [call_id],
            "one actual terminal reverse attempt"
        );
        let written = read_agent_stdin(&stdin, &mut child).await;
        assert_eq!(
            written.trim().lines().count(),
            1,
            "exactly one response reached the agent: {written}"
        );
        shared.disconnect_control(attachment_id, &stdin, "s").await;
        shared.begin_attachment().await;
        assert!(
            queued(&shared).await.is_empty(),
            "settlement cannot replay to a replacement"
        );
    }

    #[tokio::test]
    async fn reverse_settlement_follows_a_failed_native_write() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let attachment_id = shared.begin_attachment().await;
        shared
            .deliver_line(
                br#"{"jsonrpc":"2.0","id":3,"method":"fs/read_text_file","params":{}}"#,
                &stdin,
            )
            .await;
        let call_id = *shared
            .pending_server_calls
            .lock()
            .await
            .keys()
            .next()
            .unwrap();
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        assert!(
            shared
                .resolve_server_call(
                    &stdin,
                    attachment_id,
                    call_id,
                    Ok(serde_json::json!({"content": "not delivered"})),
                    "s",
                )
                .await
        );
        assert_eq!(
            shared.native_loss(),
            Some(NativeChannelLossCause::WriteFailed)
        );
        let frames = queued(&shared).await;
        let settlements: Vec<_> = frames
            .iter()
            .filter_map(|frame| match frame {
                ControlBody::ServerCallSettled { call_id } => Some(*call_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            settlements,
            [call_id],
            "settlement does not imply write success"
        );
        assert!(shared.pending_server_calls.lock().await.is_empty());
    }

    #[tokio::test]
    async fn full_control_queue_requires_connection_cleanup_after_reverse_write() {
        let (shared, stdin, mut child) = shared_with_stdin().await;
        let attachment_id = shared.begin_attachment().await;
        shared
            .deliver_line(
                br#"{"jsonrpc":"2.0","id":3,"method":"fs/read_text_file","params":{}}"#,
                &stdin,
            )
            .await;
        let call_id = *shared
            .pending_server_calls
            .lock()
            .await
            .keys()
            .next()
            .unwrap();
        {
            let mut channel = shared.control.lock().await;
            let wire = Arc::clone(&channel.queue.front().expect("actual reverse call").wire);
            // Saturate only this fixture's queue; no writer consumes these entries.
            while channel.queue.len() < control_protocol::MAX_CONTROL_QUEUE_FRAMES {
                channel.push(
                    DeliveryScope::Attachment(attachment_id),
                    QueuedKind::ServerCall,
                    Arc::clone(&wire),
                );
            }
        }
        let keep_connection = tokio::time::timeout(
            Duration::from_secs(10),
            shared.resolve_server_call(
                &stdin,
                attachment_id,
                call_id,
                Ok(serde_json::json!({"content": "x"})),
                "s",
            ),
        )
        .await
        .expect("terminal settlement cannot wait for queue space");
        assert!(
            !keep_connection,
            "the caller must close the original control socket"
        );
        assert!(shared.pending_server_calls.lock().await.is_empty());
        assert!(!queued(&shared)
            .await
            .iter()
            .any(|frame| matches!(frame, ControlBody::ServerCallSettled { .. })));
        let written = read_agent_stdin(&stdin, &mut child).await;
        let sent: serde_json::Value = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(
            sent["result"]["content"], "x",
            "the actual Native write already ended"
        );
        shared.disconnect_control(attachment_id, &stdin, "s").await;
        assert!(queued(&shared).await.is_empty());
    }

    #[test]
    fn recovery_leases_enforce_id_byte_limit_before_retention() {
        for (id, retained) in [
            ("é".repeat(MAX_RECOVERY_ID_BYTES / 2 + 1), false),
            ("é".repeat(MAX_RECOVERY_ID_BYTES / 2), true),
        ] {
            let mut channel = ControlChannel::default();
            channel.leases.0 = "root".into();
            let now_ms = crate::time::Timestamp::now().as_millis();
            let arrival = LeaseArrival::from_update(
                &serde_json::json!({
                    "sessionId": "root",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": ""},
                        "_meta": {"aoe": {
                            "v": 4,
                            "key": "recovery",
                            "wakeup": {"at": "2030-01-01T00:00:00Z"},
                            "lease": {
                                "id": id,
                                "kind": "task",
                                "op": "acquire",
                                "ttl_ms": 60000
                            }
                        }}
                    }
                }),
                None,
                true,
            );
            channel.observe_lease(arrival, 1, now_ms);
            assert_eq!(channel.leases.1.working(now_ms), retained);
            assert!(!channel.leases.1.working_besides_wakeups(now_ms));
            assert_eq!(
                channel.leases.1.wakeup_only_ids(),
                if retained { vec![id] } else { Vec::new() }
            );
        }
    }

    #[tokio::test]
    async fn only_the_root_session_marks_a_wakeup_lease() {
        let (shared, stdin, _child) = shared_with_stdin().await;
        shared.control.lock().await.leases.0 = "root".into();
        for session in ["child", "root"] {
            let aoe = serde_json::json!({"v": 4, "key": session,
                "wakeup": {"at": "2030-01-01T00:00:00Z"},
                "lease": {"id": session, "kind": "task", "op": "acquire", "ttl_ms": 60000}});
            let line = serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": ""},
                    "_meta": {"aoe": aoe}}}});
            shared
                .deliver_line(line.to_string().as_bytes(), &stdin)
                .await;
        }
        let mut channel = shared.control.lock().await;
        while let Some(queued) = channel.queue.pop_front() {
            channel.observe_lease(queued.lease_arrival, queued.adapter_frames, 0);
        }
        assert_eq!(channel.leases.1.wakeup_only_ids(), ["root"]);
    }
}
