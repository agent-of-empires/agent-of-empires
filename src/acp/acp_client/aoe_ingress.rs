//! Consumes `_meta.aoe` on inbound `session/update` frames, in arrival order,
//! before anything maps them to events.

use super::session_identity::IngressUpdate;
use crate::acp::aoe_meta::lease::{derived_op, LeaseNamespace, LeaseTable, LeaseTableFull};
use crate::acp::aoe_meta::ordering::{Arrival, ArrivalOrder, OrderSnapshot};
use crate::acp::aoe_meta::{self, Envelope, Handled, Primitive};
use crate::acp::control_protocol::LeaseObservation;
use crate::acp::state::{Event, IntegrationLostReason};
use agent_client_protocol::v1::schema::{Meta, SessionUpdate};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A frame waiting in, or released by, the ordering gate.
struct Frame {
    notification: IngressUpdate,
    local_prompt_signals: bool,
    /// Whether its lease may be taken: live, outside the load replay.
    admit_leases: bool,
    live_original: bool,
    /// Replay status and receipt time are fixed before the ordering gate.
    replayed_history: bool,
    received_ms: i64,
    /// The prompt epoch when the frame arrived, not when it is released.
    epoch: u64,
    /// The last turn a report on this frame may count for, taken on arrival too.
    turn: u64,
    envelope: Option<Envelope>,
}

enum OrderedFrame {
    Update(Box<Frame>),
    RecoveredLease(LeaseObservation),
}

/// An admitted envelope and which of its derived ids were already open.
pub(super) struct Lifecycle {
    pub(super) envelope: Envelope,
    pub(super) task_open: bool,
    pub(super) run_open: bool,
    /// The call the update belongs to, which is the id a `monitor` on it ends by.
    pub(super) tool_call_id: Option<String>,
}

pub(super) struct Delivered {
    pub(super) notification: IngressUpdate,
    pub(super) local_prompt_signals: bool,
    pub(super) replayed_history: bool,
    pub(super) received_ms: i64,
    pub(super) epoch: u64,
    pub(super) turn: u64,
    /// Set when its lifecycle primitives may be applied: live, not replayed
    /// history, and the lease they derive was taken.
    pub(super) lifecycle: Option<Lifecycle>,
    /// Live original terminal annotations do not confer lifecycle authority.
    pub(super) original_signals: Option<Envelope>,
    /// `ephemeral: true`: only its signals are read, the update never reaches the reducer.
    pub(super) ephemeral: bool,
}

pub(super) enum Ingested {
    /// Frames to process now, in order.
    Deliver(Vec<Delivered>),
    /// A proxied agent broke the contract: stop interpreting its frames. The
    /// events finish the derived tasks and runs left open.
    Lost(IntegrationLostReason, Vec<Event>),
    /// The break came partway through a released batch: the frames before it
    /// arrived first, so they are processed before the loss.
    DeliverThenLost(Vec<Delivered>, IntegrationLostReason, Vec<Event>),
}

/// The runner's receipt stamp on a frame, in epoch ms.
pub(super) fn received_at(meta: &Option<Meta>) -> Option<i64> {
    meta.as_ref()?.get(aoe_meta::RECEIVED_AT_META)?.as_i64()
}

/// The stamp, or `now_ms` when there is none. Capped: with no runner to overwrite
/// it, the stamp is the agent's text.
pub(super) fn received_ms(received_at: Option<i64>, now_ms: i64) -> i64 {
    received_at.map_or(now_ms, |at| at.min(now_ms))
}

/// What the proxy owns. Held in `SessionState`, so the client can answer for it.
#[derive(Default)]
pub(super) struct Claims {
    handled: AtomicU16,
    lost: AtomicBool,
}

impl Claims {
    fn handled(&self) -> Handled {
        Handled::from_bits(self.handled.load(Ordering::Relaxed))
    }

    /// A lost integration claims nothing, so core's prompt-error and text reading returns.
    pub(super) fn handles(&self, primitive: Primitive) -> bool {
        !self.lost.load(Ordering::Relaxed) && self.handled().contains(primitive)
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) fn claim(&self, handled: Handled) {
        self.handled.store(handled.to_bits(), Ordering::Relaxed);
    }
}

