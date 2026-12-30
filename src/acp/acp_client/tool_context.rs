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
    raw_inputs: HashMap<String, serde_json::Value>,
    insertion_order: VecDeque<String>,
    /// Wake tools only: their later updates may omit the title.
    wake_titles: BoundedTitles,
    /// Calls with a declared card header, whose input may arrive on an untitled update.
    presented_titles: BoundedTitles,
    /// The same by tool name, which later updates may omit while they change the title.
    presented_names: BoundedTitles,
    /// Calls with a start event and no completion yet. Never evicted: a live
    /// call must keep its marker, so completion and denial remove it.
    started: HashSet<String>,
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
        if self.started.insert(tool_call_id) && self.started.len() == TOOL_CONTEXT_CACHE_LIMIT + 1 {
            warn!(
                limit = TOOL_CONTEXT_CACHE_LIMIT,
                "many tool calls are in flight"
            );
        }
    }

    /// The call's last title, when a card header is declared for it.
    pub(super) fn presented_title(&self, tool_call_id: &str) -> Option<String> {
        self.presented_titles.get(tool_call_id)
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

/// The title, else the tool name, that `presentations` declares a card header for, when
/// `update` does not carry it itself.
pub(super) fn restore_presented_title(
    cache: &ToolContextCache,
    presentations: &crate::acp::agent_profiles::ToolPresentations,
    update: &SessionUpdate,
) -> Option<String> {
    let mut cache = cache.lock().expect("tool context cache mutex poisoned");
    let mut remember_name = |id: &str, name: Option<&str>| {
        if let Some(name) = clean_tool_name(name) {
            if presentations.contains_key(&name) {
                cache.presented_names.insert(id.to_string(), name);
            } else {
                cache.presented_names.remove(id);
            }
        }
    };
    match update {
        SessionUpdate::ToolCall(tc) => {
            let id = tc.tool_call_id.0.as_ref();
            remember_name(id, tc.name.as_deref());
            if presentations.contains_key(&tc.title) {
                cache
                    .presented_titles
                    .insert(id.to_string(), tc.title.clone());
            } else {
                cache.presented_titles.remove(id);
            }
            None
        }
        SessionUpdate::ToolCallUpdate(u) => {
            let id = u.tool_call_id.0.as_ref();
            remember_name(id, u.fields.name.as_deref());
            let restored = match &u.fields.title {
                None => cache
                    .presented_titles
                    .get(id)
                    .or_else(|| cache.presented_names.get(id)),
                Some(title) if presentations.contains_key(title) => {
                    cache.presented_titles.insert(id.to_string(), title.clone());
                    None
                }
                Some(_) => {
                    cache.presented_titles.remove(id);
                    cache.presented_names.get(id)
                }
            };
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

/// The header an update's input fills in for a call declared by an earlier frame.
/// An update without input yields none, so it cannot erase a header already built, unless it
/// renames the call to an undeclared tool: an empty header then replaces the old name's.
pub(super) fn restore_presentation(
    cache: &ToolContextCache,
    presentations: &crate::acp::agent_profiles::ToolPresentations,
    update: &SessionUpdate,
) -> Option<crate::acp::state::ToolPresentation> {
    let had_name = match update {
        SessionUpdate::ToolCallUpdate(u) => {
            let cache = cache.lock().expect("tool context cache mutex poisoned");
            cache.presented_names.get(&u.tool_call_id.0).is_some()
        }
        _ => false,
    };
    let title = restore_presented_title(cache, presentations, update);
    let SessionUpdate::ToolCallUpdate(u) = update else {
        return None;
    };
    let declared = |key: &str| presentations.contains_key(key);
    let Some(title) = title else {
        let renamed_away = had_name
            && clean_tool_name(u.fields.name.as_deref()).is_some_and(|name| !declared(&name))
            && !u.fields.title.as_deref().is_some_and(declared);
        return renamed_away.then(|| crate::acp::state::ToolPresentation {
            synthesized: true,
            ..Default::default()
        });
    };
    let cached;
    let input = match u.fields.raw_input.as_ref().filter(|v| !v.is_null()) {
        Some(input) => Some(input),
        None if u.fields.name.is_some() => {
            cached = cache
                .lock()
                .expect("tool context cache mutex poisoned")
                .get(&u.tool_call_id.0);
            cached.as_ref()
        }
        None => return None,
    };
    crate::acp::agent_profiles::tool_presentation(presentations, &title, None, input)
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
