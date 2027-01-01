//! Subagent sessions: the ACP subagents RFD's child sessions, which share the
//! parent's connection and arrive addressed to their own session id.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    ContentBlock, SessionId, SessionMessage, SessionUpdate, StateUpdate, SubagentUpdate,
};

use super::notifications::Shared;
use crate::acp::acp_client::config_options::map_acp_config_option;
use crate::acp::acp_client::lifecycle::ASYNC_AGENT_LAUNCHED;
use crate::acp::acp_client::session_identity::ChildRoute;
use crate::acp::acp_client::tool_context::{
    apply_restored_presentation, capture_tool_context_input, restore_presentation,
    update_tool_context_cache,
};
use crate::acp::acp_client::tool_output::preview_args;
use crate::acp::acp_client::update_events::map_update_to_events;
use crate::acp::acp_client::watchdog::OFF_PROTOCOL_WORK_GRACE_FLOOR;
use crate::acp::event_sender::EventSender;
use crate::acp::state::{
    ConfigOptionCategory, Event, SubagentRecord, SubagentState, ToolCall, ToolOutputBlock,
};

/// A background child's card, open until the child goes idle, and the text
/// of its latest message: its answer once it ends.
#[derive(Debug)]
pub(super) struct BackgroundReport {
    tool_call_id: String,
    provenance: Option<std::sync::Arc<crate::acp::event_sender::NativeChildProvenance>>,
    message_id: Option<String>,
    text: String,
    /// A hand-back is already visible; only a terminal error needs another row.
    handed_back: bool,
    /// An earlier run's report is on the card, so a success without text adds nothing.
    resumed: bool,
}

pub(super) struct LiveSubagent {
    record: SubagentRecord,
    idle_before_unknown: bool,
}

fn patch<T>(slot: &mut Option<T>, incoming: MaybeUndefined<T>) {
    match incoming {
        MaybeUndefined::Undefined => {}
        MaybeUndefined::Null => *slot = None,
        MaybeUndefined::Value(value) => *slot = Some(value),
    }
}

fn apply_state(record: &mut SubagentRecord, state: MaybeUndefined<StateUpdate>) {
    let (state, stop) = match state {
        MaybeUndefined::Undefined => return,
        MaybeUndefined::Null => (SubagentState::Unknown, None),
        MaybeUndefined::Value(StateUpdate::Running(_)) => (SubagentState::Running, None),
        MaybeUndefined::Value(StateUpdate::RequiresAction(_)) => {
            (SubagentState::RequiresAction, None)
        }
        MaybeUndefined::Value(StateUpdate::Idle(idle)) => {
            // The reason is an open string: the RFD reserves future values.
            let stop = idle
                .stop_reason
                .and_then(|reason| serde_json::to_value(reason).ok());
            (SubagentState::Idle, stop)
        }
        MaybeUndefined::Value(_) => (SubagentState::Unknown, None),
    };
    let field = |key: &str| {
        let value = stop.as_ref()?.get(key)?;
        value.as_str().map(str::to_owned)
    };
    record.state = state;
    record.stop_reason = field("stopReason");
    record.error = stop.as_ref().and_then(|stop| {
        stop.get("error")?
            .get("message")?
            .as_str()
            .map(str::to_owned)
    });
}

fn merge_update(record: &mut SubagentRecord, parent: &SessionId, update: SubagentUpdate) {
    record.parent_session_id = parent.0.to_string();
    patch(&mut record.title, update.title);
    patch(&mut record.description, update.description);
    apply_state(record, update.state);
}

#[derive(Default)]
pub(super) struct ChildActivity {
    pub last: i64,
    pub prompt: Option<(u64, i64)>,
}

fn heard_within_floor(
    seen: &HashMap<String, ChildActivity>,
    child: &str,
    now_ms: i64,
    epoch: Option<u64>,
) -> bool {
    let floor = OFF_PROTOCOL_WORK_GRACE_FLOOR.as_millis() as i64;
    let at = seen.get(child).and_then(|seen| match epoch {
        None => Some(seen.last),
        Some(epoch) => seen
            .prompt
            .filter(|(observed, _)| *observed == epoch)
            .map(|(_, at)| at),
    });
    at.is_some_and(|at| now_ms - at < floor)
}

impl Shared {
    /// A child still holds its parent's turn open. One silent past the
    /// off-protocol floor lost its idle update, so it stops counting, whatever
    /// its siblings send.
    pub(super) fn subagent_working(&self, now_ms: i64) -> bool {
        self.subagent_working_for(now_ms, None)
    }

    pub(super) fn subagent_working_for(&self, now_ms: i64, epoch: Option<u64>) -> bool {
        let seen = self
            .subagent_seen
            .lock()
            .expect("subagent seen mutex poisoned");
        self.subagents
            .lock()
            .expect("subagents mutex poisoned")
            .iter()
            .any(|(id, entry)| {
                entry.record.state.is_active() && heard_within_floor(&seen, id, now_ms, epoch)
            })
    }

    /// Publish each child that fell silent past the floor as cancelled, so the
    /// log stops counting it. Its idle state keeps it from publishing twice.
    /// Check and edit share both locks, so a concurrent update is never
    /// overwritten.
    pub(super) async fn expire_silent_subagents(&self, now_ms: i64) {
        let expired: Vec<SubagentRecord> = {
            let seen = self
                .subagent_seen
                .lock()
                .expect("subagent seen mutex poisoned");
            self.subagents
                .lock()
                .expect("subagents mutex poisoned")
                .iter_mut()
                .filter(|(id, entry)| {
                    entry.record.state.is_active()
                        && (self.control.is_none() || seen.contains_key(*id))
                        && !heard_within_floor(&seen, id, now_ms, None)
                })
                .map(|(_, entry)| {
                    let record = &mut entry.record;
                    record.state = SubagentState::Idle;
                    record.stop_reason = Some("cancelled".into());
                    record.clone()
                })
                .collect()
        };
        for subagent in expired {
            let sender = if let Some(proof) = &subagent.provenance {
                let mut metadata = crate::acp::event_sender::EventMetadata::history();
                metadata.native_origin = Some(proof.origin);
                metadata.child_provenance = Some(proof.clone());
                metadata.reported_session_id =
                    Some(SessionId::from(subagent.parent_session_id.clone()));
                self.event_tx.with_metadata(metadata)
            } else {
                self.event_tx.clone()
            };
            _ = sender
                .send(Event::SubagentUpdated {
                    subagent,
                    at: crate::time::Timestamp::now(),
                })
                .await;
        }
    }

    /// A running child would lose its routes if the conversation reset.
    pub(super) fn has_active_subagent(&self) -> bool {
        self.subagents
            .lock()
            .expect("subagents mutex poisoned")
            .values()
            .any(|entry| entry.record.state.is_active())
    }