/// Strictness depends on the hello: an agent that proved it is proxied is held
/// to the contract, any other agent's malformed `_meta.aoe` is ignored.
#[derive(Default)]
pub(super) struct AoeIngress {
    pub(super) leases: Arc<LeaseTable>,
    proxied: AtomicBool,
    claims: Arc<Claims>,
    /// A `session/load` is replaying stored history, which holds no lease.
    loading_history: AtomicBool,
    arrival_turn: AtomicU64,
    order: Mutex<ArrivalOrder<OrderedFrame>>,
    /// Orders lifecycle events with the lapse that closes them, so a stale
    /// `Finished` cannot land after the `Started` of a renewal.
    pub(super) lifecycle_gate: tokio::sync::Mutex<()>,
}

impl AoeIngress {
    pub(super) fn new(claims: Arc<Claims>) -> Self {
        Self {
            claims,
            ..Self::default()
        }
    }

    /// Adapter frames are numbered per connection, so each starts clean.
    /// Returns the events finishing the tasks and runs the last one left open.
    pub(super) fn begin_connection(&self, proxied: bool, handled: Handled) -> Vec<Event> {
        self.proxied.store(proxied, Ordering::Relaxed);
        self.claims
            .handled
            .store(handled.to_bits(), Ordering::Relaxed);
        self.claims.lost.store(false, Ordering::Relaxed);
        let finished = finish_events(self.leases.clear());
        *self.order.lock().expect("aoe ordering mutex poisoned") = ArrivalOrder::default();
        finished
    }

    pub(super) fn restore_wakeup_state(
        &self,
        ids: Vec<String>,
        order: Option<OrderSnapshot<LeaseObservation>>,
    ) {
        self.leases.restore_wakeup_only(ids);
        if let Some(order) = order {
            self.order
                .lock()
                .expect("aoe ordering mutex poisoned")
                .restore(order, OrderedFrame::RecoveredLease);
        }
    }

    /// Whether this connection's agent sent a valid hello.
    pub(super) fn is_proxied(&self) -> bool {
        self.proxied.load(Ordering::Relaxed)
    }

    /// The primitives this connection's proxy owns; empty when unproxied.
    pub(super) fn handled(&self) -> Handled {
        self.claims.handled()
    }

    /// Whether the hello claims `primitive`, so core skips its own agent-specific reading.
    pub(super) fn handles(&self, primitive: Primitive) -> bool {
        self.claims.handles(primitive)
    }

    pub(super) fn set_loading_history(&self, loading: bool) {
        self.loading_history.store(loading, Ordering::Relaxed);
    }

    pub(super) fn is_loading_history(&self) -> bool {
        self.loading_history.load(Ordering::Relaxed)
    }

    /// A reset commit starts a new native session: its keys are fresh, frames
    /// held for the old one are dropped, its leases are released, and a lost
    /// integration is restored, matching the reducer clearing
    /// `integration_lost` on the new session. A lease acquired after the reset
    /// gate checked and before the commit must not hold the new session.
    /// Returns the events finishing the tasks and runs the old session left
    /// open.
    pub(super) fn session_reset(&self) -> Vec<Event> {
        self.claims.lost.store(false, Ordering::Relaxed);
        let finished = finish_events(self.leases.clear());
        self.order
            .lock()
            .expect("aoe ordering mutex poisoned")
            .session_reset();
        finished
    }

    /// The turn the frames ingested next arrived in, or else the one that opens next.
    pub(super) fn note_arrival_turn(&self, turn: u64) {
        self.arrival_turn.store(turn, Ordering::Relaxed);
    }

