//! The bounded per-tool-call context cache that fills in permission requests
//! whose raw input arrived empty.

use super::tool_output::{clean_tool_name, full_prompt};
use crate::acp::acp_client::update_events::is_wake_tool_title;
use crate::acp::state::Event;
use agent_client_protocol::v1::schema::{SessionUpdate, ToolCallStatus};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tracing::warn;

pub(super) type ToolContextCache = Arc<std::sync::Mutex<ToolCallContextCache>>;

pub(super) const TOOL_CONTEXT_CACHE_LIMIT: usize = 256;

#[derive(Debug, Default)]
pub(super) struct ToolCallContextCache {
    raw_inputs: BoundedValues<serde_json::Value>,
    /// Wake tools only: their later updates may omit the title.
    wake_titles: BoundedValues<String>,
    presented_titles: BoundedValues<String>,
    presented_names: BoundedValues<String>,
    /// Merged display input only. Never read for another approval or a shell command.
    permission_inputs: BoundedValues<serde_json::Value>,
    /// Calls with a start event and no completion yet. Never evicted: a live
    /// call must keep its marker, so completion and denial remove it.
    started: HashSet<String>,
}

/// Per-call context with oldest-first eviction for calls that never complete.
#[derive(Debug, Default)]
struct BoundedValues<T> {
    values: HashMap<String, T>,
    insertion_order: VecDeque<String>,
}

impl<T> BoundedValues<T> {
    fn insert(&mut self, id: String, value: T) -> bool {
        if self.values.insert(id.clone(), value).is_some() {
            return false;
        }
        self.insertion_order.push_back(id);
        while self.values.len() > TOOL_CONTEXT_CACHE_LIMIT {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.values.remove(&oldest);
        }
        true
    }

    fn get(&self, id: &str) -> Option<&T> {
        self.values.get(id)
    }

    fn remove(&mut self, id: &str) {
        if self.values.remove(id).is_some() {
            self.insertion_order.retain(|i| i != id);
        }
    }
}

impl ToolCallContextCache {
    fn record(&mut self, tool_call_id: String, raw_input: serde_json::Value) {
        if raw_input_has_no_user_context(&raw_input) {
            return;
        }
        self.permission_inputs.remove(&tool_call_id);
        self.raw_inputs.insert(tool_call_id, raw_input);
    }

    pub(super) fn record_permission_input(&mut self, id: &str, input: &serde_json::Value) {
        if raw_input_has_no_user_context(input) {
            return;
        }
        let cached = self.permission_inputs.get(id).or_else(|| self.get(id));
        let merged = cached.map_or_else(
            || input.clone(),
            |raw| merge_permission_raw_input(input, raw),
        );
        self.permission_inputs.insert(id.to_owned(), merged);
    }

    fn record_started(&mut self, tool_call_id: String) {
        if self.started.insert(tool_call_id) && self.started.len() == TOOL_CONTEXT_CACHE_LIMIT + 1 {
            warn!(
                limit = TOOL_CONTEXT_CACHE_LIMIT,
                "many tool calls are in flight"
            );
        }
    }

    /// Returns true on the first name admitted by the pinned table for this call.
    pub(super) fn record_presentation_keys(
        &mut self,
        presentations: &crate::acp::agent_profiles::ToolPresentations,
        id: &str,
        title: Option<&str>,
        name: Option<&str>,
    ) -> bool {
        if let Some(title) = title {
            if presentations.by_title.contains_key(title) {
                self.presented_titles
                    .insert(id.to_string(), title.to_string());
            } else {
                self.presented_titles.remove(id);
            }
        }
        if let Some(name) = name {
            if presentations.by_name(name).is_some() {
                return self
                    .presented_names
                    .insert(id.to_string(), name.to_string());
            }
            self.presented_names.remove(id);
        }
        false
    }

    /// The call's last title, when a card header is declared for it.
    pub(super) fn presented_title(&self, tool_call_id: &str) -> Option<String> {
        self.presented_titles.get(tool_call_id).cloned()
    }

    /// The call's last tool name, when a card header is declared for it.
    pub(super) fn presented_name(&self, tool_call_id: &str) -> Option<String> {
        self.presented_names.get(tool_call_id).cloned()
    }

    pub(super) fn is_started(&self, tool_call_id: &str) -> bool {
        self.started.contains(tool_call_id)
    }

    pub(super) fn get(&self, tool_call_id: &str) -> Option<&serde_json::Value> {
        self.raw_inputs.get(tool_call_id)
    }

