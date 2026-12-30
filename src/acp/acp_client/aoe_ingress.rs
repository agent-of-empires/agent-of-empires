//! Consumes `_meta.aoe` on inbound `session/update` frames, in arrival order,
//! before anything maps them to events.

use super::session_identity::Admitted;
use crate::acp::aoe_meta::lease::{derived_op, LeaseNamespace, LeaseTable, LeaseTableFull};
use crate::acp::aoe_meta::ordering::{Arrival, ArrivalOrder};
use crate::acp::aoe_meta::{
    self, Envelope, Handled, Primitive, RunAgentState, RunState, WorkflowRun,
};
use crate::acp::background_agent::preview;
use crate::acp::state::{
    BackgroundAgentStatus, BackgroundTaskStatus, Event, IntegrationLostReason, OpenProxyWork,
    ProxyRun, WorkflowAgents, WorkflowRef,
};
use crate::acp::workflow_journal::{completed, detached};
use crate::time::Timestamp;
use agent_client_protocol::v1::schema::SessionUpdate;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A frame waiting in, or released by, the ordering gate.
struct Frame {
    admitted: Admitted,
    local_prompt_signals: bool,
    /// Whether its lease may be taken: live, not replayed history. Decided on
    /// arrival, as a held frame is released after the load ends.
    admit_leases: bool,
    /// Replayed at the session commit, not by a `session/load`.
    replayed: bool,
    /// The prompt epoch when the frame arrived, not when it is released.
    epoch: u64,
    /// The last turn a report on this frame may count for, taken on arrival too.
    turn: u64,
    envelope: Option<Envelope>,
}

/// An admitted envelope and which of its derived ids were already open.
pub(super) struct Lifecycle {
    pub(super) envelope: Envelope,
    pub(super) task_open: bool,
    pub(super) run_open: bool,
    /// The call the update belongs to, which is the id a `monitor` on it ends by.
    pub(super) tool_call_id: Option<String>,
    /// The call that launched its `workflow_run`.
    pub(super) run_tool_call_id: Option<String>,
    /// Launches and ends of the agents its `workflow_run` lists.
    pub(super) agent_events: Vec<Event>,
}

