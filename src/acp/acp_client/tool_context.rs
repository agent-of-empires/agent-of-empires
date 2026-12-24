//! The bounded per-tool-call context cache that fills in permission requests
//! whose raw input arrived empty.

use super::tool_output::full_prompt;
use crate::acp::acp_client::update_events::is_wake_tool_title;
use crate::acp::aoe_meta;
use crate::acp::state::Event;
use agent_client_protocol::v1::schema::{SessionUpdate, ToolCallStatus};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tracing::warn;

pub(super) type ToolContextCache = Arc<std::sync::Mutex<ToolCallContextCache>>;

pub(super) const TOOL_CONTEXT_CACHE_LIMIT: usize = 256;

#[derive(Debug, Default)]
pub(super) struct ToolCallContextCache {
    raw_inputs: HashMap<String, serde_json::Value>,
    insertion_order: VecDeque<String>,
    /// Wake tools only: their later updates may omit the title.
    wake_titles: BoundedTitles,
    /// Calls with a declared card header, whose input may arrive on an untitled update.
    presented_titles: BoundedTitles,
    /// Calls with a start event and no completion yet. Never evicted: a live
    /// call must keep its marker, so completion and denial remove it.
    started: HashSet<String>,
    /// Calls this connection saw complete (ids only). A later `tool_call` for one is a
    /// reuse or, when a tailer re-emits it, an enrichment.
    completed: BoundedTitles,
}

/// Call titles with the same oldest-first eviction as the raw inputs, so a call that
/// never completes cannot grow the map.
#[derive(Debug, Default)]
struct BoundedTitles {
    titles: HashMap<String, String>,
    insertion_order: VecDeque<String>,
}

impl BoundedTitles {
    fn insert(&mut self, id: String, title: String) {
        if self.titles.insert(id.clone(), title).is_none() {
            self.insertion_order.push_back(id);
        }
        while self.titles.len() > TOOL_CONTEXT_CACHE_LIMIT {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.titles.remove(&oldest);
        }
    }

    fn get(&self, id: &str) -> Option<String> {
        self.titles.get(id).cloned()
    }

    fn contains(&self, id: &str) -> bool {
        self.titles.contains_key(id)
    }

    fn remove(&mut self, id: &str) {
        if self.titles.remove(id).is_some() {
            self.insertion_order.retain(|i| i != id);
        }
    }
}

impl ToolCallContextCache {
    fn record(&mut self, tool_call_id: String, raw_input: serde_json::Value) {
        if raw_input_has_no_user_context(&raw_input) {
            return;
        }
        if !self.raw_inputs.contains_key(&tool_call_id) {
            self.insertion_order.push_back(tool_call_id.clone());
        }
        self.raw_inputs.insert(tool_call_id, raw_input);
        self.enforce_limit();
    }

    fn record_started(&mut self, tool_call_id: String) {
        self.completed.remove(&tool_call_id);
        if self.started.insert(tool_call_id) && self.started.len() == TOOL_CONTEXT_CACHE_LIMIT + 1 {
            warn!(
                limit = TOOL_CONTEXT_CACHE_LIMIT,
                "many tool calls are in flight"
            );
        }
    }

    pub(super) fn is_started(&self, tool_call_id: &str) -> bool {
        self.started.contains(tool_call_id)
    }

    pub(super) fn get(&self, tool_call_id: &str) -> Option<serde_json::Value> {
        self.raw_inputs.get(tool_call_id).cloned()
    }

    pub(super) fn remove(&mut self, tool_call_id: &str) {
        self.started.remove(tool_call_id);
        self.raw_inputs.remove(tool_call_id);
        self.insertion_order.retain(|id| id != tool_call_id);
    }

    fn enforce_limit(&mut self) {
        while self.raw_inputs.len() > TOOL_CONTEXT_CACHE_LIMIT {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.raw_inputs.remove(&oldest);
        }
    }
}

pub(super) fn permission_raw_input_with_context(
    permission_raw: Option<&serde_json::Value>,
    cached_raw: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let cached_raw =
        cached_raw.and_then(|cached| (!raw_input_has_no_user_context(cached)).then_some(cached));
    match (permission_raw, cached_raw) {
        (Some(permission), Some(cached)) => Some(merge_permission_raw_input(permission, cached)),
        (Some(permission), None) if permission.is_null() => None,
        (Some(permission), None) => Some(permission.clone()),
        (None, Some(cached)) => Some(cached.clone()),
        (None, None) => None,
    }
}