    pub(super) fn ingest(
        &self,
        notification: IngressUpdate,
        live: bool,
        epoch: u64,
        now_ms: i64,
    ) -> Ingested {
        let native = notification.evidence.physical_source.is_some();
        let local_prompt_signals = live && (!native || notification.current_scope.is_some());
        let loading_history = self.is_loading_history();
        let replayed_history = loading_history || notification.suppress_replay;
        let received_ms = received_ms(received_at(&notification.notification.meta), now_ms);
        let update = serde_json::to_value(&notification.notification.update);
        // A tailer frame carries an anchor even when its envelope is invalid,
        // and takes no adapter frame number.
        let turn = self.arrival_turn.load(Ordering::Relaxed);
        let is_adapter_frame = !update.as_ref().is_ok_and(aoe_meta::is_anchored);
        if self.claims.lost.load(Ordering::Relaxed) {
            // Nothing is delivered, but the proxy keeps numbering adapter
            // frames, so the count must too or anchors lag after recovery.
            if is_adapter_frame {
                self.count_adapter_frame();
            }
            return Ingested::Deliver(Vec::new());
        }
        let proxied = self.proxied.load(Ordering::Relaxed);
        let envelope = match update
            .as_ref()
            .map_err(|e| e.to_string())
            .and_then(|v| aoe_meta::from_update_value(v).map_err(|e| e.to_string()))
        {
            Ok(envelope) => envelope,
            Err(detail) if proxied => {
                if is_adapter_frame {
                    self.count_adapter_frame();
                }
                return self.lose(IntegrationLostReason::ContractViolation { detail });
            }
            // Invalid but anchored: a tailer frame, takes no number.
            Err(_) if !is_adapter_frame => {
                return Ingested::Deliver(vec![Delivered {
                    notification,
                    local_prompt_signals,
                    replayed_history,
                    received_ms,
                    epoch,
                    turn,
                    lifecycle: None,
                    original_signals: None,
                    ephemeral: false,
                }]);
            }
            Err(_) => None,
        };
        let handled = self.handled();
        if let Some(unclaimed) = envelope
            .as_ref()
            .filter(|_| proxied)
            .and_then(|e| e.primitives().into_iter().find(|p| !handled.contains(*p)))
        {
            if is_adapter_frame {
                self.count_adapter_frame();
            }
            return self.lose(IntegrationLostReason::ContractViolation {
                detail: format!(
                    "_meta.aoe carries {}, which the hello does not handle",
                    unclaimed.as_str()
                ),
            });
        }
        let arrival = Arrival {
            key: envelope.as_ref().map(|e| e.key.as_str()),
            after_adapter_sequence: envelope.as_ref().and_then(|e| e.after_adapter_sequence),
        };
        let frame = Frame {
            notification,
            local_prompt_signals,
            admit_leases: local_prompt_signals && !loading_history,
            live_original: native && !replayed_history,
            replayed_history,
            received_ms,
            epoch,
            turn,
            envelope: envelope.clone(),
        };
        let mut order = self.order.lock().expect("aoe ordering mutex poisoned");
        // An agent that is not proxied has nothing to anchor to: past the
        // bound its frame is delivered unordered rather than dropped.
        if arrival.after_adapter_sequence.is_some() && order.held_full() && !proxied {
            drop(order);
            return Ingested::Deliver(vec![Delivered {
                notification: frame.notification,
                local_prompt_signals,
                replayed_history,
                received_ms,
                epoch,
                turn,
                lifecycle: None,
                original_signals: None,
                ephemeral: frame
                    .envelope
                    .as_ref()
                    .is_some_and(|envelope| envelope.ephemeral == Some(true)),
            }]);
        }
        let released = order.arrive(arrival, OrderedFrame::Update(Box::new(frame)));
        drop(order);
        let Ok(released) = released else {
            return self.lose(IntegrationLostReason::HoldOverflow);
        };
        self.deliver(released, now_ms)
    }