    /// Merge `edit` into the child's snapshot and publish the result.
    fn merge_subagent(
        &self,
        route: &(SessionId, ChildRoute),
        parent: &SessionId,
        child: &SessionId,
        edit: impl FnOnce(&mut SubagentRecord, bool),
    ) -> SubagentRecord {
        let fresh = || LiveSubagent {
            record: SubagentRecord {
                session_id: child.0.to_string(),
                parent_session_id: parent.0.to_string(),
                provenance: route.1.provenance.clone(),
                parent_tool_call_id: None,
                title: None,
                description: None,
                state: SubagentState::default(),
                stop_reason: None,
                error: None,
                cancel_capable: route.1.cancel_capable,
                model: None,
                background: false,
                report_id: None,
                runs: 0,
            },
            idle_before_unknown: false,
        };
        let apply = |entry: &mut LiveSubagent| {
            let record = &mut entry.record;
            // Null clears the published state, not the boundary between runs.
            let was_idle = record.state == SubagentState::Idle || entry.idle_before_unknown;
            edit(record, was_idle);
            entry.idle_before_unknown = record.state == SubagentState::Unknown && was_idle;
            record.clone()
        };
        // A late frame retains its display history, never the replacement's live cache.
        let current_route = self
            .ingress
            .child_route(child)
            .is_some_and(|current| current.same_delivery_route(&route.1));
        if current_route {
            let mut subagents = self.subagents.lock().expect("subagents mutex poisoned");
            let entry = subagents.entry(child.0.to_string()).or_insert_with(fresh);
            if entry.record.provenance != route.1.provenance {
                *entry = fresh();
            }
            entry.record.cancel_capable = route.1.cancel_capable;
            apply(entry)
        } else {
            apply(&mut fresh())
        }
    }

    async fn publish_subagent(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        parent: &SessionId,
        child: &SessionId,
        edit: impl FnOnce(&mut SubagentRecord),
    ) {
        let record = self.merge_subagent(route, parent, child, |record, _| edit(record));
        _ = sender
            .send(Event::SubagentUpdated {
                subagent: record,
                at: crate::time::Timestamp::now(),
            })
            .await;
    }

    /// While a load replays, a subagent update only adds a child the log
    /// lacks: no watchdog, turn or background report. Each child's updates merge
    /// silently, and a frame without a state only adds its title and description
    /// to a child already seen.
    pub(super) fn merge_replayed_subagent(
        &self,
        route: &(SessionId, ChildRoute),
        parent: SessionId,
        mut update: SubagentUpdate,
    ) {
        let child = update.session_id.clone();
        if route.0 != child || route.1.parent != parent {
            return;
        }
        if self
            .logged_subagents
            .lock()
            .expect("logged subagents mutex poisoned")
            .contains(child.0.as_ref())
        {
            return;
        }
        if !matches!(
            update.state,
            MaybeUndefined::Value(
                StateUpdate::Running(_) | StateUpdate::RequiresAction(_) | StateUpdate::Idle(_)
            )
        ) {
            let replayed = self
                .replayed_children
                .lock()
                .expect("replayed children mutex poisoned")
                .contains(&child.0.to_string());
            if !replayed {
                return;
            }
            update.state = MaybeUndefined::Undefined;
        }
        self.merge_subagent(route, &parent, &child, |record, _| {
            merge_update(record, &parent, update);
        });
        let mut replayed = self
            .replayed_children
            .lock()
            .expect("replayed children mutex poisoned");
        if !replayed.contains(&child.0.to_string()) {
            replayed.push(child.0.to_string());
        }
    }

    /// What the agent sends from here on is live, not history.
    pub(super) fn end_history_replay(&self) {
        if !self.suppress_history_replay.swap(false, Ordering::Relaxed) {
            return;
        }
        self.logged_subagents
            .lock()
            .expect("logged subagents mutex poisoned")
            .extend(
                self.replayed_children
                    .lock()
                    .expect("replayed children mutex poisoned")
                    .iter()
                    .cloned(),
            );
    }

    /// The adapter sends a restored child's old state again after the load.
    /// Only a child that works again may replace its restored row.
    fn keeps_restored_row(&self, child: &SessionId, state: &MaybeUndefined<StateUpdate>) -> bool {
        let mut restored = self
            .logged_subagents
            .lock()
            .expect("logged subagents mutex poisoned");
        if !matches!(
            state,
            MaybeUndefined::Value(StateUpdate::Running(_) | StateUpdate::RequiresAction(_))
        ) {
            return restored.contains(child.0.as_ref());
        }
        if restored.remove(child.0.as_ref()) {
            self.replayed_children
                .lock()
                .expect("replayed children mutex poisoned")
                .retain(|id| id != child.0.as_ref());
        }
        false
    }

    /// A failed load leaves no conversation for its replayed children.
    pub(super) fn discard_replayed_subagents(&self) {
        let replayed = std::mem::take(
            &mut *self
                .replayed_children
                .lock()
                .expect("replayed children mutex poisoned"),
        );
        let mut subagents = self.subagents.lock().expect("subagents mutex poisoned");
        for id in replayed {
            subagents.remove(&id);
        }
    }

    /// Publish each replayed child once, in order. A child that is still working
    /// died with the old adapter, so it is never running or cancellable.
    pub(super) async fn publish_replayed_subagents(&self) {
        let replayed = std::mem::take(
            &mut *self
                .replayed_children
                .lock()
                .expect("replayed children mutex poisoned"),
        );
        for id in replayed {
            let subagent = {
                let mut subagents = self.subagents.lock().expect("subagents mutex poisoned");
                let Some(entry) = subagents.get_mut(&id) else {
                    continue;
                };
                let record = &mut entry.record;
                record.cancel_capable = false;
                if record.state.is_active() {
                    record.state = SubagentState::Idle;
                    record.stop_reason = Some("cancelled".into());
                }
                record.clone()
            };
            let sender = if let Some(proof) = &subagent.provenance {
                let mut metadata = crate::acp::event_sender::EventMetadata::history();
                metadata.native_origin = Some(proof.origin);
                metadata.child_provenance = Some(proof.clone());
                metadata.reported_session_id =
                    Some(SessionId::from(subagent.parent_session_id.clone()));
                self.event_tx.with_metadata(metadata)
            } else {
                self.event_tx.clone()
            };
            _ = sender
                .send(Event::SubagentUpdated {
                    subagent,
                    at: crate::time::Timestamp::now(),
                })
                .await;
        }
    }

    /// `parent` is the session the announcement arrived on.
    pub(super) async fn handle_subagent_update(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        parent: SessionId,
        update: SubagentUpdate,
    ) {
        let child = update.session_id.clone();
        // Ingress registers only announcements that name a valid child of the
        // session they arrived on; anything else is dropped here.
        if route.0 != child || route.1.parent != parent {
            return;
        }
        if self.keeps_restored_row(&child, &update.state) {
            return;
        }
        let mut resumed_card = None;
        let record = self.merge_subagent(route, &parent, &child, |record, was_idle| {
            merge_update(record, &parent, update);
            if was_idle && record.background && record.state.is_active() {
                record.report_id = None;
                resumed_card = record.parent_tool_call_id.clone();
            }
        });
        if let Some(tool_call_id) = resumed_card {
            // A new run owns a fresh answer, even if cancellation left the
            // previous report open. Repeated active updates keep its chunks.
            self.background_reports
                .lock()
                .expect("background reports mutex poisoned")
                .insert(
                    child.0.to_string(),
                    BackgroundReport {
                        tool_call_id,
                        provenance: route.1.provenance.clone(),
                        message_id: None,
                        text: String::new(),
                        handed_back: false,
                        resumed: true,
                    },
                );
        }
        _ = sender
            .send(Event::SubagentUpdated {
                subagent: record,
                at: crate::time::Timestamp::now(),
            })
            .await;
        self.finish_background_report(sender, route, &child).await;
    }