pub(super) fn merge_permission_raw_input(
    permission_raw: &serde_json::Value,
    cached_raw: &serde_json::Value,
) -> serde_json::Value {
    if let (serde_json::Value::Object(permission), serde_json::Value::Object(cached)) =
        (permission_raw, cached_raw)
    {
        let mut merged = cached.clone();
        for (key, value) in permission {
            merged.insert(key.clone(), value.clone());
        }
        return serde_json::Value::Object(merged);
    }

    if raw_input_has_no_user_context(permission_raw) {
        cached_raw.clone()
    } else {
        permission_raw.clone()
    }
}

pub(super) fn raw_input_has_no_user_context(raw_input: &serde_json::Value) -> bool {
    match raw_input {
        serde_json::Value::Null => true,
        serde_json::Value::Object(map) => map.keys().all(|key| key.starts_with("_aoe_")),
        _ => false,
    }
}

/// The `command` a Bash call was launched with, capped to a readable length.
pub(super) fn shell_command(cache: &ToolContextCache, tool_call_id: &str) -> Option<String> {
    const MAX_COMMAND_BYTES: usize = 16 * 1024;
    let raw = cache
        .lock()
        .expect("tool context cache mutex poisoned")
        .get(tool_call_id)?;
    let command = raw.get("command")?.as_str()?;
    let end = (0..=MAX_COMMAND_BYTES.min(command.len()))
        .rev()
        .find(|&i| command.is_char_boundary(i))?;
    let mut capped = command[..end].to_string();
    if end < command.len() {
        capped.push('…');
    }
    Some(capped)
}

pub(super) fn update_tool_context_cache(
    cache: &ToolContextCache,
    event: &mut Event,
    source_update: &SessionUpdate,
) {
    match event {
        Event::ToolCallStarted { tool_call } => {
            cache
                .lock()
                .expect("tool context cache mutex poisoned")
                .record_started(tool_call.id.clone());
            if let Some(raw_input) = raw_input_for_tool_event(source_update, &tool_call.id) {
                cache
                    .lock()
                    .expect("tool context cache mutex poisoned")
                    .record(tool_call.id.clone(), raw_input);
            }
        }
        Event::ToolCallUpdated {
            tool_call_id,
            prompt,
            ..
        } => {
            if let Some(raw_input) = raw_input_for_tool_event(source_update, tool_call_id) {
                let mut cache = cache.lock().expect("tool context cache mutex poisoned");
                // The log already holds this prompt from an earlier frame.
                if prompt.is_some()
                    && cache.get(tool_call_id).as_ref().and_then(full_prompt) == *prompt
                {
                    *prompt = None;
                }
                cache.record(tool_call_id.clone(), raw_input);
            }
        }
        Event::ToolCallCompleted { tool_call_id, .. } => {
            let mut cache = cache.lock().expect("tool context cache mutex poisoned");
            cache.remove(tool_call_id);
            cache.completed.insert(tool_call_id.clone(), String::new());
        }
        _ => {}
    }
}

/// A tailer's `tool_call` for a call this connection already saw complete, whatever its
/// status, as on a replay or a late proxy re-emit.
pub(super) fn is_reemit_of_completed_call(
    cache: &ToolContextCache,
    source_update: &SessionUpdate,
) -> bool {
    let SessionUpdate::ToolCall(tc) = source_update else {
        return false;
    };
    aoe_meta::envelope_of(&tc.meta).is_some_and(|e| e.after_adapter_sequence.is_some())
        && cache
            .lock()
            .expect("tool context cache mutex poisoned")
            .completed
            .contains(tc.tool_call_id.0.as_ref())
}

/// Folds such a re-emit into its card as an enrichment. Starting and completing it
/// again would reopen the call.
pub(super) fn fold_reemit_of_completed_call(
    cache: &ToolContextCache,
    source_update: &SessionUpdate,
    events: &mut Vec<Event>,
) {
    if !is_reemit_of_completed_call(cache, source_update) {
        return;
    }
    let SessionUpdate::ToolCall(tc) = source_update else {
        return;
    };
    let id = tc.tool_call_id.0.as_ref();
    events.retain(
        |e| !matches!(e, Event::ToolCallCompleted { tool_call_id, .. } if tool_call_id == id),
    );
    for event in events.iter_mut() {
        if let Event::ToolCallStarted { tool_call: call } = event {
            if call.id != id {
                continue;
            }
            let call = call.clone();
            *event = Event::ToolCallUpdated {
                tool_call_id: call.id,
                title: Some(call.name).filter(|n| !n.is_empty()),
                args_preview: Some(call.args_preview).filter(|a| !a.is_empty()),
                prompt: call.prompt,
                started_at: None,
                diffs: Some(call.diffs).filter(|d| !d.is_empty()),
                parent_tool_call_id: call.parent_tool_call_id,
                tool_presentation: call.tool_presentation,
                output_redacted: call.output_redacted,
            };
        }
    }
}