    fn deliver(&self, released: Vec<OrderedFrame>, now_ms: i64) -> Ingested {
        let proxied = self.proxied.load(Ordering::Relaxed);
        let mut deliver = Vec::with_capacity(released.len());
        for item in released {
            let frame = match item {
                OrderedFrame::Update(frame) => *frame,
                OrderedFrame::RecoveredLease(observation) => {
                    self.leases
                        .classify_untaken(&observation.lease, observation.wakeup, now_ms);
                    continue;
                }
            };
            let ephemeral = frame.envelope.as_ref().and_then(|e| e.ephemeral) == Some(true);
            let mut lifecycle = None;
            let mut envelope = frame.envelope;
            if let Some(envelope) = envelope.take_if(|_| frame.admit_leases) {
                match self.apply_leases(&envelope, now_ms) {
                    Ok((task_open, run_open)) => {
                        lifecycle = Some(Lifecycle {
                            envelope,
                            task_open,
                            run_open,
                            tool_call_id: match &frame.notification.notification.update {
                                SessionUpdate::ToolCall(call) => Some(&call.tool_call_id),
                                SessionUpdate::ToolCallUpdate(call) => Some(&call.tool_call_id),
                                _ => None,
                            }
                            .map(|id| id.0.to_string()),
                        });
                    }
                    Err(LeaseTableFull) if proxied => {
                        return match self.lose(IntegrationLostReason::LeaseOverflow) {
                            Ingested::Lost(reason, finished) if !deliver.is_empty() => {
                                Ingested::DeliverThenLost(deliver, reason, finished)
                            }
                            lost => lost,
                        };
                    }
                    // Without a lease the task would never expire.
                    Err(LeaseTableFull) => {}
                }
            }
            // Selected live frames buffered during reattach can update marks without taking leases.
            if let Some(envelope) = envelope
                .as_ref()
                .filter(|_| frame.live_original && frame.notification.routed_to_root)
            {
                if let Some(lease) = &envelope.lease {
                    self.leases
                        .classify_untaken(lease, envelope.wakeup.is_some(), now_ms);
                }
            }
            deliver.push(Delivered {
                notification: frame.notification,
                local_prompt_signals: frame.local_prompt_signals,
                replayed_history: frame.replayed_history,
                received_ms: frame.received_ms,
                epoch: frame.epoch,
                turn: frame.turn,
                lifecycle,
                original_signals: envelope.filter(|envelope| {
                    frame.live_original
                        && (envelope.rate_limit.is_some() || envelope.turn_error.is_some())
                }),
                ephemeral,
            });
        }
        Ingested::Deliver(deliver)
    }

    /// Finishes the tasks and runs whose lease expired with no `ended`. Take
    /// `lifecycle_gate` before calling and keep it while emitting: a frame
    /// admitted by `ingest` then emits its `Started` before a drain's `Finished`.
    pub(super) fn lapsed_events(&self, now_ms: i64) -> Vec<Event> {
        finish_events(self.leases.drain_expired(now_ms))
    }

    /// The explicit lease and the task leases a background task or workflow run
    /// derives, admitted together. Returns whether the task and the run were already open.
    fn apply_leases(
        &self,
        envelope: &Envelope,
        now_ms: i64,
    ) -> Result<(bool, bool), LeaseTableFull> {
        let mut ops = Vec::new();
        if let Some(lease) = &envelope.lease {
            ops.push((LeaseNamespace::Explicit, lease.clone()));
        }
        let mut slots = (None, None);
        if let Some(task) = &envelope.background_task {
            slots.0 = Some(ops.len());
            let op = derived_op(&task.id, task.state, task.ttl_ms);
            ops.push((LeaseNamespace::BackgroundTask, op));
        }
        if let Some(run) = &envelope.workflow_run {
            slots.1 = Some(ops.len());
            let op = derived_op(&run.id, run.state, run.ttl_ms);
            ops.push((LeaseNamespace::WorkflowRun, op));
        }
        if ops.is_empty() {
            return Ok((false, false));
        }
        let was_open = self.leases.apply_all(&ops, now_ms)?;
        if let Some(lease) = &envelope.lease {
            // The explicit op is first.
            self.leases
                .classify(lease, envelope.wakeup.is_some(), was_open[0]);
        }
        let open = |slot: Option<usize>| slot.is_some_and(|i| was_open[i]);
        Ok((open(slots.0), open(slots.1)))
    }

    /// Numbers `n` frames the session identity discarded before they got
    /// here, and delivers the held frames that releases.
    pub(super) fn skip_frames(&self, n: u64, now_ms: i64) -> Ingested {
        let mut order = self.order.lock().expect("aoe ordering mutex poisoned");
        let released = order.skip_frames(n);
        drop(order);
        if self.claims.lost.load(Ordering::Relaxed) {
            return Ingested::Deliver(Vec::new());
        }
        self.deliver(released, now_ms)
    }

    fn count_adapter_frame(&self) {
        self.order
            .lock()
            .expect("aoe ordering mutex poisoned")
            .count_frame();
    }

    fn lose(&self, reason: IntegrationLostReason) -> Ingested {
        self.claims.lost.store(true, Ordering::Relaxed);
        // Later frames are swallowed, so no release can arrive.
        Ingested::Lost(reason, finish_events(self.leases.clear()))
    }
}