    /// An idle background child's answer, or its error, completes its card.
    /// A cancelled or orphaned one leaves it open for the turn's end to mark stopped.
    async fn finish_background_report(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        child: &SessionId,
    ) {
        let (stop_reason, error) = {
            let subagents = self.subagents.lock().expect("subagents mutex poisoned");
            match subagents
                .get(child.0.as_ref())
                .map(|entry| &entry.record)
                .filter(|record| record.provenance == route.1.provenance)
            {
                Some(record) if record.state == SubagentState::Idle => {
                    (record.stop_reason.clone(), record.error.clone())
                }
                _ => return,
            }
        };
        // Any other stop keeps the report for a later end_turn or error.
        let is_error = match stop_reason.as_deref() {
            Some("end_turn") => false,
            Some("error") => true,
            _ => return,
        };
        let report = {
            let mut reports = self
                .background_reports
                .lock()
                .expect("background reports mutex poisoned");
            if !reports
                .get(child.0.as_ref())
                .is_some_and(|report| report.provenance == route.1.provenance)
            {
                return;
            }
            reports.remove(child.0.as_ref())
        };
        let Some(report) = report else {
            return;
        };
        if !is_error && (report.handed_back || report.resumed && report.text.is_empty()) {
            return;
        }
        let text = match error {
            Some(error) if is_error => error,
            _ => report.text,
        };
        self.emit_card_completion(sender, route, child, report.tool_call_id, text, is_error)
            .await;
    }