    pub(super) fn remove(&mut self, tool_call_id: &str) {
        self.started.remove(tool_call_id);
        self.wake_titles.remove(tool_call_id);
        self.presented_titles.remove(tool_call_id);
        self.presented_names.remove(tool_call_id);
        self.permission_inputs.remove(tool_call_id);
        self.raw_inputs.remove(tool_call_id);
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

pub(super) struct ToolContextInput {
    id: String,
    raw_input: serde_json::Value,
}
/// The `command` a Bash call was launched with, capped to a readable length.
pub(super) fn shell_command(cache: &ToolContextCache, tool_call_id: &str) -> Option<String> {
    const MAX_COMMAND_BYTES: usize = 16 * 1024;
    let cache = cache.lock().expect("tool context cache mutex poisoned");
    let command = cache.get(tool_call_id)?.get("command")?.as_str()?;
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
    source_input: &mut Option<ToolContextInput>,
) {
    let (id, prompt, started) = match event {
        Event::ToolCallStarted { tool_call } => (tool_call.id.as_str(), None, true),
        Event::ToolCallUpdated {
            tool_call_id,
            prompt,
            ..
        } => (tool_call_id.as_str(), Some(prompt), false),
        Event::ToolCallCompleted { tool_call_id, .. } => {
            cache
                .lock()
                .expect("tool context cache mutex poisoned")
                .remove(tool_call_id);
            return;
        }
        _ => return,
    };
    let matches_input = source_input.as_ref().is_some_and(|input| input.id == id);
    if !started && !matches_input {
        return;
    }
    let mut cache = cache.lock().expect("tool context cache mutex poisoned");
    if started {
        cache.record_started(id.to_owned());
    }
    if matches_input {
        let input = source_input.take().expect("matching tool input");
        if let Some(prompt) = prompt {
            if prompt.is_some() && cache.raw_inputs.get(id).and_then(full_prompt) == *prompt {
                *prompt = None;
            }
        }
        cache.record(input.id, input.raw_input);
    }
}

/// Join split header keys and arguments without replaying cached input as a new tool event.
pub(super) fn restore_presentation(
    cache: &ToolContextCache,
    presentations: &crate::acp::agent_profiles::ToolPresentations,
    update: &SessionUpdate,
) -> Option<crate::acp::state::ToolPresentation> {
    let mut cache = cache.lock().expect("tool context cache mutex poisoned");
    match update {
        SessionUpdate::ToolCall(tc) => {
            cache.record_presentation_keys(
                presentations,
                &tc.tool_call_id.0,
                Some(&tc.title),
                clean_tool_name(tc.name.as_deref()).as_deref(),
            );
            None
        }
        SessionUpdate::ToolCallUpdate(u) => {
            let id = u.tool_call_id.0.as_ref();
            let title = u.fields.title.as_deref();
            let name = clean_tool_name(u.fields.name.as_deref());
            let first_name =
                cache.record_presentation_keys(presentations, id, title, name.as_deref());
            let raw = u.fields.raw_input.as_ref().filter(|v| !v.is_null());
            let meaningful = raw.filter(|v| !raw_input_has_no_user_context(v));
            // The mapper already handles a declared title and meaningful input together.
            let key = match (raw, title) {
                (None, _) if !first_name => None,
                (_, Some(t)) if meaningful.is_some() && presentations.by_title.contains_key(t) => {
                    None
                }
                _ => cache
                    .presented_titles
                    .get(id)
                    .or_else(|| cache.presented_names.get(id)),
            };
            let restored = key.and_then(|key| {
                let input = meaningful
                    .or_else(|| cache.permission_inputs.get(id))
                    .or_else(|| cache.get(id))
                    .or(raw);
                crate::acp::agent_profiles::tool_presentation(presentations, key, None, input)
            });
            if matches!(
                u.fields.status,
                Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
            ) {
                cache.presented_titles.remove(id);
                cache.presented_names.remove(id);
            }
            restored
        }
        _ => None,
    }
}

/// Restored arguments can improve a synthesized fallback, never an authored header.
pub(super) fn apply_restored_presentation(
    events: &mut [Event],
    presentation: Option<crate::acp::state::ToolPresentation>,
) {
    let Some(presentation) = presentation else {
        return;
    };
    for event in events {
        if let Event::ToolCallUpdated {
            tool_presentation, ..
        } = event
        {
            if tool_presentation.as_ref().is_none_or(|p| p.synthesized) {
                *tool_presentation = Some(presentation.clone());
            }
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
                .then(|| cache.wake_titles.get(&id).cloned())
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

pub(super) fn capture_tool_context_input(update: &SessionUpdate) -> Option<ToolContextInput> {
    let (id, raw_input) = match update {
        SessionUpdate::ToolCall(tool) => (&tool.tool_call_id.0, tool.raw_input.as_ref()?),
        SessionUpdate::ToolCallUpdate(tool) => {
            (&tool.tool_call_id.0, tool.fields.raw_input.as_ref()?)
        }
        _ => return None,
    };
    (!raw_input_has_no_user_context(raw_input)).then(|| ToolContextInput {
        id: id.to_string(),
        raw_input: raw_input.clone(),
    })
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
            assert!(!cache
                .raw_inputs
                .insertion_order
                .iter()
                .any(|id| id == "tc-1"));

            for idx in 0..=TOOL_CONTEXT_CACHE_LIMIT {
                cache.record(format!("tc-{idx}"), json!({ "idx": idx }));
            }
            assert_eq!(cache.raw_inputs.values.len(), TOOL_CONTEXT_CACHE_LIMIT);
            assert!(cache.get("tc-0").is_none());
            assert!(cache
                .get(&format!("tc-{TOOL_CONTEXT_CACHE_LIMIT}"))
                .is_some());
        }
    }
}