fn finish_events(open: Vec<(LeaseNamespace, String)>) -> Vec<Event> {
    open.into_iter()
        .filter_map(|(ns, id)| match ns {
            LeaseNamespace::BackgroundTask => Some(Event::BackgroundTaskFinished {
                task_id: id,
                // Tracking ended; this does not prove the process died.
                status: Some(crate::acp::state::BackgroundTaskStatus::Stopped),
                exit_code: None,
                ended_at: None,
            }),
            LeaseNamespace::WorkflowRun => Some(Event::WorkflowRunFinished { run_id: id }),
            LeaseNamespace::Explicit => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::update_events::lifecycle_events;
    use agent_client_protocol::v1::schema::{SessionNotification, ToolCall, ToolCallUpdate};
    use serde_json::json;

    fn frame(id: &str, aoe: serde_json::Value) -> IngressUpdate {
        let mut tc = ToolCall::new(id.to_string(), "T");
        if !aoe.is_null() {
            tc.meta = json!({ "aoe": aoe }).as_object().cloned();
        }
        super::super::session_identity::SessionIngressNotification::decode_update(
            serde_json::to_value(SessionNotification::new("s", SessionUpdate::ToolCall(tc)))
                .unwrap(),
            false,
        )
        .unwrap()
        .0
    }

    fn ids(ingested: Ingested) -> Vec<String> {
        let Ingested::Deliver(frames) = ingested else {
            panic!("expected delivery");
        };
        frames
            .into_iter()
            .map(|d| match d.notification.notification.update {
                SessionUpdate::ToolCall(tc) => tc.tool_call_id.0.to_string(),
                _ => unreachable!(),
            })
            .collect()
    }

    fn ingress(proxied: bool) -> AoeIngress {
        let i = AoeIngress::default();
        let all = [
            Primitive::ParentToolCall,
            Primitive::MemoryRecall,
            Primitive::Ephemeral,
            Primitive::Wakeup,
            Primitive::Monitor,
            Primitive::BackgroundTask,
            Primitive::RateLimit,
            Primitive::TurnError,
            Primitive::WorkflowRun,
        ];
        i.begin_connection(proxied, all.into_iter().collect());
        i
    }

    #[test]
    fn selected_untaken_frames_keep_work_classification() {
        let i = ingress(true);
        for (key, verb, wakeup) in [("a", "acquire", false), ("b", "renew", true)] {
            let mut aoe = json!({"v":4,"key":key,
                "lease":{"id":"work","kind":"task","op":verb,"ttl_ms":1000}});
            if wakeup {
                aoe["wakeup"] = json!({"at":"2030-01-01T00:00:00Z"});
            }
            let mut notification = frame(key, aoe.clone());
            notification.routed_to_root = true;
            i.deliver(
                vec![OrderedFrame::Update(Box::new(Frame {
                    notification,
                    local_prompt_signals: false,
                    admit_leases: false,
                    live_original: true,
                    replayed_history: false,
                    received_ms: 100,
                    epoch: 0,
                    turn: 0,
                    envelope: aoe_meta::from_update_value(&json!({"_meta":{"aoe":aoe}})).unwrap(),
                }))],
                100,
            );
        }
        assert!(i.leases.wakeup_only_ids().is_empty());
        assert!(!i.leases.working(100), "no lease was taken");
    }

    #[test]
    fn a_primitive_the_hello_does_not_claim_breaks_the_contract() {
        let i = AoeIngress::default();
        i.begin_connection(true, [Primitive::Wakeup].into_iter().collect());
        let monitor = json!({"v":4,"key":"k1","monitor":{}});
        let Ingested::Lost(IntegrationLostReason::ContractViolation { detail }, _) =
            i.ingest(frame("a", monitor), true, 0, 0)
        else {
            panic!("an unclaimed monitor must be a contract violation");
        };
        assert!(detail.contains("monitor"), "{detail}");

        let i = AoeIngress::default();
        i.begin_connection(true, [Primitive::Monitor].into_iter().collect());
        let claimed = json!({"v":4,"key":"k1","monitor":{}});
        assert_eq!(ids(i.ingest(frame("a", claimed), true, 0, 0)), ["a"]);
    }

    #[test]
    fn a_background_task_holds_working_until_it_ends_or_expires() {
        let i = ingress(true);
        let task = |key: &str, state: &str, ttl: Option<u64>| {
            let mut t = json!({"id":"b1","state":state});
            if let Some(ttl) = ttl {
                t["ttl_ms"] = json!(ttl);
            }
            json!({"v":4,"key":key,"background_task":t})
        };
        ids(i.ingest(frame("a", task("k1", "started", Some(1000))), true, 0, 0));
        assert!(i.leases.working(999));
        assert!(!i.leases.working(1000), "expires with no further frames");

        ids(i.ingest(frame("b", task("k2", "started", Some(1000))), true, 0, 2000));
        ids(i.ingest(frame("c", task("k3", "started", Some(1000))), true, 0, 2900));
        assert!(i.leases.working(3800), "a repeated started renews");
        ids(i.ingest(frame("d", task("k4", "ended", None)), true, 0, 3000));
        assert!(!i.leases.working(3001), "ended releases at once");
    }

    #[test]
    fn an_expired_task_and_run_finish_and_release_activity() {
        use crate::acp::event_sender::EventMetadata;
        use crate::acp::state::AcpState;
        let i = ingress(true);
        let aoe = json!({"v":3,"key":"k1","background_task":{"id":"b","state":"started","ttl_ms":1000},
            "workflow_run":{"id":"w","state":"started","ttl_ms":1000}});
        let Ingested::Deliver(frames) = i.ingest(frame("a", aoe), true, 0, 0) else {
            panic!("expected delivery");
        };
        let mut state = AcpState::default();
        let mut seq = 0;
        let mut apply = |event| {
            seq += 1;
            state
                .apply_scoped_event(seq, &event, &EventMetadata::history())
                .unwrap();
        };
        for event in frames
            .iter()
            .flat_map(|d| d.lifecycle.iter().flat_map(lifecycle_events))
        {
            apply(event);
        }
        assert!(i.lapsed_events(999).is_empty());
        let finished = i.lapsed_events(1000);
        assert_eq!(finished_ids(&finished), ["run:w", "task:b"]);
        for event in finished {
            apply(event);
        }
        assert!(i.lapsed_events(2000).is_empty(), "reported once");
        assert!(matches!(
            state.background_tasks.as_slice(),
            [task]
                if task.task_id == "b"
                    && task.status == crate::acp::state::BackgroundTaskStatus::Stopped
                    && task.exit_code.is_none()
        ));
        assert!(state.lifecycle_runs.is_empty());
        assert!(!state.has_active_background_agent());
    }

    #[test]
    fn a_typed_monitor_waits_until_its_own_call_is_ended() {
        let i = ingress(true);
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::acp::event_store::EventStore::open(
            &tmp.path().join("acp.db"),
            1000,
            Default::default(),
        )
        .unwrap();
        let mut seq = 0;
        let mut waits_after = |frame: IngressUpdate| {
            let Ingested::Deliver(frames) = i.ingest(frame, true, 0, 0) else {
                panic!("expected delivery");
            };
            for lifecycle in frames.iter().flat_map(|f| &f.lifecycle) {
                for event in super::super::update_events::lifecycle_events(lifecycle) {
                    seq += 1;
                    store
                        .record(
                            "s",
                            seq,
                            &event,
                            &crate::acp::event_sender::EventMetadata::history(),
                        )
                        .unwrap();
                }
            }
            store.awaits_background_wake("s", 0)
        };
        let armed = |key: &str| json!({"v":4,"key":key,"monitor":{"description":"ci"}});
        let stopped = |key: &str, call: &str| {
            json!({"v":4,"key":key,
                   "background_task":{"id":call,"state":"ended","status":"stopped"}})
        };
        let mut on_update = frame("unused", serde_json::Value::Null);
        let mut update = ToolCallUpdate::new("call-b", Default::default());
        update.meta = json!({"aoe": armed("k2")}).as_object().cloned();
        on_update.notification.update = SessionUpdate::ToolCallUpdate(update);
        let got = [
            waits_after(frame("call-a", armed("k1"))),
            waits_after(on_update),
            waits_after(frame("stop-1", stopped("k3", "call-a"))),
            waits_after(frame("stop-2", stopped("k4", "call-b"))),
        ];
        assert_eq!(got, [Some(true), Some(true), Some(true), Some(false)]);
    }

    #[test]
    fn contract_breaks_end_a_proxied_integration_only() {
        let broken = || frame("t", json!({"v": 4}));
        // (name, proxied)
        for (name, proxied) in [("proxied", true), ("plain agent", false)] {
            let i = ingress(proxied);
            let out = i.ingest(broken(), true, 0, 0);
            match (proxied, out) {
                (true, Ingested::Lost(IntegrationLostReason::ContractViolation { .. }, _)) => {
                    // Once lost, nothing else is interpreted.
                    assert!(ids(i.ingest(frame("after", json!(null)), true, 0, 0)).is_empty());
                }
                (false, Ingested::Deliver(frames)) => assert_eq!(frames.len(), 1, "{name}"),
                _ => panic!("{name}: unexpected outcome"),
            }
        }
    }

    #[test]
    fn a_held_frame_keeps_the_epoch_it_arrived_in() {
        let i = ingress(true);
        let held = json!({"v":4,"key":"k","after_adapter_sequence":1});
        assert!(ids(i.ingest(frame("t", held), true, 7, 0)).is_empty());
        let Ingested::Deliver(out) = i.ingest(frame("a", json!(null)), true, 9, 0) else {
            panic!("expected delivery");
        };
        assert_eq!(out.iter().map(|d| d.epoch).collect::<Vec<_>>(), [9, 7]);
    }

    #[test]
    fn a_plain_agent_past_the_hold_bound_is_delivered_not_dropped() {
        use crate::acp::aoe_meta::ordering::MAX_HELD;
        let i = ingress(false);
        for n in 0..MAX_HELD {
            let aoe = json!({"v":4,"key":format!("k{n}"),"after_adapter_sequence":u64::MAX});
            assert!(ids(i.ingest(frame("h", aoe), true, 0, 0)).is_empty());
        }
        let aoe = json!({"v":4,"key":"over","after_adapter_sequence":u64::MAX});
        assert_eq!(ids(i.ingest(frame("over", aoe), true, 0, 0)), ["over"]);
    }

    #[test]
    fn a_lost_integration_handles_nothing() {
        let i = ingress(true);
        i.begin_connection(true, Handled::from_iter([Primitive::RateLimit]));
        assert!(i.handles(Primitive::RateLimit));
        i.ingest(frame("bad", json!({"v": 4})), true, 0, 0);
        assert!(!i.handles(Primitive::RateLimit));
    }

    #[test]
    fn a_session_reset_restores_a_lost_integration() {
        let i = ingress(true);
        assert!(matches!(
            i.ingest(frame("bad", json!({"v": 4})), true, 0, 0),
            Ingested::Lost(..)
        ));
        assert!(ids(i.ingest(frame("a", json!(null)), true, 0, 0)).is_empty());
        i.session_reset();
        assert_eq!(ids(i.ingest(frame("b", json!(null)), true, 0, 0)), ["b"]);
    }

    #[test]
    fn a_session_reset_releases_leases_taken_before_the_commit() {
        let i = ingress(true);
        let lease = json!({"v":4,"key":"l1","lease":{"id":"bg","kind":"busy","ttl_ms":60000}});
        assert_eq!(ids(i.ingest(frame("t1", lease), true, 0, 0)), ["t1"]);
        assert!(i.leases.working(1) && i.leases.holds_reset(1));
        i.session_reset();
        assert!(!i.leases.working(1) && !i.leases.holds_reset(1));
        // The new session can still take its own.
        let again = json!({"v":4,"key":"l2","lease":{"id":"bg2","kind":"task","ttl_ms":60000}});
        ids(i.ingest(frame("t2", again), true, 0, 2));
        assert!(i.leases.working(3));
    }

    #[test]
    fn history_replayed_by_a_load_takes_no_lease() {
        let i = ingress(true);
        let lease = |key: &str, anchor: Option<u64>| {
            let mut aoe = json!({"v":4,"key":key,"lease":{"id":key,"kind":"busy","ttl_ms":60000}});
            if let Some(n) = anchor {
                aoe["after_adapter_sequence"] = json!(n);
            }
            aoe
        };
        i.set_loading_history(true);
        ids(i.ingest(frame("h1", lease("old", None)), true, 0, 0));
        // Held past the end of the load, then released: still history.
        let held = lease("held", Some(3));
        assert!(ids(i.ingest(frame("h2", held), true, 0, 0)).is_empty());
        i.set_loading_history(false);
        let mut replayed = Vec::new();
        for n in 0..2 {
            let Ingested::Deliver(frames) = i.ingest(frame("f", json!(null)), true, 0, n) else {
                panic!("expected delivery");
            };
            replayed.extend(frames.into_iter().map(|d| d.replayed_history));
        }
        // Two live frames, then the held one, still marked as history.
        assert_eq!(replayed, [false, false, true]);
        assert!(!i.leases.holds_reset(1), "no historical lease is taken");
        ids(i.ingest(frame("live", lease("new", None)), true, 0, 1));
        assert!(i.leases.working(2), "a live lease after the load applies");
    }

    #[test]
    fn frames_released_before_a_lease_overflow_are_still_delivered() {
        use crate::acp::aoe_meta::lease::MAX_LEASES;
        let i = ingress(true);
        let lease = |key: String, anchor: Option<u64>| {
            let mut aoe = json!({"v":4,"key":key,"lease":{"id":key,"kind":"task","ttl_ms":60000}});
            if let Some(n) = anchor {
                aoe["after_adapter_sequence"] = json!(n);
            }
            aoe
        };
        for n in 0..MAX_LEASES {
            ids(i.ingest(frame("l", lease(format!("l{n}"), None)), true, 0, 0));
        }
        let next = MAX_LEASES as u64 + 1;
        let plain_tailer = json!({"v":4,"key":"plain","after_adapter_sequence":next});
        assert!(ids(i.ingest(frame("tail", plain_tailer), true, 0, 0)).is_empty());
        let over = lease("over".into(), Some(next));
        assert!(ids(i.ingest(frame("over", over), true, 0, 0)).is_empty());
        let Ingested::DeliverThenLost(frames, IntegrationLostReason::LeaseOverflow, _) =
            i.ingest(frame("f", json!(null)), true, 0, 0)
        else {
            panic!("expected the batch before the overflow, then the loss");
        };
        let delivered: Vec<_> = frames
            .iter()
            .map(|d| match &d.notification.notification.update {
                SessionUpdate::ToolCall(tc) => tc.tool_call_id.0.to_string(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(delivered, ["f", "tail"]);
    }

    fn open_task(i: &AoeIngress) {
        let aoe = json!({"v":4,"key":"k0","background_task":{"id":"b","state":"started","ttl_ms":60000},
            "workflow_run":{"id":"w","state":"started","ttl_ms":60000}});
        ids(i.ingest(frame("a", aoe), true, 0, 0));
    }

    fn finished_ids(events: &[Event]) -> Vec<String> {
        let mut out: Vec<String> = events
            .iter()
            .map(|e| match e {
                Event::BackgroundTaskFinished { task_id, .. } => format!("task:{task_id}"),
                Event::WorkflowRunFinished { run_id } => format!("run:{run_id}"),
                _ => panic!("unexpected event"),
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn reset_and_reconnect_finish_open_tasks_and_runs_including_lapsed() {
        let i = ingress(true);
        open_task(&i);
        assert_eq!(finished_ids(&i.session_reset()), ["run:w", "task:b"]);
        assert!(i.session_reset().is_empty(), "reported once");

        open_task(&i);
        // Lapsed in the table but not yet drained by the idle tick.
        let derived = (
            LeaseNamespace::BackgroundTask,
            derived_op("stale", aoe_meta::RunState::Started, Some(1)),
        );
        i.leases.apply_all(&[derived], 0).unwrap();
        let explicit = aoe_meta::LeaseOp {
            id: "e".into(),
            kind: aoe_meta::LeaseKind::Busy,
            op: aoe_meta::LeaseVerb::Acquire,
            ttl_ms: Some(10),
        };
        i.leases
            .apply_all(&[(LeaseNamespace::Explicit, explicit)], 100_000_000)
            .unwrap();
        assert_eq!(
            finished_ids(&i.begin_connection(true, Handled::default())),
            ["run:w", "task:b", "task:stale"],
            "explicit leases are not reported"
        );
    }
}