pub(super) struct Delivered {
    pub(super) admitted: Admitted,
    pub(super) local_prompt_signals: bool,
    pub(super) epoch: u64,
    pub(super) turn: u64,
    /// Set when its lifecycle primitives may be applied: live, with the lease
    /// they derive taken, or a replayed update of work still open.
    pub(super) lifecycle: Option<Lifecycle>,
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
    order: Mutex<ArrivalOrder<Frame>>,
    /// Orders lifecycle events with the lapse that closes them, so a stale
    /// `Finished` cannot land after the `Started` of a renewal.
    pub(super) lifecycle_gate: tokio::sync::Mutex<()>,
    /// A lapse keeps these, so a late renewal reopens no agent and a later
    /// reported end still replaces `Detached`.
    run_agents: Mutex<HashMap<String, ProxyRun>>,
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
        let finished = self.finish_all();
        *self.order.lock().expect("aoe ordering mutex poisoned") = ArrivalOrder::default();
        finished
    }

    /// Leases the claimed work the log left open, so it ends within the longest
    /// ttl even if the proxy never mentions it again.
    pub(super) fn seed_open_work(&self, open: OpenProxyWork, now_ms: i64) {
        let lease = |namespace, id: &str| {
            let op = derived_op(id, RunState::Started, Some(aoe_meta::MAX_LEASE_TTL_MS));
            self.leases.apply_all(&[(namespace, op)], now_ms).is_ok()
        };
        if self.handles(Primitive::BackgroundTask) {
            for id in &open.tasks {
                lease(LeaseNamespace::BackgroundTask, id);
            }
        }
        if self.handles(Primitive::WorkflowRun) {
            let mut runs = self.run_agents();
            for (id, run) in open.runs {
                if lease(LeaseNamespace::WorkflowRun, &id) {
                    runs.insert(id, run);
                }
            }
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
        let finished = self.finish_all();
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
        admitted: Admitted,
        local_prompt_signals: bool,
        epoch: u64,
        now_ms: i64,
    ) -> Ingested {
        let update = serde_json::to_value(&admitted.notification.update);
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
                    admitted,
                    local_prompt_signals,
                    epoch,
                    turn,
                    lifecycle: None,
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
        let loading = self.loading_history.load(Ordering::Relaxed);
        let frame = Frame {
            admitted,
            local_prompt_signals,
            admit_leases: local_prompt_signals && !loading,
            replayed: !local_prompt_signals && !loading,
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
                admitted: frame.admitted,
                local_prompt_signals,
                epoch,
                turn,
                lifecycle: None,
                ephemeral: false,
            }]);
        }
        let released = order.arrive(arrival, frame);
        drop(order);
        let Ok(released) = released else {
            return self.lose(IntegrationLostReason::HoldOverflow);
        };
        self.deliver(released, now_ms)
    }

    fn deliver(&self, released: Vec<Frame>, now_ms: i64) -> Ingested {
        let proxied = self.proxied.load(Ordering::Relaxed);
        let mut deliver = Vec::with_capacity(released.len());
        for frame in released {
            let mut lifecycle = None;
            let envelope = match &frame.envelope {
                Some(envelope) if frame.admit_leases => Some(envelope.clone()),
                Some(envelope) if frame.replayed && proxied => self.replayed_updates(envelope),
                _ => None,
            };
            if let Some(envelope) = envelope {
                match self.apply_leases(&envelope, frame.replayed, now_ms) {
                    Ok((task_open, run_open)) => {
                        let tool_call_id = match &frame.admitted.notification.update {
                            SessionUpdate::ToolCall(call) => Some(&call.tool_call_id),
                            SessionUpdate::ToolCallUpdate(call) => Some(&call.tool_call_id),
                            _ => None,
                        }
                        .map(|id| id.0.to_string());
                        let (run_tool_call_id, agent_events) = envelope
                            .workflow_run
                            .as_ref()
                            .map(|run| self.agent_events(run, run_open, tool_call_id.as_deref()))
                            .unwrap_or_default();
                        lifecycle = Some(Lifecycle {
                            envelope,
                            task_open,
                            run_open,
                            tool_call_id,
                            run_tool_call_id,
                            agent_events,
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
            deliver.push(Delivered {
                admitted: frame.admitted,
                local_prompt_signals: frame.local_prompt_signals,
                epoch: frame.epoch,
                turn: frame.turn,
                lifecycle,
                ephemeral: frame.envelope.as_ref().and_then(|e| e.ephemeral) == Some(true),
            });
        }
        Ingested::Deliver(deliver)
    }

    /// Finishes the tasks and runs whose lease expired with no `ended`. Take
    /// `lifecycle_gate` before calling and keep it while emitting: a frame
    /// admitted by `ingest` then emits its `Started` before a drain's `Finished`.
    pub(super) fn lapsed_events(&self, now_ms: i64) -> Vec<Event> {
        self.finish_events(self.leases.drain_expired(now_ms))
    }

    /// Also returns the run's launching call, which a renewal need not carry.
    fn agent_events(
        &self,
        run: &WorkflowRun,
        run_open: bool,
        frame_call: Option<&str>,
    ) -> (Option<String>, Vec<Event>) {
        let name = run
            .progress
            .as_ref()
            .and_then(|p| p.label.as_deref())
            .filter(|label| !label.is_empty())
            .unwrap_or("Workflow");
        let mut runs = self.run_agents();
        let entry = runs.entry(run.id.clone()).or_default();
        let remembered = entry.tool_call_id.take();
        let frame_call = frame_call.map(str::to_string);
        entry.tool_call_id = if run_open {
            remembered.or(frame_call)
        } else {
            frame_call.or(remembered)
        };
        let call = entry.tool_call_id.clone();
        let known = &mut entry.agents;
        let mut events = Vec::new();
        for agent in run.agents.iter().flatten() {
            if known.launched.insert(agent.id.clone()) {
                events.push(Event::BackgroundAgentLaunched {
                    agent_id: agent.id.clone(),
                    tool_call_id: call.clone().unwrap_or_else(|| run.id.clone()),
                    description: preview(&agent.name),
                    prompt: String::new(),
                    model: String::new(),
                    output_file: String::new(),
                    workflow: Some(WorkflowRef {
                        run_id: run.id.clone(),
                        name: name.to_string(),
                        phase: agent.phase.clone().unwrap_or_default(),
                    }),
                    started_at: Timestamp::now(),
                });
            }
            let status = match agent.state {
                RunAgentState::Running => continue,
                RunAgentState::Completed => BackgroundAgentStatus::Completed,
                RunAgentState::Failed => BackgroundAgentStatus::Error,
                RunAgentState::Stopped => BackgroundAgentStatus::Stopped,
            };
            if known.completed.insert(agent.id.clone()) {
                let result = agent.result.as_deref().map(preview);
                let result = result.filter(|r| !r.is_empty());
                events.push(completed(&agent.id, status, result, None));
            }
        }
        if run.state == RunState::Ended {
            events.extend(detach_unreported(known));
            runs.remove(&run.id);
        }
        (call, events)
    }

    fn run_agents(&self) -> std::sync::MutexGuard<'_, HashMap<String, ProxyRun>> {
        self.run_agents
            .lock()
            .expect("aoe run agents mutex poisoned")
    }

    fn finish_all(&self) -> Vec<Event> {
        let finished = self.finish_events(self.leases.clear());
        self.run_agents().clear();
        finished
    }

    fn finish_events(&self, open: Vec<(LeaseNamespace, String)>) -> Vec<Event> {
        let runs = self.run_agents();
        let mut events = Vec::new();
        for (namespace, id) in open {
            match namespace {
                LeaseNamespace::BackgroundTask => events.push(Event::BackgroundTaskFinished {
                    task_id: id,
                    // Tracking ended; this does not prove the process died.
                    status: Some(BackgroundTaskStatus::Stopped),
                    exit_code: None,
                    ended_at: None,
                }),
                LeaseNamespace::WorkflowRun => {
                    let agents = runs.get(&id).map(|run| &run.agents);
                    events.extend(agents.into_iter().flat_map(detach_unreported));
                    events.push(Event::workflow_run_stopped(id));
                }
                LeaseNamespace::Explicit => {}
            }
        }
        events
    }

    /// All a replayed frame may do: end a task still open, and update or end a
    /// run still open.
    fn replayed_updates(&self, envelope: &Envelope) -> Option<Envelope> {
        let updates = Envelope {
            lease: None,
            wakeup: None,
            monitor: None,
            background_task: envelope
                .background_task
                .clone()
                .filter(|t| t.state == RunState::Ended)
                .filter(|t| self.leases.is_open(LeaseNamespace::BackgroundTask, &t.id)),
            workflow_run: envelope
                .workflow_run
                .clone()
                .filter(|r| self.leases.is_open(LeaseNamespace::WorkflowRun, &r.id)),
            ..envelope.clone()
        };
        (updates.background_task.is_some() || updates.workflow_run.is_some()).then_some(updates)
    }

    /// The explicit lease and the task leases a background task or workflow run
    /// derives, admitted together. Returns whether the task and the run were already open.
    /// A replayed frame renews none.
    fn apply_leases(
        &self,
        envelope: &Envelope,
        replayed: bool,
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
        let renews = |run: &&WorkflowRun| !replayed || run.state == RunState::Ended;
        if let Some(run) = envelope.workflow_run.as_ref().filter(renews) {
            slots.1 = Some(ops.len());
            let op = derived_op(&run.id, run.state, run.ttl_ms);
            ops.push((LeaseNamespace::WorkflowRun, op));
        }
        let was_open = self.leases.apply_all(&ops, now_ms)?;
        if let (Some(lease), Some(_)) = (&envelope.lease, &envelope.wakeup) {
            // The explicit op is first; a lease already open keeps what it covers.
            if lease.op != aoe_meta::LeaseVerb::Release && !was_open[0] {
                self.leases.mark_wakeup_only(&lease.id);
            }
        }
        let open = |slot: Option<usize>| slot.is_some_and(|i| was_open[i]);
        Ok((open(slots.0), replayed || open(slots.1)))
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
        Ingested::Lost(reason, self.finish_events(self.leases.clear()))
    }
}

fn detach_unreported(agents: &WorkflowAgents) -> Vec<Event> {
    let mut open: Vec<_> = agents.launched.difference(&agents.completed).collect();
    open.sort();
    open.into_iter().map(|id| detached(id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{SessionNotification, ToolCall, ToolCallUpdate};
    use serde_json::json;

    fn frame(id: &str, aoe: serde_json::Value) -> Admitted {
        let mut tc = ToolCall::new(id.to_string(), "T");
        if !aoe.is_null() {
            tc.meta = json!({ "aoe": aoe }).as_object().cloned();
        }
        Admitted {
            notification: SessionNotification::new("s", SessionUpdate::ToolCall(tc)),
            from_child: false,
            announced: false,
            delegation: None,
        }
    }

    fn ids(ingested: Ingested) -> Vec<String> {
        let Ingested::Deliver(frames) = ingested else {
            panic!("expected delivery");
        };
        frames
            .into_iter()
            .map(|d| match d.admitted.notification.update {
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
    fn a_typed_monitor_waits_until_its_own_call_is_ended() {
        let i = ingress(true);
        let tmp = tempfile::tempdir().unwrap();
        let store =
            crate::acp::event_store::EventStore::open(&tmp.path().join("acp.db"), 1000).unwrap();
        let mut seq = 0;
        let mut waits_after = |frame: Admitted| {
            let Ingested::Deliver(frames) = i.ingest(frame, true, 0, 0) else {
                panic!("expected delivery");
            };
            for lifecycle in frames.iter().flat_map(|f| &f.lifecycle) {
                for event in super::super::update_events::lifecycle_events(lifecycle) {
                    seq += 1;
                    store.record("s", seq, &event).unwrap();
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
        for n in 0..2 {
            ids(i.ingest(frame("f", json!(null)), true, 0, n));
        }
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
            .map(|d| match &d.admitted.notification.update {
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
                Event::WorkflowRunFinished { run_id, .. } => format!("run:{run_id}"),
                Event::BackgroundAgentCompleted {
                    agent_id, status, ..
                } => format!("agent:{agent_id}:{status:?}"),
                _ => panic!("unexpected event"),
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn seeded_work_the_proxy_never_mentions_again_ends_within_an_hour() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
        let open = || OpenProxyWork {
            tasks: vec!["t".into()],
            runs: vec![(
                "r".into(),
                ProxyRun {
                    agents: WorkflowAgents {
                        launched: ids(&["done", "open"]),
                        completed: ids(&["done"]),
                    },
                    ..Default::default()
                },
            )],
        };
        let hour = aoe_meta::MAX_LEASE_TTL_MS as i64;
        let both = [Primitive::BackgroundTask, Primitive::WorkflowRun];
        let all_ended = ["agent:open:Detached", "run:r", "task:t"];
        for (claimed, want) in [(&both[..], &all_ended[..]), (&[], &[])] {
            let i = AoeIngress::default();
            i.begin_connection(true, claimed.iter().copied().collect());
            i.seed_open_work(open(), 0);
            assert!(i.lapsed_events(hour - 1).is_empty(), "{claimed:?}");
            assert_eq!(finished_ids(&i.lapsed_events(hour)), want, "{claimed:?}");
        }
    }

    #[test]
    fn a_replayed_renewal_reports_its_agents_and_renews_no_lease() {
        let i = ingress(true);
        let run = |state: &str| {
            json!({"v": 5, "key": state, "background_task": {"id": "t", "state": "started", "ttl_ms": 60_000},
                "workflow_run": {"id": "r", "state": "started", "ttl_ms": 60_000,
                    "agents": [{"id": "a", "name": "a", "state": state}]}})
        };
        let replay = |aoe| match i.ingest(frame("c", aoe), false, 0, 0) {
            Ingested::Deliver(mut frames) => frames.remove(0).lifecycle,
            _ => panic!("expected delivery"),
        };
        assert!(replay(run("stopped")).is_none(), "an unknown run");
        ids(i.ingest(frame("c", run("running")), true, 0, 0));
        let updated = i.ingest(frame("c", run("completed")), false, 0, 50_000);
        let Ingested::Deliver(frames) = updated else {
            panic!("expected delivery");
        };
        let lifecycle = frames[0].lifecycle.as_ref().unwrap();
        assert!(lifecycle.run_open && lifecycle.envelope.background_task.is_none());
        assert_eq!(finished_ids(&lifecycle.agent_events), ["agent:a:Completed"]);
        assert_eq!(finished_ids(&i.lapsed_events(60_000)), ["run:r", "task:t"]);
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