/// The title of the call an untitled update belongs to, when `presentations` declares a
/// card header for it.
pub(super) fn restore_presented_title(
    cache: &ToolContextCache,
    presentations: &crate::acp::agent_profiles::ToolPresentations,
    update: &SessionUpdate,
) -> Option<String> {
    let mut cache = cache.lock().expect("tool context cache mutex poisoned");
    match update {
        SessionUpdate::ToolCall(tc) if presentations.contains_key(&tc.title) => {
            cache
                .presented_titles
                .insert(tc.tool_call_id.0.to_string(), tc.title.clone());
            None
        }
        SessionUpdate::ToolCallUpdate(u) => {
            let id = u.tool_call_id.0.as_ref();
            let restored = match &u.fields.title {
                None => cache.presented_titles.get(id),
                Some(title) if presentations.contains_key(title) => {
                    cache.presented_titles.insert(id.to_string(), title.clone());
                    None
                }
                Some(_) => {
                    cache.presented_titles.remove(id);
                    None
                }
            };
            if matches!(
                u.fields.status,
                Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
            ) {
                cache.presented_titles.remove(id);
            }
            restored
        }
        _ => None,
    }
}

/// The header an untitled update's input fills in for a call whose title declared one.
/// An update without input yields none, so it cannot erase a header already built.
pub(super) fn restore_presentation(
    cache: &ToolContextCache,
    presentations: &crate::acp::agent_profiles::ToolPresentations,
    update: &SessionUpdate,
) -> Option<crate::acp::state::ToolPresentation> {
    let title = restore_presented_title(cache, presentations, update)?;
    let SessionUpdate::ToolCallUpdate(u) = update else {
        return None;
    };
    let input = u.fields.raw_input.as_ref()?;
    crate::acp::agent_profiles::tool_presentation(presentations, &title, Some(input))
}

/// Gives each header-less update event the restored header.
pub(super) fn apply_restored_presentation(
    events: &mut [Event],
    presentation: Option<crate::acp::state::ToolPresentation>,
) {
    let Some(presentation) = presentation else {
        return;
    };
    for event in events {
        if let Event::ToolCallUpdated {
            tool_presentation: slot @ None,
            ..
        } = event
        {
            *slot = Some(presentation.clone());
        }
    }
}

/// claude-agent-acp can send a `Monitor` call's args in `ToolCallUpdate`s
/// whose title is unset, so the name the wake-tool synthesis keys on is
/// remembered from the initial `ToolCall`. Returns it for an untitled update.
pub(super) fn restore_wake_tool_title(
    cache: &ToolContextCache,
    update: &SessionUpdate,
) -> Option<String> {
    let mut cache = cache.lock().expect("tool context cache mutex poisoned");
    match update {
        SessionUpdate::ToolCall(tc) if is_wake_tool_title(&tc.title) => {
            cache
                .wake_titles
                .insert(tc.tool_call_id.0.to_string(), tc.title.clone());
            None
        }
        SessionUpdate::ToolCallUpdate(u) => {
            let id = u.tool_call_id.0.to_string();
            let restored = u
                .fields
                .title
                .is_none()
                .then(|| cache.wake_titles.get(&id))
                .flatten();
            if matches!(
                u.fields.status,
                Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
            ) {
                cache.wake_titles.remove(&id);
            }
            restored
        }
        _ => None,
    }
}