    /// `session` is the session the message arrived on. The adapter hides the
    /// Agent call, so the delegation prompt (parent to child) becomes the card
    /// that nests the child's tool calls, and the child's reply or hand-back
    /// report (child to parent) completes it. Other messages are dropped.
    pub(super) async fn handle_session_message(
        &self,
        events: &EventSender,
        route: &(SessionId, ChildRoute),
        session: SessionId,
        message: SessionMessage,
    ) {
        let (MaybeUndefined::Value(sender), MaybeUndefined::Value(recipient)) =
            (&message.sender_session_id, &message.recipient_session_id)
        else {
            return;
        };
        let child_of_session = |id: &SessionId| route.0 == *id && route.1.parent == session;
        let text: String = match &message.content {
            MaybeUndefined::Value(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect(),
            _ => String::new(),
        };
        if *sender == session && child_of_session(recipient) {
            self.start_delegation_card(
                events,
                route,
                &session,
                recipient,
                message.message_id.0.to_string(),
                text,
            )
            .await;
        } else if *recipient == session && child_of_session(sender) {
            self.complete_delegation_card(events, route, sender, &message.message_id.0, text)
                .await;
        }
    }

    /// The first parent-to-child message links the child to its launch. Later
    /// ones are follow-ups, not new launches.
    async fn start_delegation_card(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        parent: &SessionId,
        child: &SessionId,
        message_id: String,
        prompt: String,
    ) {
        let (title, description, outer) = {
            let subagents = self.subagents.lock().expect("subagents mutex poisoned");
            let Some(record) = subagents
                .get(child.0.as_ref())
                .map(|entry| &entry.record)
                .filter(|record| record.provenance == route.1.provenance)
            else {
                return;
            };
            if record.parent_tool_call_id.is_some() {
                return;
            }
            (
                record.title.clone(),
                record.description.clone(),
                subagents
                    .get(parent.0.as_ref())
                    .map(|entry| &entry.record)
                    .filter(|record| match (&record.provenance, &route.1.provenance) {
                        (Some(parent), Some(child)) => {
                            parent.origin == child.origin
                                && parent.ancestry.as_ref()
                                    == &child.ancestry[..child.ancestry.len() - 1]
                        }
                        (None, None) => route.1.source.is_none(),
                        _ => false,
                    })
                    .and_then(|record| record.parent_tool_call_id.clone()),
            )
        };
        let name = title.clone().or(description.clone()).unwrap_or_default();
        let args = serde_json::json!({ "description": description.or(title), "prompt": prompt });
        _ = sender
            .send(Event::ToolCallStarted {
                tool_call: ToolCall {
                    id: message_id.clone(),
                    name,
                    kind: "think".into(),
                    args_preview: preview_args(&args),
                    prompt: None,
                    started_at: crate::time::Timestamp::now(),
                    parent_tool_call_id: outer,
                    memory_recall: None,
                    tool_presentation: None,
                    diffs: Vec::new(),
                },
            })
            .await;
        self.publish_subagent(sender, route, parent, child, |record| {
            record.parent_tool_call_id = Some(message_id);
        })
        .await;
    }

    async fn complete_delegation_card(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        child: &SessionId,
        message_id: &str,
        reply: String,
    ) {
        let Some(tool_call_id) = self
            .subagents
            .lock()
            .expect("subagents mutex poisoned")
            .get(child.0.as_ref())
            .map(|entry| &entry.record)
            .filter(|record| record.provenance == route.1.provenance)
            .and_then(|record| record.parent_tool_call_id.clone())
        else {
            return;
        };
        // The adapter sends an async launch's acknowledgement as its reply
        // when the Agent call lacks `run_in_background`.
        let launch_notice = message_id == format!("{tool_call_id}:reply")
            && reply
                .lines()
                .any(|line| line.trim_start().starts_with(ASYNC_AGENT_LAUNCHED));
        if !launch_notice {
            return self
                .emit_card_completion(sender, route, child, tool_call_id, reply, false)
                .await;
        }
        self.background_reports
            .lock()
            .expect("background reports mutex poisoned")
            .insert(
                child.0.to_string(),
                BackgroundReport {
                    tool_call_id,
                    provenance: route.1.provenance.clone(),
                    message_id: None,
                    text: String::new(),
                    handed_back: false,
                    resumed: false,
                },
            );
        self.publish_subagent(sender, route, &route.1.parent, child, |record| {
            record.background = true
        })
        .await;
    }

    async fn emit_card_completion(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        child: &SessionId,
        tool_call_id: String,
        reply: String,
        is_error: bool,
    ) {
        let subagent = {
            let mut subagents = self.subagents.lock().expect("subagents mutex poisoned");
            subagents
                .get_mut(child.0.as_ref())
                .map(|entry| &mut entry.record)
                .filter(|record| record.background && record.provenance == route.1.provenance)
                .map(|record| {
                    // An error belongs to the same report as an already published hand-back.
                    if !is_error || record.report_id.is_none() {
                        record.report_id = Some(uuid::Uuid::new_v4().to_string());
                    }
                    record.clone()
                })
        };
        let subagent_report_id = subagent
            .as_ref()
            .and_then(|record| record.report_id.clone());
        if let Some(subagent) = subagent {
            // The buffer stays open: the run can still end in an error.
            if let Some(report) = self
                .background_reports
                .lock()
                .expect("background reports mutex poisoned")
                .get_mut(child.0.as_ref())
            {
                report.handed_back = true;
            }
            _ = sender
                .send(Event::SubagentUpdated {
                    subagent,
                    at: crate::time::Timestamp::now(),
                })
                .await;
        }
        _ = sender
            .send(Event::ToolCallCompleted {
                tool_call_id,
                is_error,
                subagent_report_id,
                output: vec![ToolOutputBlock::Text {
                    text: reply.clone(),
                }],
                content: reply,
                completed_at: crate::time::Timestamp::now(),
                async_subagent: false,
                output_redacted: false,
            })
            .await;
    }

    /// Only a child's tool calls and model reach the transcript; its own
    /// lifecycle must never read as the root session's. A background child's
    /// latest message is kept as its answer.
    pub(super) async fn handle_child_notification(
        &self,
        sender: &EventSender,
        route: &(SessionId, ChildRoute),
        child: SessionId,
        update: SessionUpdate,
    ) {
        match update {
            SessionUpdate::SubagentUpdate(nested) => {
                self.handle_subagent_update(sender, route, child, nested)
                    .await
            }
            SessionUpdate::AgentMessageChunk(chunk) => {
                let ContentBlock::Text(text) = chunk.content else {
                    return;
                };
                let id = chunk.message_id.map(|id| id.0.to_string());
                let mut reports = self
                    .background_reports
                    .lock()
                    .expect("background reports mutex poisoned");
                if let Some(report) = reports
                    .get_mut(child.0.as_ref())
                    .filter(|report| report.provenance == route.1.provenance)
                {
                    if id.is_some() && id != report.message_id {
                        report.message_id = id;
                        report.text.clear();
                    }
                    report.text.push_str(&text.text);
                }
            }
            tool @ (SessionUpdate::ToolCall(_) | SessionUpdate::ToolCallUpdate(_)) => {
                // Prose before a tool call is not the child's answer.
                if matches!(tool, SessionUpdate::ToolCall(_)) {
                    if let Some(report) = self
                        .background_reports
                        .lock()
                        .expect("background reports mutex poisoned")
                        .get_mut(child.0.as_ref())
                        .filter(|report| report.provenance == route.1.provenance)
                    {
                        report.text.clear();
                    }
                }
                let link = self
                    .subagents
                    .lock()
                    .expect("subagents mutex poisoned")
                    .get(child.0.as_ref())
                    .map(|entry| &entry.record)
                    .filter(|record| record.provenance == route.1.provenance)
                    .and_then(|record| record.parent_tool_call_id.clone());
                let mut source = capture_tool_context_input(&tool);
                let restored =
                    restore_presentation(&self.tool_context_cache, &self.tool_presentations, &tool);
                let mut events = map_update_to_events(
                    tool,
                    self.profile,
                    self.aoe.handled(),
                    &self.tool_presentations,
                );
                apply_restored_presentation(&mut events, restored);
                for mut event in events {
                    match &mut event {
                        Event::ToolCallStarted { tool_call } => {
                            if tool_call.parent_tool_call_id.is_none() {
                                tool_call.parent_tool_call_id = link.clone();
                            }
                        }
                        Event::ToolCallCompleted { .. }
                        | Event::ToolCallUpdated { .. }
                        | Event::ToolCallContent { .. }
                        | Event::DiffEmitted { .. } => {}
                        _ => continue,
                    }
                    update_tool_context_cache(&self.tool_context_cache, &mut event, &mut source);
                    if sender.send(event).await.is_err() {
                        break;
                    }
                }
            }
            SessionUpdate::ConfigOptionUpdate(options) => {
                let model = options
                    .config_options
                    .into_iter()
                    .filter_map(map_acp_config_option)
                    .find(|option| option.category == ConfigOptionCategory::Model)
                    .map(|option| {
                        option
                            .options
                            .iter()
                            .find(|choice| choice.value == option.current_value)
                            .map_or(option.current_value.clone(), |choice| choice.name.clone())
                    });
                let parent = &route.1.parent;
                self.publish_subagent(sender, route, parent, &child, |record| record.model = model)
                    .await;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::notifications::now_ms;
    use super::*;
    use crate::acp::acp_client::lifecycle::LifecycleSignal;

    use crate::acp::acp_client::session_identity::{SessionIngress, MAX_CHILDREN};
    use crate::acp::acp_client::SessionState;
    use crate::acp::agent_profiles::CLAUDE;
    use crate::acp::event_sender::EventMetadata;
    use agent_client_protocol::v1::schema::SessionNotification;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    fn notification(value: serde_json::Value) -> SessionNotification {
        serde_json::from_value(value).expect("notification")
    }

    fn announce(parent: &str, state: &str) -> SessionNotification {
        notification(serde_json::json!({
            "sessionId": parent,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child",
                "title": "Explore",
                "state": { "state": state },
                "capabilities": { "cancel": {} },
            },
        }))
    }

    /// The parent-view delegation message `linkedSessionMessages` publishes.
    fn delegation(id: &str, child: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "sessionId": "root",
            "update": {
                "sessionUpdate": "session_message",
                "messageId": id,
                "senderSessionId": "root",
                "recipientSessionId": child,
                "recipientMessageId": id,
                "content": [{ "type": "text", "text": text }],
            },
        })
    }

    /// A child's message to its parent: a foreground reply (`<launch>:reply`)
    /// or a hand-back report.
    fn to_parent(id: &str, sender: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "sessionId": "root",
            "update": {
                "sessionUpdate": "session_message",
                "messageId": id,
                "senderSessionId": sender,
                "recipientSessionId": "root",
                "content": [{ "type": "text", "text": text }],
            },
        })
    }

    fn harness() -> (
        Arc<SessionIngress>,
        Shared,
        mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    ) {
        let ingress = Arc::new(SessionIngress::new(Some("root".to_string().into())));
        let (event_tx, events) = mpsc::channel(32);
        let (lifecycle_tx, _lifecycle) = mpsc::channel(16);
        let shared = Shared::new(
            event_tx.into(),
            "test".into(),
            &CLAUDE,
            lifecycle_tx,
            Arc::new(SessionState::default()),
            Arc::new(AtomicBool::new(false)),
            None,
            ingress.clone(),
            None,
            Arc::default(),
            None,
            Arc::default(),
        );
        (ingress, shared, events)
    }

    /// Every event published.
    async fn drain_all(
        shared: Shared,
        mut events: mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    ) -> Vec<Event> {
        drop(shared);
        let mut all = Vec::new();
        while let Some(event) = events.recv().await {
            let crate::acp::event_sender::SdkEvent::Data(data) = event else {
                panic!("unmanaged child fixture produced a private SDK barrier");
            };
            all.push(Arc::try_unwrap(data.event).unwrap());
        }
        all
    }

    /// Every event published, without the `TurnStarted` that idle child
    /// traffic opens a turn with.
    async fn drain(
        shared: Shared,
        events: mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    ) -> Vec<Event> {
        let mut all = drain_all(shared, events).await;
        all.retain(|event| !matches!(event, Event::TurnStarted { .. }));
        all
    }

    /// A `session/load` replays every past child. Its children died with the
    /// old adapter, so the replay publishes nothing and arms nothing, but
    /// still routes.
    #[tokio::test]
    async fn load_replay_leaves_a_logged_child_as_logged() {
        let ingress = Arc::new(SessionIngress::new(Some("root".to_string().into())));
        let (event_tx, events) = mpsc::channel(16);
        let (lifecycle_tx, _lifecycle) = mpsc::channel(16);
        let shared = Shared::new(
            event_tx.into(),
            "test".into(),
            &CLAUDE,
            lifecycle_tx,
            Arc::new(SessionState::default()),
            Arc::new(AtomicBool::new(true)),
            None,
            ingress.clone(),
            None,
            Arc::default(),
            None,
            Arc::default(),
        );
        shared.prompt_epoch.store(1, Ordering::Relaxed);
        shared
            .logged_subagents
            .lock()
            .unwrap()
            .insert("child".into());
        shared.aoe.set_loading_history(true);
        shared
            .suppress_history_replay
            .store(true, Ordering::Relaxed);
        for frame in [
            serde_json::to_value(announce("root", "running")).unwrap(),
            delegation("tool-1", "child", "find the bug"),
            serde_json::json!({
                "sessionId": "child",
                "update": { "sessionUpdate": "tool_call", "toolCallId": "child-tool",
                            "title": "Read", "kind": "read", "status": "completed" },
            }),
            subagent_state("child", "idle"),
        ] {
            feed(&ingress, &shared, frame).await;
        }
        shared.end_history_replay();
        shared.publish_replayed_subagents().await;
        shared.aoe.set_loading_history(false);
        feed(&ingress, &shared, subagent_state("child", "idle")).await;

        assert!(ingress.child_route(&"child".to_string().into()).is_some());
        assert!(!shared.has_active_subagent());
        let events = drain_all(shared, events).await;
        assert!(events.is_empty(), "{events:?}");
        // The replayed idle state still frees the route at the cap.
        for i in 0..MAX_CHILDREN - 1 {
            route_only(&ingress, subagent_state(&format!("r{i}"), "running")).await;
        }
        route_only(&ingress, subagent_state("new", "running")).await;
        assert!(ingress.child_route(&"child".to_string().into()).is_none());
    }

    /// A replayed child the log lacks is published once, when the load
    /// replies; one still working is clamped to cancelled.
    #[tokio::test]
    async fn load_replay_adds_a_child_the_log_lacks_once() {
        let (ingress, shared, events) = harness();
        shared
            .suppress_history_replay
            .store(true, Ordering::Relaxed);
        shared.aoe.set_loading_history(true);
        let titled = |child: &str| {
            serde_json::json!({
                "sessionId": "root",
                "update": {
                    "sessionUpdate": "subagent_update", "sessionId": child, "title": "Explore",
                },
            })
        };
        for frame in [
            subagent_state("c2", "running"),
            titled("c2"),
            subagent_state("c2", "idle"),
            subagent_state("c3", "running"),
            // Never reported a state, so it is no child to show.
            titled("c4"),
        ] {
            feed(&ingress, &shared, frame).await;
        }
        shared.end_history_replay();
        shared.publish_replayed_subagents().await;
        shared.aoe.set_loading_history(false);
        feed(&ingress, &shared, subagent_state("c2", "idle")).await;
        let rows: Vec<_> = drain_all(shared, events)
            .await
            .into_iter()
            .filter_map(|event| match event {
                Event::SubagentUpdated { subagent: s, .. } => {
                    Some((s.session_id, s.title, s.state, s.stop_reason))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "c2".into(),
                    Some("Explore".into()),
                    SubagentState::Idle,
                    None
                ),
                (
                    "c3".into(),
                    None,
                    SubagentState::Idle,
                    Some("cancelled".into())
                ),
            ]
        );
    }

    /// The adapter sends a restored child's old idle state again after the load:
    /// its row stays until the child works again (#8560).
    #[tokio::test]
    async fn a_restored_child_shows_only_once_it_works_again() {
        for logged in [true, false] {
            let (ingress, shared, events) = harness();
            if logged {
                let mut children = shared.logged_subagents.lock().unwrap();
                children.insert("child".into());
            }
            shared
                .suppress_history_replay
                .store(true, Ordering::Relaxed);
            shared.aoe.set_loading_history(true);
            feed(&ingress, &shared, subagent_state("child", "idle")).await;
            shared.end_history_replay();
            for state in ["idle", "requires_action"] {
                feed(&ingress, &shared, subagent_state("child", state)).await;
            }
            shared.publish_replayed_subagents().await;
            shared.aoe.set_loading_history(false);
            feed(&ingress, &shared, subagent_state("child", "idle")).await;
            let states: Vec<_> = drain_all(shared, events)
                .await
                .into_iter()
                .filter_map(|event| match event {
                    Event::SubagentUpdated { subagent, .. } => Some(subagent.state),
                    _ => None,
                })
                .collect();
            assert_eq!(
                states,
                [SubagentState::RequiresAction, SubagentState::Idle],
                "logged: {logged}"
            );
        }
    }

    /// A failed load drops the children it replayed: none can block a reset or
    /// be expired into the new conversation's log.
    #[tokio::test]
    async fn a_failed_load_discards_its_replayed_children() {
        let (ingress, shared, events) = harness();
        shared
            .suppress_history_replay
            .store(true, Ordering::Relaxed);
        shared.aoe.set_loading_history(true);
        feed(
            &ingress,
            &shared,
            serde_json::to_value(announce("root", "running")).unwrap(),
        )
        .await;
        assert!(shared.has_active_subagent());
        shared.discard_replayed_subagents();
        shared.publish_replayed_subagents().await;
        assert!(!shared.has_active_subagent());
        assert!(drain_all(shared, events).await.is_empty());
    }

    /// A background launch's acknowledgement is not the child's answer: the
    /// card stays open, marked background, and completes with the child's
    /// last message once it ends. A cancelled child leaves it open (#5612).
    #[tokio::test]
    async fn background_launch_completes_with_the_childs_answer() {
        let notice = "Async agent launched successfully. (internal metadata) agentId: a1";
        let chunk = |id: &str, text: &str| {
            serde_json::json!({
                "sessionId": "child",
                "update": { "sessionUpdate": "agent_message_chunk", "messageId": id,
                            "content": { "type": "text", "text": text } },
            })
        };
        for (stop, want) in [
            ("end_turn", Some(("The answer is 42.", false))),
            ("error", Some(("Authentication required", true))),
            ("cancelled", None),
        ] {
            let (ingress, shared, events) = harness();
            for frame in [
                serde_json::to_value(announce("root", "running")).unwrap(),
                delegation("tool-1", "child", "dig"),
                to_parent("tool-1:reply", "child", notice),
                chunk("m1", "Let me look."),
                serde_json::json!({
                    "sessionId": "child",
                    "update": { "sessionUpdate": "tool_call", "toolCallId": "child-tool",
                                "title": "Read", "kind": "read", "status": "pending" },
                }),
                chunk("m2", "The answer"),
                chunk("m2", " is 42."),
                // An idle snapshot with no reason is not the outcome yet.
                serde_json::json!({
                    "sessionId": "root",
                    "update": { "sessionUpdate": "subagent_update", "sessionId": "child",
                                "state": { "state": "idle" } },
                }),
                serde_json::json!({
                    "sessionId": "root",
                    "update": { "sessionUpdate": "subagent_update", "sessionId": "child",
                                "state": { "state": "idle", "stopReason": stop,
                                           "error": { "code": -32000, "message": "Authentication required" } } },
                }),
            ] {
                feed(&ingress, &shared, frame).await;
            }
            let events = drain(shared, events).await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    Event::SubagentUpdated { subagent, .. } if subagent.background
                )),
                "{stop}: no background snapshot in {events:?}"
            );
            let completions: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    Event::ToolCallCompleted {
                        tool_call_id,
                        content,
                        is_error,
                        ..
                    } if tool_call_id == "tool-1" => Some((content.as_str(), *is_error)),
                    _ => None,
                })
                .collect();
            match want {
                Some(completion) => assert_eq!(completions, [completion], "{stop}"),
                None => assert!(completions.is_empty(), "{stop}: {completions:?}"),
            }
        }

        // Only the launch's own reply is an acknowledgement.
        let (ingress, shared, events) = harness();
        feed(
            &ingress,
            &shared,
            serde_json::to_value(announce("root", "running")).unwrap(),
        )
        .await;
        feed(&ingress, &shared, delegation("tool-1", "child", "dig")).await;
        feed(&ingress, &shared, to_parent("handback-1", "child", notice)).await;
        let events = drain(shared, events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ToolCallCompleted { content, .. } if content == notice
        )));
    }

    #[tokio::test]
    async fn a_first_background_run_from_unknown_completes_without_text() {
        let (ingress, shared, events) = harness();
        let mut cleared = subagent_state("child", "running");
        cleared["update"]["state"] = serde_json::Value::Null;
        let mut done = subagent_state("child", "idle");
        done["update"]["state"]["stopReason"] = "end_turn".into();
        for frame in [
            cleared,
            delegation("tool-1", "child", "dig"),
            to_parent(
                "tool-1:reply",
                "child",
                "Async agent launched successfully. agentId: a1",
            ),
            subagent_state("child", "running"),
            done,
        ] {
            feed(&ingress, &shared, frame).await;
        }
        assert!(drain(shared, events).await.iter().any(|event| matches!(
            event,
            Event::ToolCallCompleted { tool_call_id, content, subagent_report_id: Some(_), is_error: false, .. }
                if tool_call_id == "tool-1" && content.is_empty()
        )));
    }

    /// Only a live resume after idle starts a new report, even across a null state.
    #[tokio::test]
    async fn resumed_background_child_replaces_its_answer_only_for_live_updates() {
        let chunk = |text: &str| {
            serde_json::json!({
                "sessionId": "child",
                "update": { "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text } },
            })
        };
        let idle = |stop: Option<&str>| {
            let mut frame = subagent_state("child", "idle");
            if let Some(stop) = stop {
                frame["update"]["state"]["stopReason"] = stop.into();
            }
            frame
        };
        for (first_stop, first_error) in [
            (Some("end_turn"), Some(false)),
            (Some("error"), Some(true)),
            (Some("cancelled"), None),
            (None, None),
        ] {
            for (resume, second_stop, second_error, clear_idle) in [
                ("running", "end_turn", false, false),
                ("running", "end_turn", false, true),
                ("requires_action", "error", true, false),
                ("requires_action", "error", true, true),
            ] {
                for suppressed in [false, true] {
                    let (ingress, shared, events) = harness();
                    for frame in [
                        subagent_state("child", "running"),
                        delegation("tool-1", "child", "dig"),
                        to_parent(
                            "tool-1:reply",
                            "child",
                            "Async agent launched successfully. (internal metadata) agentId: a1",
                        ),
                        chunk("old answer"),
                        idle(first_stop),
                        idle(first_stop),
                    ] {
                        feed(&ingress, &shared, frame).await;
                    }
                    shared
                        .suppress_history_replay
                        .store(suppressed, Ordering::Relaxed);
                    let mut cleared = subagent_state("child", "idle");
                    cleared["update"]["state"] = serde_json::Value::Null;
                    if clear_idle {
                        feed(&ingress, &shared, cleared.clone()).await;
                    }
                    for frame in [
                        subagent_state("child", resume),
                        chunk("new "),
                        cleared,
                        subagent_state("child", "running"),
                        subagent_state("child", "requires_action"),
                        subagent_state("child", "running"),
                        chunk("answer"),
                        idle(Some(second_stop)),
                        idle(Some(second_stop)),
                    ] {
                        feed(&ingress, &shared, frame).await;
                    }
                    let events = drain(shared, events).await;
                    if !suppressed {
                        assert!(events.iter().any(|event| matches!(
                            event,
                            Event::SubagentUpdated { subagent, .. }
                                if subagent.state == SubagentState::Unknown && subagent.background
                        )));
                    }
                    let completions: Vec<_> = events
                        .iter()
                        .filter_map(|event| match event {
                            Event::ToolCallCompleted {
                                tool_call_id,
                                content,
                                is_error,
                                ..
                            } if tool_call_id == "tool-1" => Some((content.as_str(), *is_error)),
                            _ => None,
                        })
                        .collect();
                    let mut expected = Vec::new();
                    if let Some(is_error) = first_error {
                        expected.push(("old answer", is_error));
                    }
                    if !suppressed {
                        expected.push(("new answer", second_error));
                    }
                    assert_eq!(
                        completions, expected,
                        "{first_stop:?} -> {resume} -> {second_stop}, clear_idle={clear_idle}, suppressed={suppressed}"
                    );
                    let mut state = crate::acp::state::AcpState::default();
                    let mut report_ids = Vec::new();
                    for (seq, event) in events.into_iter().enumerate() {
                        if let Event::ToolCallCompleted {
                            subagent_report_id, ..
                        } = &event
                        {
                            report_ids
                                .push(subagent_report_id.clone().expect("background report id"));
                        }
                        state
                            .apply_scoped_event(seq as u64 + 1, &event, &EventMetadata::history())
                            .unwrap();
                    }
                    let restored = crate::acp::state::AcpState::from_checkpoint(
                        &state.to_checkpoint().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(restored.subagents[0].report_id.as_ref(), report_ids.last());
                    if report_ids.len() == 2 {
                        assert_ne!(report_ids[0], report_ids[1]);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn background_handback_replaces_the_report_once() {
        for before_idle in [true, false] {
            let (ingress, shared, events) = harness();
            let mut idle = subagent_state("child", "idle");
            idle["update"]["state"]["stopReason"] = "end_turn".into();
            for frame in [
                subagent_state("child", "running"),
                delegation("tool-1", "child", "dig"),
                to_parent(
                    "tool-1:reply",
                    "child",
                    "Async agent launched successfully. agentId: a1",
                ),
                to_parent("first-handback", "child", "first answer"),
                idle.clone(),
                subagent_state("child", "running"),
                serde_json::json!({
                    "sessionId": "child",
                    "update": { "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "buffered answer" } },
                }),
            ] {
                feed(&ingress, &shared, frame).await;
            }
            let handback = to_parent("second-handback", "child", "latest handback");
            for frame in if before_idle {
                [handback, idle.clone()]
            } else {
                [idle.clone(), handback]
            } {
                feed(&ingress, &shared, frame).await;
            }
            feed(&ingress, &shared, idle).await;
            let events = drain(shared, events).await;
            let completions: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Event::ToolCallCompleted {
                        content,
                        subagent_report_id,
                        ..
                    } => Some((content.as_str(), subagent_report_id)),
                    _ => None,
                })
                .collect();
            assert_eq!(completions.len(), if before_idle { 2 } else { 3 });
            let (content, report_id) = completions.last().unwrap();
            assert_eq!(*content, "latest handback");
            let last = events
                .iter()
                .rev()
                .find_map(|event| match event {
                    Event::SubagentUpdated { subagent, .. } => Some(subagent),
                    _ => None,
                })
                .unwrap();
            assert_eq!(&last.report_id, *report_id);
        }
    }

    #[tokio::test]
    async fn a_run_that_fails_after_its_hand_back_fails_the_card() {
        let (ingress, shared, events) = harness();
        let mut failed = subagent_state("child", "idle");
        failed["update"]["state"] = serde_json::json!({
            "state": "idle", "stopReason": "error",
            "error": { "code": -32000, "message": "boom" },
        });
        for frame in [
            subagent_state("child", "running"),
            delegation("tool-1", "child", "dig"),
            to_parent(
                "tool-1:reply",
                "child",
                "Async agent launched successfully. agentId: a1",
            ),
            to_parent("handback", "child", "partial answer"),
            failed.clone(),
            failed,
        ] {
            feed(&ingress, &shared, frame).await;
        }
        let completions: Vec<_> = drain(shared, events)
            .await
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolCallCompleted {
                    content,
                    is_error,
                    subagent_report_id,
                    ..
                } => Some((content, is_error, subagent_report_id)),
                _ => None,
            })
            .collect();
        let [(hand_back, false, Some(report_id)), (error, true, Some(error_id))] = &completions[..]
        else {
            panic!("expected a hand-back and a terminal error: {completions:?}");
        };
        assert_eq!(hand_back, "partial answer");
        assert_eq!(error, "boom");
        assert_eq!(report_id, error_id);
    }

    #[tokio::test]
    async fn a_resumed_run_without_text_leaves_the_report_unlinked() {
        let (ingress, shared, events) = harness();
        let mut done = subagent_state("child", "idle");
        done["update"]["state"]["stopReason"] = "end_turn".into();
        for frame in [
            subagent_state("child", "running"),
            delegation("tool-1", "child", "dig"),
            to_parent(
                "tool-1:reply",
                "child",
                "Async agent launched successfully. agentId: a1",
            ),
            to_parent("handback", "child", "first answer"),
            done.clone(),
            subagent_state("child", "running"),
            done,
        ] {
            feed(&ingress, &shared, frame).await;
        }
        let events = drain(shared, events).await;
        let completions = events
            .iter()
            .filter(|event| matches!(event, Event::ToolCallCompleted { .. }))
            .count();
        assert_eq!(completions, 1);
        let last = events.iter().rev().find_map(|event| match event {
            Event::SubagentUpdated { subagent, .. } => Some(subagent),
            _ => None,
        });
        assert_eq!(last.unwrap().report_id, None);
    }

    /// A foreground reply and a hand-back report both complete the card with
    /// the child's text; a stranger's message or one before the link does not.
    #[tokio::test]
    async fn child_message_to_the_parent_completes_the_card() {
        let (ingress, shared, events) = harness();
        feed(
            &ingress,
            &shared,
            serde_json::to_value(announce("root", "running")).unwrap(),
        )
        .await;
        feed(
            &ingress,
            &shared,
            to_parent("tool-1:reply", "child", "too early"),
        )
        .await;
        feed(&ingress, &shared, delegation("tool-1", "child", "go")).await;
        feed(
            &ingress,
            &shared,
            to_parent("tool-1:reply", "stranger", "forged"),
        )
        .await;
        feed(
            &ingress,
            &shared,
            to_parent("tool-1:reply", "child", "the answer"),
        )
        .await;
        feed(
            &ingress,
            &shared,
            to_parent("handback-9", "child", "the report"),
        )
        .await;
        // A foreground child's later run still needs its hand-back message;
        // its private prose and idle snapshot must not complete the card.
        for frame in [
            subagent_state("child", "idle"),
            subagent_state("child", "running"),
            serde_json::json!({
                "sessionId": "child",
                "update": { "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "private answer" } },
            }),
            serde_json::json!({
                "sessionId": "root",
                "update": { "sessionUpdate": "subagent_update", "sessionId": "child",
                            "state": { "state": "idle", "stopReason": "end_turn" } },
            }),
        ] {
            feed(&ingress, &shared, frame).await;
        }

        let events = drain(shared, events).await;
        let completions: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::ToolCallCompleted {
                    tool_call_id,
                    content,
                    output,
                    is_error,
                    ..
                } => Some((
                    tool_call_id.as_str(),
                    content.as_str(),
                    output.len(),
                    *is_error,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            completions,
            [
                ("tool-1", "the answer", 1, false),
                ("tool-1", "the report", 1, false)
            ]
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::ToolCallStarted { .. }))
                .count(),
            1
        );
    }

    fn subagent_state(child: &str, state: &str) -> serde_json::Value {
        serde_json::json!({
            "sessionId": "root",
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": child,
                "state": { "state": state },
            },
        })
    }

    /// Admits `value` and applies it to the routes as delivered, publishing
    /// nothing: fills the cap without overflowing the event channel.
    async fn route_only(ingress: &SessionIngress, value: serde_json::Value) {
        let (update, wire_bytes) =
            crate::acp::acp_client::session_identity::SessionIngressNotification::decode_update(
                value, false,
            )
            .unwrap();
        let admitted = ingress
            .notification(ingress.capture_notification(update, false), wire_bytes)
            .await
            .unwrap();
        if let Some((admitted, _guard)) = admitted {
            if let SessionUpdate::SubagentUpdate(update) = &admitted.notification.update {
                ingress.mark_delivered(&admitted.notification.session_id, update);
            }
        }
    }

    async fn feed(ingress: &SessionIngress, shared: &Shared, value: serde_json::Value) {
        let (update, wire_bytes) =
            crate::acp::acp_client::session_identity::SessionIngressNotification::decode_update(
                value, false,
            )
            .unwrap();
        let update = ingress.capture_notification(update, false);
        let admitted = ingress.notification(update, wire_bytes).await.unwrap();
        if let Some((notification, _guard)) = admitted {
            shared.handle_notification(notification, true).await;
        }
    }

    /// A child silent past the floor stops holding the turn even while a
    /// sibling keeps sending traffic, and is published cancelled exactly once.
    #[tokio::test]
    async fn a_silent_child_stops_holding_the_turn_whatever_its_siblings_send() {
        let (_ingress, shared, events) = harness();
        let floor = OFF_PROTOCOL_WORK_GRACE_FLOOR.as_millis() as i64;
        let now = now_ms();
        let child = |id: &str, state| SubagentRecord {
            session_id: id.into(),
            parent_session_id: "root".into(),
            provenance: None,
            parent_tool_call_id: None,
            title: None,
            description: None,
            state,
            stop_reason: None,
            error: None,
            cancel_capable: true,
            model: None,
            background: false,
            report_id: None,
            runs: 0,
        };
        for (id, state, seen) in [
            ("stale", SubagentState::Running, now - floor - 1),
            ("sibling", SubagentState::Idle, now),
        ] {
            shared.subagents.lock().unwrap().insert(
                id.into(),
                LiveSubagent {
                    record: child(id, state),
                    idle_before_unknown: false,
                },
            );
            shared.subagent_seen.lock().unwrap().insert(
                id.into(),
                ChildActivity {
                    last: seen,
                    prompt: Some((1, seen)),
                },
            );
        }
        assert!(!shared.subagent_working(now));
        let running = SessionId::new("stale");
        shared.record_child_activity(&running, None);
        assert!(shared.subagent_working(now));
        assert!(
            !shared.subagent_working_for(now, Some(1)),
            "idle traffic does not refresh the prompt"
        );
        shared.record_child_activity(&running, Some(1));
        assert!(shared.subagent_working_for(now, Some(1)));
        assert!(
            !shared.subagent_working_for(now, Some(2)),
            "earlier prompt cannot hold the next open"
        );

        shared.expire_silent_subagents(now).await;
        assert!(shared.subagent_working(now), "a heard child is not expired");
        let later = now_ms() + floor;
        shared.expire_silent_subagents(later).await;
        shared.expire_silent_subagents(later).await;
        let published: Vec<_> = drain(shared, events)
            .await
            .into_iter()
            .filter_map(|event| match event {
                Event::SubagentUpdated { subagent, .. } => {
                    Some((subagent.session_id, subagent.state, subagent.stop_reason))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            published,
            [(
                "stale".to_string(),
                SubagentState::Idle,
                Some("cancelled".to_string())
            )]
        );
    }

    /// A child's tool calls nest under the Agent card that spawned it, while
    /// its messages and lifecycle never reach the root session's transcript.
    /// Accepted child traffic keeps the parent's turn live for whichever
    /// watchdog owns it (#5611).
    #[tokio::test]
    async fn child_traffic_nests_tool_calls_and_keeps_the_parent_turn_live() {
        for in_flight in [false, true] {
            let ingress = Arc::new(SessionIngress::new(Some("root".to_string().into())));
            let (event_tx, events) = mpsc::channel(16);
            let (lifecycle_tx, mut lifecycle) = mpsc::channel(16);
            let shared = Shared::new(
                event_tx.into(),
                "test".into(),
                &CLAUDE,
                lifecycle_tx,
                Arc::new(SessionState::default()),
                Arc::new(AtomicBool::new(in_flight)),
                None,
                ingress.clone(),
                None,
                Arc::default(),
                None,
                Arc::default(),
            );
            shared.prompt_epoch.store(1, Ordering::Relaxed);
            feed(
                &ingress,
                &shared,
                serde_json::to_value(announce("root", "running")).unwrap(),
            )
            .await;
            feed(
                &ingress,
                &shared,
                delegation("tool-1", "child", "look around"),
            )
            .await;
            feed(
                &ingress,
                &shared,
                serde_json::json!({
                    "sessionId": "child",
                    "update": { "sessionUpdate": "tool_call", "toolCallId": "child-tool",
                                "title": "Read", "kind": "read", "status": "pending" },
                }),
            )
            .await;
            feed(
                &ingress,
                &shared,
                serde_json::json!({
                    "sessionId": "child",
                    "update": { "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "child prose" } },
                }),
            )
            .await;
            feed(
                &ingress,
                &shared,
                serde_json::json!({
                    "sessionId": "child",
                    "update": { "sessionUpdate": "session_message_chunk", "messageId": "m1",
                                "content": { "type": "text", "text": "to a sibling" } },
                }),
            )
            .await;
            feed(
                &ingress,
                &shared,
                serde_json::json!({
                    "sessionId": "stranger",
                    "update": { "sessionUpdate": "tool_call", "toolCallId": "x",
                                "title": "Read", "kind": "read", "status": "pending" },
                }),
            )
            .await;
            feed(
                &ingress,
                &shared,
                serde_json::to_value(announce("child", "idle")).unwrap(),
            )
            .await;
            let fed = now_ms();
            if in_flight {
                // The stranger and self-announcement produce no activity.
                for _ in 0..5 {
                    let envelope = lifecycle.try_recv().expect("child activity signal");
                    assert_eq!(envelope.epoch, 1);
                    assert!(matches!(envelope.signal, LifecycleSignal::SubagentActivity));
                }
            } else {
                let active = shared.subagent_working(fed);
                assert!(active);
                let between = &shared.between_prompt;
                assert_eq!(between.take_idle_fire(fed + 120_000, false, active), None);
                let floor = OFF_PROTOCOL_WORK_GRACE_FLOOR.as_millis() as i64;
                assert_eq!(
                    between.take_idle_fire(fed + floor, false, active),
                    Some(false)
                );
            }
            let mut events = drain_all(shared, events).await.into_iter();

            if !in_flight {
                assert!(matches!(events.next(), Some(Event::TurnStarted { .. })));
            }
            let Some(Event::SubagentUpdated { subagent, .. }) = events.next() else {
                panic!("expected the announcement first");
            };
            assert_eq!(subagent.session_id, "child");
            assert_eq!(subagent.parent_session_id, "root");
            assert_eq!(subagent.parent_tool_call_id, None);
            assert_eq!(subagent.title.as_deref(), Some("Explore"));
            assert_eq!(subagent.state, SubagentState::Running);
            assert!(subagent.cancel_capable);

            let Some(Event::ToolCallStarted { tool_call: card }) = events.next() else {
                panic!("expected the delegation card");
            };
            assert_eq!(card.id, "tool-1");
            let Some(Event::SubagentUpdated { subagent, .. }) = events.next() else {
                panic!("expected the linked snapshot");
            };
            assert_eq!(subagent.parent_tool_call_id.as_deref(), Some("tool-1"));

            let Some(Event::ToolCallStarted { tool_call }) = events.next() else {
                panic!("expected the child's tool call");
            };
            assert_eq!(tool_call.id, "child-tool");
            assert_eq!(tool_call.parent_tool_call_id.as_deref(), Some("tool-1"));

            // The child's own announcement of itself is rejected (self-parenting),
            // so nothing else was published: no message, no stranger, no signal.
            assert!(events.next().is_none());
            assert!(lifecycle.try_recv().is_err());
        }
    }
}
