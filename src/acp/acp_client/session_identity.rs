//! Native session admission, selected only by the connection lifecycle.

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    RequestId, SessionId, SessionNotification, SessionUpdate, StateUpdate, SubagentUpdate,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{
    Agent, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex as StateMutex;
use tokio::sync::{oneshot, Notify, RwLock, RwLockReadGuard};

use super::errors::acp_internal_error;
use crate::acp::control_protocol::{
    PromptCompletedMarker, SessionReplayed, MAX_CONTROL_QUEUE_BYTES, MAX_CONTROL_QUEUE_FRAMES,
};
use crate::acp::state::{AuthStatus, AUTH_STATUS_UPDATE_METHOD};

// The replayed backlog a reattach flushes is exactly the runner's detached
// control queue, so this buffer is sized against the same contract: a
// legitimate reattach must accept the whole flushed queue rather than be
// killed for a backlog the runner was entitled to hold. Charge original control
// frame bytes: typed schema serialization can expand the native representation.
// Direct stdio has no detached queue and bounds its typed notification payload.
const MAX_PENDING_UPDATES: usize = MAX_CONTROL_QUEUE_FRAMES;
const MAX_PENDING_BYTES: usize = MAX_CONTROL_QUEUE_BYTES;

// Bounds the child routes one connection holds at once.
pub(super) const MAX_CHILDREN: usize = 256;

// Only the daemon control reader writes this synthetic transport field.
pub(super) const CONTROL_FRAME_BYTES_FIELD: &str = "__aoe_control_frame_bytes";

// Shares the adapter stream: a forged marker only misorders that adapter's own
// transcript, within the adapter's trust domain.
pub(super) const ADAPTER_FRAMES_SHED_METHOD: &str = "_aoe/adapter_frames_shed";

/// Every agent-side notification the connection admits, on one handler.
///
/// The SDK renders its whole handler chain per inbound message
/// (`trace!(handler = ?handler.describe_chain())`), and each link nests the
/// links below it through `{:?}`, so the rendered description roughly doubles
/// per added link. One more `on_receive_notification` therefore doubles the
/// per-notification cost of a replay, so new agent-side notifications join
/// this type rather than extending the chain.
#[derive(Clone, Debug)]
pub(super) enum SessionIngressNotification {
    Update(serde_json::Value),
    /// Runner-minted barrier marking the end of a session/load replay (#4016).
    Replayed(SessionReplayed),
    /// Daemon-minted barrier committing a local or adopted prompt outcome.
    PromptCompleted(PromptCompletedMarker),
    /// `_auth/status_update`: the agent's own identity. Connection-scoped, so
    /// it carries no session id and never passes the ingress fence (#4241).
    AuthStatus(AuthStatus),
    /// Runner-shed adapter frames, injected where they were dropped so their
    /// numbers credit in stream order.
    AdapterFramesShed(u64),
}

/// Params of `_auth/status_update`. Unknown fields, including the upstream
/// `vendor` bag, are dropped here rather than persisted.
#[derive(serde::Deserialize)]
struct AuthStatusParams {
    #[serde(rename = "authStatus")]
    auth_status: AuthStatus,
}

impl JsonRpcMessage for SessionIngressNotification {
    fn matches_method(method: &str) -> bool {
        SessionNotification::matches_method(method)
            || SessionReplayed::matches_method(method)
            || PromptCompletedMarker::matches_method(method)
            || method == AUTH_STATUS_UPDATE_METHOD
            || method == ADAPTER_FRAMES_SHED_METHOD
    }

    fn method(&self) -> &str {
        match self {
            Self::Update(_) => "session/update",
            Self::Replayed(marker) => marker.method(),
            Self::PromptCompleted(marker) => marker.method(),
            Self::AuthStatus(_) => AUTH_STATUS_UPDATE_METHOD,
            Self::AdapterFramesShed(_) => ADAPTER_FRAMES_SHED_METHOD,
        }
    }

    fn to_untyped_message(&self) -> agent_client_protocol::Result<UntypedMessage> {
        match self {
            Self::Update(params) => UntypedMessage::new(self.method(), params),
            Self::Replayed(marker) => marker.to_untyped_message(),
            Self::PromptCompleted(marker) => marker.to_untyped_message(),
            Self::AuthStatus(status) => {
                UntypedMessage::new(self.method(), serde_json::json!({ "authStatus": status }))
            }
            Self::AdapterFramesShed(count) => {
                UntypedMessage::new(self.method(), serde_json::json!({ "count": count }))
            }
        }
    }

    fn parse_message(
        method: &str,
        params: &serde_json::Value,
    ) -> agent_client_protocol::Result<Self> {
        if SessionReplayed::matches_method(method) {
            return Ok(Self::Replayed(SessionReplayed::parse_message(
                method, params,
            )?));
        }
        if PromptCompletedMarker::matches_method(method) {
            return Ok(Self::PromptCompleted(PromptCompletedMarker::parse_message(
                method, params,
            )?));
        }
        if method == AUTH_STATUS_UPDATE_METHOD {
            let parsed: AuthStatusParams = serde_json::from_value(params.clone())?;
            return Ok(Self::AuthStatus(parsed.auth_status));
        }
        if method == ADAPTER_FRAMES_SHED_METHOD {
            let count = params["count"]
                .as_u64()
                .ok_or_else(agent_client_protocol::Error::invalid_params)?;
            return Ok(Self::AdapterFramesShed(count));
        }
        if !SessionNotification::matches_method(method) {
            return Err(agent_client_protocol::Error::method_not_found());
        }
        Ok(Self::Update(params.clone()))
    }
}

impl JsonRpcNotification for SessionIngressNotification {}

impl SessionIngressNotification {
    /// Decode a `session/update` payload, splitting off the daemon reader's
    /// control frame byte count.
    pub(super) fn decode_update(
        mut params: serde_json::Value,
        control_transport: bool,
    ) -> agent_client_protocol::Result<(SessionNotification, Option<usize>)> {
        let invalid = |error: serde_json::Error| {
            agent_client_protocol::Error::invalid_params().data(error.to_string())
        };
        let wire_bytes = if control_transport {
            let claim = match &mut params {
                serde_json::Value::Object(fields) => fields.remove(CONTROL_FRAME_BYTES_FIELD),
                serde_json::Value::Array(fields) => fields.pop(),
                _ => None,
            }
            .ok_or_else(|| {
                agent_client_protocol::Error::invalid_params()
                    .data("missing control frame byte count")
            })?;
            Some(serde_json::from_value(claim).map_err(invalid)?)
        } else {
            None
        };
        Ok((serde_json::from_value(params).map_err(invalid)?, wire_bytes))
    }
}

#[derive(Default)]
pub(super) struct SessionIngress {
    state: StateMutex<IdentityState>,
    pub(super) fence: RwLock<()>,
    /// Requests awaiting the human with the fence released.
    parked: AtomicUsize,
    changed: Notify,
    failure: Notify,
}

#[derive(Default)]
struct IdentityState {
    current: Option<SessionId>,
    /// Subagent sessions announced by an admitted session. Routing metadata
    /// only; titles and state live in the reduced event state.
    children: HashMap<SessionId, ChildRoute>,
    /// Routes evicted at the cap, so a re-announcement keeps its capability.
    evicted: Tombstones,
    pending: Option<Establishment>,
    generation: u64,
    failed: bool,
    /// Adapter frames dropped for another session id. They still hold a
    /// position in the proxy's connection-wide numbering.
    discarded_adapter_frames: u64,
    /// A new subagent was refused at the route cap since the last drain.
    route_limit_hit: bool,
    /// Monotonic stamp source for `ChildRoute::idle_since`.
    idle_clock: u64,
}

fn is_adapter_frame(notification: &SessionNotification) -> bool {
    !serde_json::to_value(&notification.update)
        .is_ok_and(|update| crate::acp::aoe_meta::is_anchored(&update))
}

/// Evicted child ids with their `cancel_capable`, bounded at `MAX_CHILDREN`.
#[derive(Default)]
struct Tombstones {
    order: VecDeque<SessionId>,
    capable: HashMap<SessionId, bool>,
}

impl Tombstones {
    fn insert(&mut self, id: SessionId, capable: bool) {
        if self.capable.insert(id.clone(), capable).is_none() {
            self.order.push_back(id);
        }
        if self.order.len() > MAX_CHILDREN {
            if let Some(oldest) = self.order.pop_front() {
                self.capable.remove(&oldest);
            }
        }
    }

    fn take(&mut self, id: &SessionId) -> Option<bool> {
        let capable = self.capable.remove(id)?;
        self.order.retain(|queued| queued != id);
        Some(capable)
    }
}

/// A frame admitted for the current session or one of its subagents. Its
/// child identity is decided here: the ordering gate may hold it past its
/// route's eviction.
#[derive(Debug)]
pub(super) struct Admitted {
    pub(super) notification: SessionNotification,
    pub(super) from_child: bool,
    /// A `subagent_update` whose child is routed under this frame's session.
    pub(super) announced: bool,
    pub(super) delegation: Option<Delegation>,
}

/// The routed child on one side of a `session_message` between a session and
/// its child.
#[derive(Debug, PartialEq)]
pub(super) enum Delegation {
    ToChild(SessionId),
    FromChild(SessionId),
}

impl Admitted {
    /// Call right after `register_child` saw `notification`.
    fn new(
        notification: SessionNotification,
        root: Option<&SessionId>,
        children: &HashMap<SessionId, ChildRoute>,
    ) -> Self {
        let announced = match &notification.update {
            SessionUpdate::SubagentUpdate(update) => children
                .get(&update.session_id)
                .is_some_and(|route| route.parent == notification.session_id),
            _ => false,
        };
        let session = &notification.session_id;
        let child_of_session = |id: &SessionId| {
            children
                .get(id)
                .is_some_and(|route| route.parent == *session)
        };
        let delegation = match &notification.update {
            SessionUpdate::SessionMessage(message) => {
                match (&message.sender_session_id, &message.recipient_session_id) {
                    (MaybeUndefined::Value(sender), MaybeUndefined::Value(recipient)) => {
                        if sender == session && child_of_session(recipient) {
                            Some(Delegation::ToChild(recipient.clone()))
                        } else if recipient == session && child_of_session(sender) {
                            Some(Delegation::FromChild(sender.clone()))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        Self {
            from_child: root != Some(session),
            announced,
            delegation,
            notification,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ChildRoute {
    pub(super) parent: SessionId,
    pub(super) cancel_capable: bool,
    /// Stamp of when its delivered state went idle; only idle leaves may be
    /// evicted at the cap.
    idle_since: Option<u64>,
}

/// Which sessions a request handler may act for.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum RequestPolicy {
    /// Handlers that resolve paths or processes against the root session's
    /// own workspace.
    ParentOnly,
    ParentOrChild,
}

/// An admitted session's `subagent_update` admits the child it names, so a
/// child cannot be routable before its parent announced it, and a live route
/// cannot be re-parented. At the cap, when `evict` is set, the longest-idle
/// leaf route is removed; only leaves go, so no live descendant is orphaned
/// and no loop can form. An evicted id may be re-announced under any admitted
/// parent; an announcement that omits capabilities then inherits the evicted
/// route's. Returns true when the cap refused a new child.
fn register_child(
    children: &mut HashMap<SessionId, ChildRoute>,
    evicted: &mut Tombstones,
    root: Option<&SessionId>,
    notification: &SessionNotification,
    evict: bool,
) -> bool {
    let SessionUpdate::SubagentUpdate(update) = &notification.update else {
        return false;
    };
    let parent = &notification.session_id;
    let child = &update.session_id;
    if Some(parent) != root && !children.contains_key(parent) {
        return false;
    }
    if child == parent || Some(child) == root {
        return false;
    }
    let mut retained = None;
    match children.get(child) {
        Some(existing) if existing.parent != *parent => return false,
        None if children.len() >= MAX_CHILDREN => {
            // Evict an idle leaf so finished subagents do not starve new ones.
            let parents: HashSet<&SessionId> = children.values().map(|r| &r.parent).collect();
            let idle = children
                .iter()
                .filter(|(id, _)| evict && *id != parent && !parents.contains(id))
                .filter_map(|(id, route)| Some((route.idle_since?, id)))
                .min_by_key(|(since, _)| *since)
                .map(|(_, id)| id.clone());
            let Some(idle) = idle else {
                tracing::warn!(
                    target: "acp.protocol",
                    child = %child.0,
                    limit = MAX_CHILDREN,
                    "subagent route limit reached; ignoring announcement"
                );
                return true;
            };
            // Taken before the victim's tombstone can push it out of the bounded set.
            retained = evicted.take(child);
            tracing::debug!(
                target: "acp.protocol",
                evicted = %idle.0,
                new_child = %child.0,
                "evicted idle subagent route at the cap"
            );
            if let Some(route) = children.remove(&idle) {
                evicted.insert(idle, route.cancel_capable);
            }
        }
        _ => {}
    }
    let route = match children.entry(child.clone()) {
        Entry::Occupied(route) => route.into_mut(),
        Entry::Vacant(slot) => slot.insert(ChildRoute {
            parent: parent.clone(),
            cancel_capable: retained.or_else(|| evicted.take(child)).unwrap_or(false),
            idle_since: None,
        }),
    };
    route.cancel_capable = cancel_capable(update, route.cancel_capable);
    // Only delivery stamps idle, but any admitted non-idle state pins the route
    // now, even if the ordering gate holds that frame.
    if !matches!(
        update.state,
        MaybeUndefined::Undefined | MaybeUndefined::Value(StateUpdate::Idle(_))
    ) {
        route.idle_since = None;
    }
    false
}

fn cancel_capable(update: &SubagentUpdate, current: bool) -> bool {
    match &update.capabilities {
        MaybeUndefined::Undefined => current,
        MaybeUndefined::Null => false,
        MaybeUndefined::Value(capabilities) => capabilities.cancel.is_some(),
    }
}

struct Establishment {
    generation: u64,
    candidate: Option<SessionId>,
    updates: Vec<SessionNotification>,
    encoded_bytes: usize,
}

/// Count encoded pending payload without retaining a second copy.
struct PendingByteCount {
    written: usize,
    limit: usize,
}

impl std::io::Write for PendingByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.written = self
            .written
            .checked_add(bytes.len())
            .filter(|written| *written <= self.limit)
            .ok_or(std::io::ErrorKind::WriteZero)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(PartialEq)]
enum RequestAdmission {
    Reject,
    /// A registered child asked for something only the root session may do.
    RootOnly,
    AwaitCommit,
    Active,
}

impl SessionIngress {
    pub(super) fn new(current: Option<SessionId>) -> Self {
        Self {
            state: StateMutex::new(IdentityState {
                current,
                ..IdentityState::default()
            }),
            ..Self::default()
        }
    }

    pub(super) fn current(&self) -> Option<SessionId> {
        self.state.lock().unwrap().current.clone()
    }

    /// Called under the mutation fence, or before the connection starts.
    pub(super) fn begin(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        let generation = state.generation;
        state.pending = Some(Establishment {
            generation,
            candidate: None,
            updates: Vec::new(),
            encoded_bytes: 0,
        });
        generation
    }

    /// Publish a response fact under the wire's ordering barrier, not an update's ID.
    pub(super) fn resolve(&self, generation: Option<u64>, id: SessionId) {
        let mut state = self.state.lock().unwrap();
        if !state.failed {
            if let Some(pending) = state.pending.as_mut() {
                if generation.is_none_or(|generation| generation == pending.generation) {
                    pending.candidate = Some(id);
                }
            }
        }
    }

    /// Caller retains the fence through boundary publication and returned replay.
    pub(super) fn finish(
        &self,
        id: Option<SessionId>,
    ) -> agent_client_protocol::Result<Vec<Admitted>> {
        let mut state = self.state.lock().unwrap();
        if state.failed {
            return Err(Self::overflow_error());
        }
        let pending = state
            .pending
            .take()
            .map(|pending| pending.updates)
            .unwrap_or_default();
        // A failed reset keeps its session, so its children stay routable.
        let (mut children, mut evicted) = if state.current == id {
            (
                std::mem::take(&mut state.children),
                std::mem::take(&mut state.evicted),
            )
        } else {
            Default::default()
        };
        // Wire order: an announcement admits the child frames after it.
        let mut updates = Vec::with_capacity(pending.len());
        let mut discarded = 0;
        // A refusal from the session being replaced is not this session's.
        let mut limit_hit = state.current == id && state.route_limit_hit;
        for notification in pending {
            if Some(&notification.session_id) == id.as_ref()
                || children.contains_key(&notification.session_id)
            {
                limit_hit |= register_child(
                    &mut children,
                    &mut evicted,
                    id.as_ref(),
                    &notification,
                    false,
                );
                updates.push(Admitted::new(notification, id.as_ref(), &children));
            } else if is_adapter_frame(&notification) {
                discarded += 1;
            }
        }
        state.discarded_adapter_frames = state.discarded_adapter_frames.saturating_add(discarded);
        state.route_limit_hit = limit_hit;
        state.current = id;
        state.children = children;
        state.evicted = evicted;
        drop(state);
        self.changed.notify_waiters();
        Ok(updates)
    }

    /// Share admission through effects; identity transitions require exclusive access.
    pub(super) async fn notification(
        &self,
        notification: SessionNotification,
        wire_bytes: Option<usize>,
    ) -> agent_client_protocol::Result<Option<(Admitted, RwLockReadGuard<'_, ()>)>> {
        let Some(admitted) = self.route(notification, wire_bytes)? else {
            return Ok(None);
        };
        let guard = self.fence.read().await;
        Ok(self
            .route(admitted.notification, wire_bytes)?
            .map(|admitted| (admitted, guard)))
    }

    fn route(
        &self,
        notification: SessionNotification,
        wire_bytes: Option<usize>,
    ) -> agent_client_protocol::Result<Option<Admitted>> {
        let mut state = self.state.lock().unwrap();
        if state.failed {
            return Ok(None);
        }
        if let Some(pending) = state.pending.as_mut() {
            // No encoded-size work on the established per-token path.
            let size = if pending.updates.len() >= MAX_PENDING_UPDATES {
                None
            } else if let Some(size) = wire_bytes {
                (size <= MAX_PENDING_BYTES - pending.encoded_bytes).then_some(size)
            } else {
                // Stdio has no detached control queue; bound its typed payload.
                let mut count = PendingByteCount {
                    written: 0,
                    limit: MAX_PENDING_BYTES - pending.encoded_bytes,
                };
                serde_json::to_writer(&mut count, &notification)
                    .ok()
                    .map(|()| count.written)
            };
            let Some(size) = size else {
                pending.updates.clear();
                pending.encoded_bytes = 0;
                state.failed = true;
                drop(state);
                self.changed.notify_waiters();
                self.failure.notify_one();
                return Err(Self::overflow_error());
            };
            pending.encoded_bytes += size;
            pending.updates.push(notification);
            return Ok(None);
        }
        if state.current.as_ref() != Some(&notification.session_id)
            && !state.children.contains_key(&notification.session_id)
        {
            if is_adapter_frame(&notification) {
                state.discarded_adapter_frames = state.discarded_adapter_frames.saturating_add(1);
            }
            return Ok(None);
        }
        // Registered under the state lock so the next child frame cannot
        // reach the fence before its route exists.
        let IdentityState {
            current,
            children,
            evicted,
            route_limit_hit,
            ..
        } = &mut *state;
        *route_limit_hit |=
            register_child(children, evicted, current.as_ref(), &notification, true);
        Ok(Some(Admitted::new(
            notification,
            current.as_ref(),
            children,
        )))
    }

    /// Stamp a delivered idle announcement's route evictable. Admission never
    /// does, so a held or duplicate announcement cannot make a route evictable.
    pub(super) fn mark_delivered(&self, parent: &SessionId, update: &SubagentUpdate) {
        let mut state = self.state.lock().unwrap();
        let IdentityState {
            children,
            idle_clock,
            ..
        } = &mut *state;
        let Some(route) = children
            .get_mut(&update.session_id)
            .filter(|route| route.parent == *parent)
        else {
            return;
        };
        match &update.state {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Value(StateUpdate::Idle(_)) => {
                if route.idle_since.is_none() {
                    *idle_clock += 1;
                    route.idle_since = Some(*idle_clock);
                }
            }
            MaybeUndefined::Null | MaybeUndefined::Value(_) => route.idle_since = None,
        }
    }

    /// Frames the runner numbered before this connection received any: they
    /// count like frames dropped here, ahead of every frame that follows.
    pub(super) fn skip_adapter_frames(&self, n: u64) {
        let mut state = self.state.lock().unwrap();
        state.discarded_adapter_frames = state.discarded_adapter_frames.saturating_add(n);
    }

    /// The adapter frames dropped since the last call.
    pub(super) fn take_discarded_adapter_frames(&self) -> u64 {
        std::mem::take(&mut self.state.lock().unwrap().discarded_adapter_frames)
    }

    /// Whether the route cap refused a new subagent since the last call.
    pub(super) fn take_route_limit_hit(&self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().route_limit_hit)
    }

    /// Route of a subagent session as of now; a later live frame may evict it.
    pub(super) fn child_route(&self, id: &SessionId) -> Option<ChildRoute> {
        self.state.lock().unwrap().children.get(id).cloned()
    }

    fn request_admission(&self, id: &SessionId, policy: RequestPolicy) -> RequestAdmission {
        let state = self.state.lock().unwrap();
        if state.failed {
            return RequestAdmission::Reject;
        }
        if let Some(pending) = state.pending.as_ref() {
            return if pending.candidate.as_ref() == Some(id) {
                RequestAdmission::AwaitCommit
            } else {
                RequestAdmission::Reject
            };
        }
        if state.current.as_ref() == Some(id) {
            RequestAdmission::Active
        } else if state.children.contains_key(id) {
            match policy {
                RequestPolicy::ParentOrChild => RequestAdmission::Active,
                RequestPolicy::ParentOnly => RequestAdmission::RootOnly,
            }
        } else {
            RequestAdmission::Reject
        }
    }

    /// Mark a request as waiting on the human. Call while holding the fence,
    /// so a transition that takes the fence next sees it.
    pub(super) fn park(&self) -> ParkedRequest<'_> {
        self.parked.fetch_add(1, Ordering::AcqRel);
        ParkedRequest(self)
    }

    pub(super) fn has_parked(&self) -> bool {
        self.parked.load(Ordering::Acquire) > 0
    }

    /// Whether `id` is still admitted, for a handler that released the fence
    /// across a wait and must not answer for a replaced session.
    pub(super) fn still_admitted(&self, id: &SessionId, policy: RequestPolicy) -> bool {
        self.request_admission(id, policy) == RequestAdmission::Active
    }

    pub(super) async fn request(
        &self,
        id: &SessionId,
        policy: RequestPolicy,
    ) -> agent_client_protocol::Result<RwLockReadGuard<'_, ()>> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.request_admission(id, policy) {
                RequestAdmission::Reject => {
                    let mut error = agent_client_protocol::Error::invalid_params();
                    error.message = "sessionId does not identify the active native session".into();
                    return Err(error);
                }
                RequestAdmission::RootOnly => {
                    let mut error = agent_client_protocol::Error::invalid_params();
                    error.message = "subagent sessions cannot make this request".into();
                    return Err(error);
                }
                RequestAdmission::AwaitCommit => changed.await,
                RequestAdmission::Active => {
                    let guard = self.fence.read().await;
                    if self.request_admission(id, policy) == RequestAdmission::Active {
                        return Ok(guard);
                    }
                    drop(guard);
                }
            }
        }
    }

    pub(super) async fn failed(&self) -> agent_client_protocol::Error {
        loop {
            let failed = self.failure.notified();
            tokio::pin!(failed);
            failed.as_mut().enable();
            if self.state.lock().unwrap().failed {
                return Self::overflow_error();
            }
            failed.await;
        }
    }

    fn overflow_error() -> agent_client_protocol::Error {
        acp_internal_error("pending native session updates exceed replay capacity".into())
    }
}

pub(super) struct ParkedRequest<'a>(&'a SessionIngress);

impl Drop for ParkedRequest<'_> {
    fn drop(&mut self) {
        self.0.parked.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CancelOrderedRequest {
    connection: ConnectionTo<Agent>,
    id: RequestId,
    settled: Arc<AtomicBool>,
}

impl Drop for CancelOrderedRequest {
    fn drop(&mut self) {
        if !self.settled.swap(true, Ordering::AcqRel) {
            let _ = self.connection.send_cancel_request(self.id.clone());
        }
    }
}

#[derive(Debug)]
pub(super) enum SessionRequestError {
    Refused(agent_client_protocol::Error),
    Unconfirmed(agent_client_protocol::Error),
}

impl SessionRequestError {
    pub(super) fn into_acp_error(self) -> agent_client_protocol::Error {
        match self {
            Self::Refused(error) | Self::Unconfirmed(error) => error,
        }
    }
}

/// Resolve the minted identity before dispatching the adapter's subsequent callbacks.
pub(super) async fn ordered_session_request<Req>(
    connection: &ConnectionTo<Agent>,
    ingress: &Arc<SessionIngress>,
    generation: u64,
    request: Req,
    native_id: fn(&Req::Response) -> SessionId,
    through_runner: bool,
) -> Result<Req::Response, SessionRequestError>
where
    Req: JsonRpcRequest,
    Req::Response: Send + 'static,
{
    // Decode after receiving the raw success, so a malformed success cannot look like a refusal.
    let request = request
        .to_untyped_message()
        .map_err(SessionRequestError::Refused)?;
    let method = request.method().to_owned();
    let prepared = connection.prepare_request(request);
    let settled = Arc::new(AtomicBool::new(false));
    let _cancel = CancelOrderedRequest {
        connection: connection.clone(),
        id: prepared.id().clone(),
        settled: settled.clone(),
    };
    let ingress = ingress.clone();
    let (tx, rx) = oneshot::channel();
    prepared
        .on_receiving_result(move |result| async move {
            settled.store(true, Ordering::Release);
            let result = match result {
                Ok(value) => Req::Response::from_json(&method, value)
                    .map_err(SessionRequestError::Unconfirmed),
                Err(mut error) => {
                    if agent_client_protocol::is_connection_terminated(&error)
                        || agent_client_protocol::is_incoming_transport_closed(&error)
                        || (through_runner && super::control::take_reset_unconfirmed(&mut error))
                    {
                        Err(SessionRequestError::Unconfirmed(error))
                    } else {
                        Err(SessionRequestError::Refused(error))
                    }
                }
            };
            if let Ok(response) = result.as_ref() {
                ingress.resolve(Some(generation), native_id(response));
            }
            let _ = tx.send(result);
            Ok(())
        })
        .map_err(SessionRequestError::Refused)?;
    rx.await.map_err(|_| {
        SessionRequestError::Unconfirmed(acp_internal_error(
            "session response waiter closed".into(),
        ))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::test_helpers::text_chunk;
    use crate::acp::state::AuthStatusKind;

    fn notif(id: &str) -> SessionNotification {
        SessionNotification::new(id.to_string(), text_chunk("x", None))
    }

    #[test]
    fn cancel_capable_follows_the_capabilities_field() {
        // Table: absent keeps the current value, null clears it, an object
        // is capable only when it carries `cancel`.
        let cases = [
            ("undefined keeps true", None, true, true),
            ("undefined keeps false", None, false, false),
            (
                "null clears true",
                Some(serde_json::Value::Null),
                true,
                false,
            ),
            (
                "null keeps false",
                Some(serde_json::Value::Null),
                false,
                false,
            ),
            (
                "cancel sets from false",
                Some(serde_json::json!({"cancel": {}})),
                false,
                true,
            ),
            (
                "cancel keeps true",
                Some(serde_json::json!({"cancel": {}})),
                true,
                true,
            ),
            (
                "no cancel clears true",
                Some(serde_json::json!({})),
                true,
                false,
            ),
            (
                "no cancel keeps false",
                Some(serde_json::json!({})),
                false,
                false,
            ),
        ];
        for (name, capabilities, current, expected) in cases {
            let mut update = serde_json::json!({"sessionId": "child"});
            if let Some(capabilities) = capabilities {
                update["capabilities"] = capabilities;
            }
            let update: SubagentUpdate = serde_json::from_value(update).unwrap();
            assert_eq!(cancel_capable(&update, current), expected, "{name}");
        }
    }

    #[test]
    fn dropped_old_session_frames_keep_their_adapter_position() {
        let ingress = SessionIngress::default();
        ingress
            .finish(Some(SessionId::from("old".to_string())))
            .unwrap();
        ingress.begin();
        // Buffered during the reset, then dropped at the commit.
        assert!(ingress.route(notif("old"), None).unwrap().is_none());
        let mut tailer = notif("old");
        let anchored =
            serde_json::json!({"aoe": {"v": 3, "key": "t", "after_adapter_sequence": 2}});
        if let agent_client_protocol::v1::schema::SessionUpdate::AgentMessageChunk(chunk) =
            &mut tailer.update
        {
            chunk.meta = anchored.as_object().cloned();
        }
        assert!(ingress.route(tailer, None).unwrap().is_none());
        ingress
            .finish(Some(SessionId::from("new".to_string())))
            .unwrap();
        assert_eq!(
            ingress.take_discarded_adapter_frames(),
            1,
            "tailer frames take no number"
        );
        // A late old-session frame is dropped as well.
        assert!(ingress.route(notif("old"), None).unwrap().is_none());
        assert_eq!(ingress.take_discarded_adapter_frames(), 1);
        assert_eq!(ingress.take_discarded_adapter_frames(), 0, "drained");
    }

    #[test]
    fn runner_reported_adapter_frames_add_to_dropped_ones() {
        let ingress = SessionIngress::new(Some(SessionId::from("cur".to_string())));
        ingress.skip_adapter_frames(2);
        assert!(ingress.route(notif("other"), None).unwrap().is_none());
        assert_eq!(ingress.take_discarded_adapter_frames(), 3);
    }

    #[test]
    fn auth_status_update_parses_without_a_session_id() {
        // Table: the wire payloads the extension can send, including a kind
        // added after this code was written and the vendor bag it drops.
        let cases = [
            (
                "subscription",
                serde_json::json!({"authStatus": {
                    "kind": "account",
                    "label": "Claude Max",
                    "account": {"email": "a@b.co", "organization": "Acme", "plan": "max"},
                }}),
                AuthStatusKind::Account,
                "Claude Max",
            ),
            (
                "api key, vendor bag dropped",
                serde_json::json!({"authStatus": {
                    "kind": "api_key",
                    "label": "Anthropic API key",
                    "detail": "apiKeyHelper",
                    "vendor": {"claudeCode": {"anything": [1, 2, 3]}},
                }}),
                AuthStatusKind::ApiKey,
                "Anthropic API key",
            ),
            (
                "logged out",
                serde_json::json!({"authStatus": {"kind": "none", "label": "Not logged in"}}),
                AuthStatusKind::None,
                "Not logged in",
            ),
            (
                "kind added upstream later",
                serde_json::json!({"authStatus": {"kind": "quantum", "label": "Future Auth"}}),
                AuthStatusKind::Unknown,
                "Future Auth",
            ),
        ];
        for (name, params, kind, label) in cases {
            let parsed =
                SessionIngressNotification::parse_message(AUTH_STATUS_UPDATE_METHOD, &params)
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
            let SessionIngressNotification::AuthStatus(status) = parsed else {
                panic!("{name}: expected AuthStatus");
            };
            assert_eq!(status.kind, kind, "{name}");
            assert_eq!(status.label, label, "{name}");
        }
        assert!(SessionIngressNotification::matches_method(
            AUTH_STATUS_UPDATE_METHOD
        ));
    }

    #[tokio::test]
    async fn pending_replay_and_wire_budget_are_bounded() {
        let ingress = SessionIngress::new(Some(SessionId::from("s")));
        let guard = ingress.fence.write().await;
        let mut admission =
            std::pin::pin!(ingress.notification(notif("s"), Some(MAX_PENDING_BYTES / 2)));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        ingress.begin();
        drop(guard);
        assert!(admission.await.unwrap().is_none());
        assert!(ingress
            .notification(notif("s"), Some(MAX_PENDING_BYTES / 2))
            .await
            .unwrap()
            .is_none());
        assert!(ingress.notification(notif("s"), Some(1)).await.is_err());
        assert!(futures_util::poll!(std::pin::pin!(ingress.failed())).is_ready());
        assert!(ingress.finish(Some(SessionId::from("s"))).is_err());

        // The budget accepts its exact ceiling.
        {
            let ingress = SessionIngress::default();
            ingress.begin();
            for _ in 0..2 {
                ingress
                    .route(notif("s"), Some(MAX_PENDING_BYTES / 2))
                    .unwrap();
            }
            assert_eq!(ingress.finish(Some(SessionId::from("s"))).unwrap().len(), 2);
        }

        {
            let ingress = SessionIngress::default();
            ingress.begin();
            for _ in 0..MAX_CONTROL_QUEUE_FRAMES {
                ingress
                    .route(notif("s"), None)
                    .expect("a full detach-queue backlog fits");
            }
            let replay = ingress
                .finish(Some(SessionId::from("s")))
                .expect("commit succeeds");
            assert_eq!(replay.len(), MAX_CONTROL_QUEUE_FRAMES);

            // Past that contract the buffer stays bounded: an overflow fails the
            // attach rather than growing without limit.
            {
                let ingress = SessionIngress::default();
                ingress.begin();
                for _ in 0..MAX_CONTROL_QUEUE_FRAMES {
                    ingress.route(notif("s"), None).expect("under the cap");
                }
                assert!(ingress.route(notif("s"), None).is_err());
            }
        }
    }

    #[tokio::test]
    async fn admitted_callbacks_share_progress_but_exclude_identity_writes() {
        use futures_util::FutureExt as _;
        let ingress = SessionIngress::new(Some(SessionId::from("old")));
        let old = SessionId::from("old");
        let request = ingress
            .request(&old, RequestPolicy::ParentOnly)
            .await
            .unwrap();
        let notification = ingress
            .notification(notif("old"), None)
            .now_or_never()
            .expect("progress cannot wait for a human response")
            .unwrap()
            .unwrap();
        drop(notification);
        let second = ingress
            .request(&old, RequestPolicy::ParentOnly)
            .now_or_never()
            .expect("another admitted callback shares the session")
            .unwrap();
        drop(second);
        let mut transition = std::pin::pin!(ingress.fence.write());
        assert!(futures_util::poll!(transition.as_mut()).is_pending());
        let mut stale = std::pin::pin!(ingress.request(&old, RequestPolicy::ParentOnly));
        assert!(
            futures_util::poll!(stale.as_mut()).is_pending(),
            "queued writer excludes later readers"
        );
        drop(request);
        let transition = transition.await;
        ingress.begin();
        ingress.finish(Some(SessionId::from("new"))).unwrap();
        drop(transition);
        assert!(
            stale.await.is_err(),
            "old admission must be rechecked after the write"
        );
    }

    #[tokio::test]
    async fn candidate_callback_waits_without_blocking_commit_write() {
        let ingress = SessionIngress::default();
        let generation = {
            let _guard = ingress.fence.write().await;
            ingress.begin()
        };
        let id = SessionId::from("new");
        ingress.resolve(Some(generation), id.clone());
        let mut request = std::pin::pin!(ingress.request(&id, RequestPolicy::ParentOnly));
        assert!(futures_util::poll!(request.as_mut()).is_pending());
        let commit = ingress
            .fence
            .try_write()
            .expect("AwaitCommit holds no read guard");
        ingress.finish(Some(id.clone())).unwrap();
        assert!(
            futures_util::poll!(request.as_mut()).is_pending(),
            "callback cannot overtake commit replay"
        );
        drop(commit);
        let admitted = request.await.unwrap();
        drop(admitted);
    }

    fn announce(parent: &str, child: &str) -> SessionNotification {
        announce_in_state(parent, child, serde_json::Value::Null)
    }

    fn announce_in_state(
        parent: &str,
        child: &str,
        state: serde_json::Value,
    ) -> SessionNotification {
        let mut update =
            serde_json::json!({ "sessionUpdate": "subagent_update", "sessionId": child });
        if !state.is_null() {
            update["state"] = state;
        }
        serde_json::from_value(serde_json::json!({ "sessionId": parent, "update": update }))
            .expect("subagent_update")
    }

    /// Admits `n` and delivers it at once, as the ordering gate does an
    /// unordered frame.
    async fn admitted(ingress: &SessionIngress, n: SessionNotification) -> bool {
        let Some((admitted, _guard)) = ingress.notification(n, None).await.unwrap() else {
            return false;
        };
        if let SessionUpdate::SubagentUpdate(update) = &admitted.notification.update {
            ingress.mark_delivered(&admitted.notification.session_id, update);
        }
        true
    }

    #[tokio::test]
    async fn an_announced_child_is_routed_and_an_unannounced_one_is_not() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        assert!(!admitted(&ingress, notif("c1")).await);
        assert!(admitted(&ingress, announce("root", "c1")).await);
        assert!(admitted(&ingress, notif("c1")).await);
        // Grandchildren hang off an admitted child; a stranger cannot adopt one.
        assert!(admitted(&ingress, announce("c1", "c2")).await);
        assert!(admitted(&ingress, notif("c2")).await);
        assert!(!admitted(&ingress, announce("stranger", "c3")).await);
        assert!(!admitted(&ingress, notif("c3")).await);
        // No re-parenting, self-parenting, or adopting the root.
        for (parent, child) in [("root", "c2"), ("c1", "c1"), ("c1", "root")] {
            admitted(&ingress, announce(parent, child)).await;
        }
        for (id, expected) in [("c2", Some("c1")), ("c1", Some("root")), ("root", None)] {
            let route = ingress.child_route(&SessionId::from(id));
            assert_eq!(
                route.map(|r| r.parent),
                expected.map(SessionId::from),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn an_idle_child_is_evicted_at_the_cap_for_a_new_one() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        for i in 0..MAX_CHILDREN {
            let state = serde_json::json!({ "state": "idle" });
            admitted(&ingress, announce_in_state("root", &format!("c{i}"), state)).await;
        }
        assert!(admitted(&ingress, announce("root", "new")).await);
        assert!(admitted(&ingress, notif("new")).await);
        assert_eq!(ingress.state.lock().unwrap().children.len(), MAX_CHILDREN);
    }

    fn announce_capable(
        parent: &str,
        child: &str,
        capabilities: serde_json::Value,
    ) -> SessionNotification {
        let mut n = serde_json::to_value(announce_in_state(
            parent,
            child,
            serde_json::json!({ "state": "idle" }),
        ))
        .unwrap();
        n["update"]["capabilities"] = capabilities;
        serde_json::from_value(n).expect("subagent_update")
    }

    /// Fills the cap with idle children, the first announced cancel-capable.
    async fn full_with_capable_first() -> SessionIngress {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        let capable = serde_json::json!({ "cancel": {} });
        admitted(&ingress, announce_capable("root", "c0", capable)).await;
        for i in 1..MAX_CHILDREN {
            let state = serde_json::json!({ "state": "idle" });
            admitted(&ingress, announce_in_state("root", &format!("c{i}"), state)).await;
        }
        ingress
    }

    #[tokio::test]
    async fn only_a_delivered_idle_state_makes_a_route_evictable() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        let running = || serde_json::json!({ "state": "running" });
        for i in 0..MAX_CHILDREN {
            admitted(
                &ingress,
                announce_in_state("root", &format!("c{i}"), running()),
            )
            .await;
        }
        // Admitted but still held by the ordering gate.
        let idle = announce_in_state("root", "c0", serde_json::json!({ "state": "idle" }));
        let (held, guard) = ingress.notification(idle, None).await.unwrap().unwrap();
        drop(guard);
        admitted(&ingress, announce("root", "new")).await;
        assert!(ingress.take_route_limit_hit());
        assert!(ingress.child_route(&SessionId::from("c0")).is_some());

        let SessionUpdate::SubagentUpdate(update) = &held.notification.update else {
            unreachable!();
        };
        ingress.mark_delivered(&held.notification.session_id, update);
        admitted(&ingress, announce("root", "new")).await;
        assert!(ingress.child_route(&SessionId::from("new")).is_some());
        assert!(ingress.child_route(&SessionId::from("c0")).is_none());
    }

    #[tokio::test]
    async fn admission_records_a_frames_child_identity() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        admitted(&ingress, announce("root", "c1")).await;
        // (frame, from_child, announced)
        for (n, from_child, announced) in [
            (notif("root"), false, false),
            (notif("c1"), true, false),
            (announce("c1", "c2"), true, true),
            (announce("root", "c2"), false, false),
        ] {
            let name = format!("{n:?}");
            let (frame, _guard) = ingress.notification(n, None).await.unwrap().unwrap();
            assert_eq!(frame.from_child, from_child, "{name}");
            assert_eq!(frame.announced, announced, "{name}");
        }
        ingress.begin();
        ingress.route(notif("c1"), None).unwrap();
        let replay = ingress.finish(Some(SessionId::from("root"))).unwrap();
        assert!(replay[0].from_child, "replayed");
    }

    #[tokio::test]
    async fn readmission_inherits_the_evicted_capability_unless_announced_otherwise() {
        let c0 = SessionId::from("c0");
        let state_only =
            || announce_in_state("root", "c0", serde_json::json!({ "state": "running" }));
        // Each case evicts c0, then re-announces it; the cap evicts "new" again.
        let cases = [
            ("omitted", None, true),
            ("explicit object", Some(serde_json::json!({})), false),
            ("explicit null", Some(serde_json::Value::Null), false),
        ];
        for (name, capabilities, expected) in cases {
            let ingress = full_with_capable_first().await;
            admitted(&ingress, announce("root", "new")).await;
            let n = match capabilities {
                None => state_only(),
                Some(c) => announce_capable("root", "c0", c),
            };
            admitted(&ingress, n).await;
            let route = ingress.child_route(&c0).expect(name);
            assert_eq!(route.cancel_capable, expected, "{name}");
            assert!(
                !ingress
                    .state
                    .lock()
                    .unwrap()
                    .evicted
                    .capable
                    .contains_key(&c0),
                "{name}: tombstone consumed"
            );
        }
    }

    #[tokio::test]
    async fn readmission_keeps_its_capability_when_the_tombstone_set_is_full() {
        let ingress = full_with_capable_first().await;
        for i in 0..MAX_CHILDREN {
            let state = serde_json::json!({ "state": "idle" });
            admitted(&ingress, announce_in_state("root", &format!("n{i}"), state)).await;
        }
        let c0 = SessionId::from("c0");
        assert_eq!(
            ingress.state.lock().unwrap().evicted.capable.len(),
            MAX_CHILDREN
        );
        let running = serde_json::json!({ "state": "running" });
        admitted(&ingress, announce_in_state("root", "c0", running)).await;
        assert!(
            ingress
                .child_route(&c0)
                .expect("re-admitted")
                .cancel_capable
        );
    }

    #[test]
    fn tombstones_are_bounded_and_drop_the_oldest() {
        let mut tombstones = Tombstones::default();
        for i in 0..=MAX_CHILDREN {
            tombstones.insert(SessionId::from(format!("t{i}")), true);
        }
        assert_eq!(tombstones.capable.len(), MAX_CHILDREN);
        assert_eq!(tombstones.order.len(), MAX_CHILDREN);
        assert_eq!(tombstones.take(&SessionId::from("t0")), None);
        assert_eq!(tombstones.take(&SessionId::from("t1")), Some(true));
        assert_eq!(tombstones.order.len(), MAX_CHILDREN - 1);
    }

    #[tokio::test]
    async fn a_session_change_clears_the_tombstones() {
        let ingress = full_with_capable_first().await;
        admitted(&ingress, announce("root", "new")).await;
        ingress.begin();
        ingress.finish(Some(SessionId::from("fresh"))).unwrap();
        assert!(ingress.state.lock().unwrap().evicted.capable.is_empty());
    }

    #[tokio::test]
    async fn a_route_with_a_descendant_is_not_evicted_at_the_cap() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        let idle = serde_json::json!({ "state": "idle" });
        let running = serde_json::json!({ "state": "running" });
        admitted(&ingress, announce_in_state("root", "A", idle)).await;
        admitted(&ingress, announce_in_state("A", "B", running.clone())).await;
        for i in 0..MAX_CHILDREN - 2 {
            admitted(
                &ingress,
                announce_in_state("root", &format!("r{i}"), running.clone()),
            )
            .await;
        }
        assert_eq!(ingress.state.lock().unwrap().children.len(), MAX_CHILDREN);
        admitted(&ingress, announce("root", "new")).await;
        assert!(ingress.take_route_limit_hit());
        assert!(admitted(&ingress, notif("A")).await);
        assert!(admitted(&ingress, notif("B")).await);
        assert!(!admitted(&ingress, notif("new")).await);
    }

    #[tokio::test]
    async fn the_longest_idle_leaf_is_evicted_first() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        let idle = || serde_json::json!({ "state": "idle" });
        for i in 0..MAX_CHILDREN {
            admitted(
                &ingress,
                announce_in_state("root", &format!("c{i}"), idle()),
            )
            .await;
        }
        // Re-announcing idle keeps c0's stamp; going running then idle renews c1's.
        admitted(&ingress, announce_in_state("root", "c0", idle())).await;
        admitted(
            &ingress,
            announce_in_state("root", "c1", serde_json::json!({ "state": "running" })),
        )
        .await;
        admitted(&ingress, announce_in_state("root", "c1", idle())).await;
        admitted(&ingress, announce("root", "new")).await;
        assert!(
            !admitted(&ingress, notif("c0")).await,
            "oldest idle evicted"
        );
        assert!(admitted(&ingress, notif("c1")).await);
        assert!(admitted(&ingress, notif("c2")).await);
        assert!(admitted(&ingress, notif("new")).await);
    }

    #[tokio::test]
    async fn running_children_are_kept_and_a_new_one_is_refused_at_the_cap() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        for i in 0..MAX_CHILDREN {
            let state = serde_json::json!({ "state": "running" });
            admitted(&ingress, announce_in_state("root", &format!("c{i}"), state)).await;
        }
        assert!(!ingress.take_route_limit_hit());
        admitted(&ingress, announce("root", "new")).await;
        assert!(ingress.take_route_limit_hit());
        assert!(!ingress.take_route_limit_hit(), "drained");
        assert!(!admitted(&ingress, notif("new")).await);
        assert!(admitted(&ingress, notif("c0")).await);
        assert!(admitted(&ingress, notif(&format!("c{}", MAX_CHILDREN - 1))).await);
    }

    #[tokio::test]
    async fn requests_from_a_child_obey_the_policy() {
        let ingress = SessionIngress::new(Some(SessionId::from("root")));
        let child = SessionId::from("c1");
        let err = |e: agent_client_protocol::Error| e.message;
        assert!(ingress
            .request(&child, RequestPolicy::ParentOrChild)
            .await
            .is_err());
        admitted(&ingress, announce("root", "c1")).await;
        assert!(ingress
            .request(&child, RequestPolicy::ParentOrChild)
            .await
            .is_ok());
        let refused = ingress
            .request(&child, RequestPolicy::ParentOnly)
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err(refused), "subagent sessions cannot make this request");
        assert!(ingress
            .request(&SessionId::from("root"), RequestPolicy::ParentOnly)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn children_survive_a_failed_reset_and_not_a_successful_one() {
        let root = SessionId::from("root");
        let ingress = SessionIngress::new(Some(root.clone()));
        admitted(&ingress, announce("root", "c1")).await;

        // Wire order: a frame before its announcement is dropped, one after
        // it is replayed.
        ingress.begin();
        for n in [
            notif("c2"),
            announce("root", "c2"),
            notif("c2"),
            notif("c1"),
        ] {
            assert!(!admitted(&ingress, n).await);
        }
        let replay = ingress.finish(Some(root.clone())).unwrap();
        let ids: Vec<_> = replay
            .iter()
            .map(|n| n.notification.session_id.0.to_string())
            .collect();
        assert_eq!(ids, ["root", "c2", "c1"]);
        assert!(admitted(&ingress, notif("c1")).await);
        assert!(admitted(&ingress, notif("c2")).await);

        ingress.begin();
        ingress.finish(Some(SessionId::from("fresh"))).unwrap();
        assert!(!admitted(&ingress, notif("c1")).await);
    }

    #[test]
    fn finish_refuses_a_new_child_at_the_cap_instead_of_evicting() {
        let root = SessionId::from("root");
        let ingress = SessionIngress::new(Some(root.clone()));
        ingress.begin();
        let idle = || serde_json::json!({ "state": "idle" });
        for i in 0..MAX_CHILDREN {
            let n = announce_in_state("root", &format!("c{i}"), idle());
            ingress.route(n, None).unwrap();
        }
        ingress.route(announce("root", "new"), None).unwrap();
        let replay = ingress.finish(Some(root)).unwrap();
        assert_eq!(replay.len(), MAX_CHILDREN + 1);
        assert!(ingress.take_route_limit_hit());
        assert!(ingress.child_route(&SessionId::from("new")).is_none());
        for i in 0..MAX_CHILDREN {
            assert!(ingress
                .child_route(&SessionId::from(format!("c{i}")))
                .is_some());
        }
    }

    #[tokio::test]
    async fn finish_carries_a_refusal_from_replay_and_drops_a_replaced_sessions() {
        let root = SessionId::from("root");
        let running = || serde_json::json!({ "state": "running" });
        let ingress = SessionIngress::new(Some(root.clone()));
        ingress.begin();
        for i in 0..=MAX_CHILDREN {
            let n = announce_in_state("root", &format!("c{i}"), running());
            ingress.route(n, None).unwrap();
        }
        ingress.finish(Some(root.clone())).unwrap();
        assert!(ingress.take_route_limit_hit(), "refused during replay");

        let ingress = SessionIngress::new(Some(root.clone()));
        for i in 0..=MAX_CHILDREN {
            admitted(
                &ingress,
                announce_in_state("root", &format!("c{i}"), running()),
            )
            .await;
        }
        ingress.begin();
        ingress.finish(Some(SessionId::from("fresh"))).unwrap();
        assert!(!ingress.take_route_limit_hit(), "replaced session's flag");
    }
}