pub(super) fn raw_input_for_tool_event(
    source_update: &SessionUpdate,
    tool_call_id: &str,
) -> Option<serde_json::Value> {
    match source_update {
        SessionUpdate::ToolCall(tool_call)
            if tool_call.tool_call_id.0.to_string() == tool_call_id =>
        {
            tool_call.raw_input.clone()
        }
        SessionUpdate::ToolCallUpdate(update)
            if update.tool_call_id.0.to_string() == tool_call_id =>
        {
            update.fields.raw_input.clone()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn started_markers_outlive_the_cache_limit() {
        let mut cache = ToolCallContextCache::default();
        for i in 0..=TOOL_CONTEXT_CACHE_LIMIT {
            cache.record_started(format!("t{i}"));
        }
        assert!(cache.is_started("t0"));
        cache.remove("t0");
        assert!(!cache.is_started("t0"));
    }

    #[test]
    fn a_tailers_repeat_of_a_completed_call_enriches_it_without_reopening() {
        use crate::acp::acp_client::update_events::map_update_to_events;
        use crate::acp::agent_profiles::CLAUDE;
        use crate::acp::aoe_meta::Handled;
        use crate::acp::state::AcpState;
        use crate::acp::transcript::{TranscriptModel, TranscriptRowKind};

        let frame = |status: &str, aoe: serde_json::Value| -> SessionUpdate {
            serde_json::from_value(json!({
                "sessionUpdate": "tool_call", "toolCallId": "t", "title": "advisor",
                "status": status, "_meta": { "aoe": aoe },
            }))
            .unwrap()
        };
        let anchored =
            json!({ "v": 5, "key": "k", "after_adapter_sequence": 1, "output_redacted": true });
        let map = |update: &SessionUpdate| {
            map_update_to_events(
                update.clone(),
                &CLAUDE,
                Handled::default(),
                &CLAUDE.execution.tool_presentations,
            )
        };
        // A re-emit keeps the adapter frame's status, so a late live start must fold too.
        for status in ["pending", "in_progress", "completed"] {
            let (adapter, reemit) = (
                frame("completed", json!({})),
                frame(status, anchored.clone()),
            );
            let cache = ToolContextCache::default();
            let (mut transcript, mut state, mut seq) =
                (TranscriptModel::new(), AcpState::default(), 0);
            for update in [&adapter, &reemit] {
                let mut events = map(update);
                fold_reemit_of_completed_call(&cache, update, &mut events);
                for mut event in events {
                    update_tool_context_cache(&cache, &mut event, update);
                    seq += 1;
                    transcript.apply_event(seq, &event);
                    state.apply_event(seq, event).unwrap();
                }
            }
            let rows = transcript.rows();
            let kinds = |kind| rows.iter().filter(|r| r.kind == kind).count();
            assert_eq!(kinds(TranscriptRowKind::ToolStart), 1, "{status}");
            assert_eq!(kinds(TranscriptRowKind::ToolComplete), 1, "{status}");
            assert_eq!(rows[0].tool.as_ref().unwrap().output_redacted, Some(true));
            assert!(state.in_flight_tool.is_none(), "{status}");
            assert!(is_reemit_of_completed_call(&cache, &reemit));
        }

        // After a reconnect nothing is known complete, so the same frame is a reused id.
        let reemit = frame("completed", anchored);
        let mut events = map(&reemit);
        fold_reemit_of_completed_call(&ToolContextCache::default(), &reemit, &mut events);
        assert!(matches!(
            events.as_slice(),
            [
                Event::ToolCallStarted { .. },
                Event::ToolCallCompleted { .. }
            ]
        ));
    }

    #[test]
    fn tool_context_cases() {
        let cached = json!({ "command": "mkdir -p /tmp/opencode", "workdir": "/tmp" });
        // (request, cached, expected)
        let cases = [
            // An empty request falls back to the cached context.
            (None, Some(cached.clone()), Some(cached.clone())),
            // The request wins shared keys; cached fills the rest.
            (
                Some(json!({ "filepath": "/tmp/opencode", "command": "permission command" })),
                Some(cached.clone()),
                Some(json!({
                    "filepath": "/tmp/opencode",
                    "command": "permission command",
                    "workdir": "/tmp",
                })),
            ),
            // Bookkeeping-only requests keep their aoe metadata.
            (
                Some(json!({ "_aoe_title": "external_directory" })),
                Some(cached.clone()),
                Some(json!({
                    "_aoe_title": "external_directory",
                    "command": "mkdir -p /tmp/opencode",
                    "workdir": "/tmp",
                })),
            ),
            // A non-empty non-object request is left as is.
            (
                Some(json!(["already", "specific"])),
                Some(cached.clone()),
                Some(json!(["already", "specific"])),
            ),
            (None, Some(json!({})), None),
        ];
        for (request, cached, expected) in cases {
            assert_eq!(
                permission_raw_input_with_context(request.as_ref(), cached.as_ref()),
                expected,
                "{request:?}"
            );
        }

        {
            let mut cache = ToolCallContextCache::default();
            cache.record("empty".to_string(), json!({}));
            assert!(cache.get("empty").is_none());

            cache.record("tc-1".to_string(), json!({ "command": "ls" }));
            assert!(cache.get("tc-1").is_some());
            cache.remove("tc-1");
            assert!(cache.get("tc-1").is_none());
            assert!(!cache.insertion_order.iter().any(|id| id == "tc-1"));

            for idx in 0..=TOOL_CONTEXT_CACHE_LIMIT {
                cache.record(format!("tc-{idx}"), json!({ "idx": idx }));
            }
            assert_eq!(cache.raw_inputs.len(), TOOL_CONTEXT_CACHE_LIMIT);
            assert!(cache.get("tc-0").is_none());
            assert!(cache
                .get(&format!("tc-{TOOL_CONTEXT_CACHE_LIMIT}"))
                .is_some());
        }
    }
}
