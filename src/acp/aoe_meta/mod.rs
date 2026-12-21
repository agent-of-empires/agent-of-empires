//! The `_meta.aoe` primitive contract. See
//! `docs/development/internals/acp-primitive-contract.md`.
//!
//! Core consumes only these generic primitives plus standard ACP; agent
//! specific interpretation lives outside core.

pub mod lease;
pub mod lint;
pub mod ordering;

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Version of the `_meta.aoe` primitive wire shape.
pub const PRIMITIVE_SCHEMA_VERSION: u32 =
    aoe_plugin_api::agent_integration::ACP_PRIMITIVE_SCHEMA_VERSION;

/// Version of the proxy hello and process contract.
pub const PROXY_PROTOCOL_VERSION: u32 =
    aoe_plugin_api::agent_integration::ACP_PROXY_PROTOCOL_VERSION;

/// Longest lease a single frame may grant.
pub const MAX_LEASE_TTL_MS: u64 = 60 * 60 * 1000;

type Meta = serde_json::Map<String, serde_json::Value>;

/// `_meta.aoe.proxy` on the initialize response, next to the adapter's own
/// unchanged `agent_info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend(
    "if" = {"properties": {"handles": {"contains": {"const": "monitor"}}}},
    "then" = {"properties": {"handles": {"contains": {"const": "background_task"}}}}
))]
pub struct ProxyHello {
    #[schemars(regex(pattern = r"\S"))]
    pub plugin_id: String,
    #[schemars(range(min = 2, max = 2))]
    pub protocol_version: u32,
    #[schemars(range(min = 3, max = 3))]
    pub primitive_schema_version: u32,
    /// The primitives the proxy owns for this connection: core skips its own
    /// agent-specific parsing for each. Empty hands every one to core.
    /// Repeats are tolerated.
    #[schemars(extend("uniqueItems" = false))]
    pub handles: BTreeSet<Primitive>,
}

/// A primitive a proxy may claim in its hello.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Primitive {
    ParentToolCall,
    MemoryRecall,
    Ephemeral,
    Wakeup,
    Monitor,
    BackgroundTask,
    // Keep last: `Handled` holds one bit per variant.
    WorkflowRun,
}

const _: () = assert!((Primitive::WorkflowRun as u32) < u8::BITS);

impl Primitive {
    /// The wire name, as in `handles`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ParentToolCall => "parent_tool_call",
            Self::MemoryRecall => "memory_recall",
            Self::Ephemeral => "ephemeral",
            Self::Wakeup => "wakeup",
            Self::Monitor => "monitor",
            Self::BackgroundTask => "background_task",
            Self::WorkflowRun => "workflow_run",
        }
    }
}

/// The primitives a connection's proxy claimed, as a cheap copy for the mapper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Handled(u8);

impl Handled {
    pub fn contains(self, primitive: Primitive) -> bool {
        self.0 & (1 << primitive as u8) != 0
    }

    pub(crate) fn to_bits(self) -> u8 {
        self.0
    }

    pub(crate) fn from_bits(bits: u8) -> Self {
        Self(bits)
    }
}

impl FromIterator<Primitive> for Handled {
    fn from_iter<I: IntoIterator<Item = Primitive>>(iter: I) -> Self {
        Self(iter.into_iter().fold(0, |bits, p| bits | 1 << p as u8))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HelloError {
    #[error("malformed proxy hello: {0}")]
    Malformed(String),
    #[error("proxy hello has an empty plugin_id")]
    EmptyPluginId,
    #[error("unsupported proxy protocol_version {0} (core speaks {PROXY_PROTOCOL_VERSION})")]
    UnsupportedProtocol(u32),
    #[error("unsupported primitive_schema_version {0} (core speaks {PRIMITIVE_SCHEMA_VERSION})")]
    UnsupportedSchema(u32),
    #[error("proxy hello handles monitor without background_task, which ends it")]
    MonitorWithoutBackgroundTask,
}

impl ProxyHello {
    /// `Ok(None)` when `meta` carries no hello: a plain ACP agent.
    pub fn from_meta(meta: &Meta) -> Result<Option<Self>, HelloError> {
        let Some(raw) = meta.get("aoe").and_then(|aoe| aoe.get("proxy")) else {
            return Ok(None);
        };
        let hello: Self = serde_json::from_value(raw.clone())
            .map_err(|e| HelloError::Malformed(e.to_string()))?;
        hello.validate()?;
        Ok(Some(hello))
    }

    pub fn validate(&self) -> Result<(), HelloError> {
        if self.plugin_id.trim().is_empty() {
            return Err(HelloError::EmptyPluginId);
        }
        if self.protocol_version != PROXY_PROTOCOL_VERSION {
            return Err(HelloError::UnsupportedProtocol(self.protocol_version));
        }
        if self.primitive_schema_version != PRIMITIVE_SCHEMA_VERSION {
            return Err(HelloError::UnsupportedSchema(self.primitive_schema_version));
        }
        if self.handles.contains(&Primitive::Monitor)
            && !self.handles.contains(&Primitive::BackgroundTask)
        {
            return Err(HelloError::MonitorWithoutBackgroundTask);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LeaseKind {
    Busy,
    Task,
    Compaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LeaseVerb {
    #[default]
    Acquire,
    Renew,
    Release,
}

/// An expiring hold. `ttl_ms` is required for acquire and renew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseOp {
    pub id: String,
    pub kind: LeaseKind,
    #[serde(default, skip_serializing_if = "is_default")]
    pub op: LeaseVerb,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 3_600_000))]
    pub ttl_ms: Option<u64>,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// Whether a background task or workflow run is live or over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Started,
    Ended,
}

/// How an ended background task finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
    Completed,
    Failed,
    Stopped,
    Killed,
}

impl From<TaskOutcome> for crate::acp::state::BackgroundTaskStatus {
    fn from(outcome: TaskOutcome) -> Self {
        match outcome {
            TaskOutcome::Completed => Self::Completed,
            TaskOutcome::Failed => Self::Failed,
            TaskOutcome::Stopped => Self::Stopped,
            TaskOutcome::Killed => Self::Killed,
        }
    }
}

/// A background task. `started` is also the renewal and holds a task lease for
/// `ttl_ms`; `ended` releases it, takes no `ttl_ms` and may carry the outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundTask {
    #[schemars(regex(pattern = r"\S"))]
    pub id: String,
    pub state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 3_600_000))]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// A workflow run, with the lease rules of [`BackgroundTask`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRun {
    #[schemars(regex(pattern = r"\S"))]
    pub id: String,
    pub state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 3_600_000))]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<RunProgress>,
}

/// A wakeup at an absolute RFC 3339 time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Wakeup {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Monitor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryRecallPrimitive {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesized_text: Option<String>,
}

/// Markdown whose bullet lines become the plan steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanProposal {
    pub markdown: String,
}

/// A card header hint. Validated and carried; no surface renders it yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolPresentation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chips: Vec<String>,
}

/// Preview text for one option of a form elicitation. Validated and carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OptionPreview {
    pub option_id: String,
    pub markdown: String,
}

/// `_meta.aoe` on a `session/update` or tool call. `key` is the idempotency
/// key: a repeat within a session is dropped.
///
/// A frame with `after_adapter_sequence` is tailer-emitted: it is not an
/// adapter frame, and core delivers it only after adapter frame N.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    #[schemars(range(min = 3, max = 3))]
    pub v: u32,
    #[schemars(length(min = 1))]
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_adapter_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseOp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call: Option<String>,
    /// `true` drops the frame before the reducer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_recall: Option<MemoryRecallPrimitive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_proposal: Option<PlanProposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_presentation: Option<ToolPresentation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_preview: Option<OptionPreview>,
    /// The four lifecycle primitives are read on any update kind and are
    /// forbidden with `ephemeral: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_task: Option<BackgroundTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run: Option<WorkflowRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wakeup: Option<Wakeup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<Monitor>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("malformed _meta.aoe: {0}")]
    Malformed(String),
    #[error("unsupported primitive schema version {0} (core speaks {PRIMITIVE_SCHEMA_VERSION})")]
    UnsupportedVersion(u32),
    #[error("_meta.aoe.key must not be empty")]
    EmptyKey,
    #[error("lease {0:?} needs a ttl_ms between 1 and {MAX_LEASE_TTL_MS}")]
    BadLeaseTtl(String),
    #[error("{0}.id must not be blank")]
    BlankId(&'static str),
    #[error(
        "{0} {1:?}: started needs a ttl_ms between 1 and {MAX_LEASE_TTL_MS}, ended takes none"
    )]
    BadLifecycleTtl(&'static str, String),
    #[error("background_task {0:?}: status and exit_code are only allowed on ended")]
    OutcomeOnStart(String),
    #[error("workflow_run.progress.completed exceeds total")]
    BadProgress,
    #[error("wakeup.at {0:?} is not an RFC 3339 time")]
    BadWakeupAt(String),
    #[error("background_task, workflow_run, wakeup and monitor are not allowed with ephemeral")]
    EphemeralLifecycle,
}

impl Envelope {
    /// `Ok(None)` when `meta` carries no `aoe` object.
    pub fn from_meta(meta: &Meta) -> Result<Option<Self>, EnvelopeError> {
        let Some(raw) = meta.get("aoe") else {
            return Ok(None);
        };
        // A hello rides the initialize response, never an update.
        if raw.get("proxy").is_some() {
            return Err(EnvelopeError::Malformed(
                "proxy hello is only valid on the initialize response".into(),
            ));
        }
        let env: Self = serde_json::from_value(raw.clone())
            .map_err(|e| EnvelopeError::Malformed(e.to_string()))?;
        env.validate()?;
        Ok(Some(env))
    }

    /// The claimable primitives this envelope carries. A new field must be
    /// classified here: the destructure fails to compile without it.
    pub fn primitives(&self) -> Vec<Primitive> {
        let Self {
            v: _,
            key: _,
            after_adapter_sequence: _,
            lease: _,
            parent_tool_call,
            ephemeral,
            memory_recall,
            plan_proposal: _,
            tool_presentation: _,
            option_preview: _,
            background_task,
            workflow_run,
            wakeup,
            monitor,
        } = self;
        [
            (parent_tool_call.is_some(), Primitive::ParentToolCall),
            (memory_recall.is_some(), Primitive::MemoryRecall),
            (*ephemeral == Some(true), Primitive::Ephemeral),
            (wakeup.is_some(), Primitive::Wakeup),
            (monitor.is_some(), Primitive::Monitor),
            (background_task.is_some(), Primitive::BackgroundTask),
            (workflow_run.is_some(), Primitive::WorkflowRun),
        ]
        .into_iter()
        .filter_map(|(present, primitive)| present.then_some(primitive))
        .collect()
    }

    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if self.v != PRIMITIVE_SCHEMA_VERSION {
            return Err(EnvelopeError::UnsupportedVersion(self.v));
        }
        if self.key.is_empty() {
            return Err(EnvelopeError::EmptyKey);
        }
        if let Some(lease) = &self.lease {
            let needs_ttl = lease.op != LeaseVerb::Release;
            let ttl_ok = match lease.ttl_ms {
                Some(ttl) => (1..=MAX_LEASE_TTL_MS).contains(&ttl),
                None => !needs_ttl,
            };
            if !ttl_ok {
                return Err(EnvelopeError::BadLeaseTtl(lease.id.clone()));
            }
        }
        if let Some(task) = &self.background_task {
            validate_run("background_task", &task.id, task.state, task.ttl_ms)?;
            if task.state == RunState::Started
                && (task.status.is_some() || task.exit_code.is_some())
            {
                return Err(EnvelopeError::OutcomeOnStart(task.id.clone()));
            }
        }
        if let Some(run) = &self.workflow_run {
            validate_run("workflow_run", &run.id, run.state, run.ttl_ms)?;
            if let Some(RunProgress {
                completed: Some(completed),
                total: Some(total),
                ..
            }) = &run.progress
            {
                if completed > total {
                    return Err(EnvelopeError::BadProgress);
                }
            }
        }
        if let Some(wakeup) = &self.wakeup {
            if crate::time::Timestamp::parse_rfc3339(&wakeup.at).is_err() {
                return Err(EnvelopeError::BadWakeupAt(wakeup.at.clone()));
            }
        }
        if self.ephemeral == Some(true)
            && (self.background_task.is_some()
                || self.workflow_run.is_some()
                || self.wakeup.is_some()
                || self.monitor.is_some())
        {
            return Err(EnvelopeError::EphemeralLifecycle);
        }
        Ok(())
    }
}

fn validate_run(
    primitive: &'static str,
    id: &str,
    state: RunState,
    ttl_ms: Option<u64>,
) -> Result<(), EnvelopeError> {
    if id.trim().is_empty() {
        return Err(EnvelopeError::BlankId(primitive));
    }
    let ttl_ok = match state {
        RunState::Started => ttl_ms.is_some_and(|ttl| (1..=MAX_LEASE_TTL_MS).contains(&ttl)),
        RunState::Ended => ttl_ms.is_none(),
    };
    if ttl_ok {
        Ok(())
    } else {
        Err(EnvelopeError::BadLifecycleTtl(primitive, id.to_string()))
    }
}

/// The `_meta.aoe` of a serialized `session/update` update object.
pub fn from_update_value(update: &serde_json::Value) -> Result<Option<Envelope>, EnvelopeError> {
    match update.get("_meta").and_then(|m| m.as_object()) {
        Some(meta) => Envelope::from_meta(meta),
        None => Ok(None),
    }
}

/// Whether an update names an `after_adapter_sequence`, read without
/// validating the rest of the envelope: a tailer frame that fails validation
/// is still not an adapter frame.
pub fn is_anchored(update: &serde_json::Value) -> bool {
    update
        .pointer("/_meta/aoe/after_adapter_sequence")
        .is_some_and(|v| !v.is_null())
}

/// The update of `session/update` params, which the daemon decodes from
/// object form or positional `[sessionId, update, ...]`.
pub fn session_update_of(params: &serde_json::Value) -> Option<&serde_json::Value> {
    params.get("update").or_else(|| params.get(1))
}

/// The envelope of an already-ingested update. A malformed one reads as
/// absent here: `Shared` rejects it before mapping.
pub fn envelope_of(meta: &Option<Meta>) -> Option<Envelope> {
    meta.as_ref()
        .and_then(|m| Envelope::from_meta(m).ok().flatten())
}

/// The published schema: `proxy` is the hello, `primitive` an update's
/// `_meta.aoe`.
#[derive(JsonSchema)]
pub struct Contract {
    pub proxy: ProxyHello,
    pub primitive: Envelope,
}

pub fn schema_json() -> String {
    let schema = schemars::schema_for!(Contract);
    let mut out = serde_json::to_string_pretty(&schema).expect("schema serializes");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(v: serde_json::Value) -> Meta {
        v.as_object().expect("object").clone()
    }

    #[test]
    fn hello_cases() {
        // (name, meta, expected)
        let cases = [
            ("absent", json!({}), Ok(None)),
            (
                "valid",
                json!({"aoe": {"proxy": {"plugin_id": "p.claude", "protocol_version": 2, "primitive_schema_version": 3, "handles": []}}}),
                Ok(Some("p.claude")),
            ),
            (
                "empty id",
                json!({"aoe": {"proxy": {"plugin_id": " ", "protocol_version": 2, "primitive_schema_version": 3, "handles": []}}}),
                Err("empty"),
            ),
            (
                "future protocol",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 3, "primitive_schema_version": 3, "handles": []}}}),
                Err("protocol_version"),
            ),
            (
                "future schema",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 9, "handles": []}}}),
                Err("primitive_schema_version"),
            ),
            (
                "unknown field",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 3, "handles": [], "x": 1}}}),
                Err("malformed"),
            ),
            (
                "handles required",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 3}}}),
                Err("handles"),
            ),
            (
                "monitor without background_task",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 3, "handles": ["monitor"]}}}),
                Err("without background_task"),
            ),
            (
                "unknown primitive",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 3, "handles": ["tool_name"]}}}),
                Err("malformed"),
            ),
        ];
        for (name, m, expected) in cases {
            let got = ProxyHello::from_meta(&meta(m));
            match expected {
                Ok(id) => assert_eq!(
                    got.unwrap().map(|h| h.plugin_id),
                    id.map(String::from),
                    "{name}"
                ),
                Err(needle) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(needle), "{name}: {err}");
                }
            }
        }
    }

    #[test]
    fn envelope_cases() {
        // (name, aoe object, error substring or None)
        let cases = [
            ("minimal", json!({"v": 3, "key": "k"}), None),
            (
                "wrong version",
                json!({"v": 2, "key": "k"}),
                Some("version"),
            ),
            ("empty key", json!({"v": 3, "key": ""}), Some("key")),
            (
                "unknown field",
                json!({"v": 3, "key": "k", "nope": 1}),
                Some("malformed"),
            ),
            (
                "acquire needs ttl",
                json!({"v": 3, "key": "k", "lease": {"id": "a", "kind": "busy"}}),
                Some("ttl_ms"),
            ),
            (
                "ttl over cap",
                json!({"v": 3, "key": "k", "lease": {"id": "a", "kind": "busy", "ttl_ms": MAX_LEASE_TTL_MS + 1}}),
                Some("ttl_ms"),
            ),
            (
                "release without ttl",
                json!({"v": 3, "key": "k", "lease": {"id": "a", "kind": "task", "op": "release"}}),
                None,
            ),
            (
                "task started with a ttl",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": 5}}),
                None,
            ),
            (
                "task ended",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "ended"}}),
                None,
            ),
            (
                "task ended with an outcome",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "ended", "status": "failed", "exit_code": 2}}),
                None,
            ),
            (
                "task started with a status",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": 5, "status": "failed"}}),
                Some("only allowed on ended"),
            ),
            (
                "task started with an exit code",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": 5, "exit_code": 0}}),
                Some("only allowed on ended"),
            ),
            (
                "unknown task status",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "ended", "status": "running"}}),
                Some("malformed"),
            ),
            (
                "blank task id",
                json!({"v": 3, "key": "k", "background_task": {"id": " ", "state": "ended"}}),
                Some("must not be blank"),
            ),
            (
                "task started without a ttl",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "started"}}),
                Some("ttl_ms"),
            ),
            (
                "task started over the cap",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": MAX_LEASE_TTL_MS + 1}}),
                Some("ttl_ms"),
            ),
            (
                "task ended with a ttl",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "ended", "ttl_ms": 5}}),
                Some("ttl_ms"),
            ),
            (
                "unknown state",
                json!({"v": 3, "key": "k", "background_task": {"id": "t", "state": "paused"}}),
                Some("malformed"),
            ),
            (
                "run with progress",
                json!({"v": 3, "key": "k", "workflow_run": {"id": "w", "state": "started", "ttl_ms": 5, "progress": {"label": "a", "completed": 2, "total": 2}}}),
                None,
            ),
            (
                "progress past its total",
                json!({"v": 3, "key": "k", "workflow_run": {"id": "w", "state": "started", "ttl_ms": 5, "progress": {"completed": 3, "total": 2}}}),
                Some("exceeds"),
            ),
            (
                "run ended with a ttl",
                json!({"v": 3, "key": "k", "workflow_run": {"id": "w", "state": "ended", "ttl_ms": 5}}),
                Some("ttl_ms"),
            ),
            (
                "wakeup",
                json!({"v": 3, "key": "k", "wakeup": {"at": "2026-01-01T00:00:00+02:00", "reason": "r"}}),
                None,
            ),
            (
                "wakeup that is not a time",
                json!({"v": 3, "key": "k", "wakeup": {"at": "tomorrow"}}),
                Some("RFC 3339"),
            ),
            ("monitor", json!({"v": 3, "key": "k", "monitor": {}}), None),
            (
                "lifecycle primitive with ephemeral",
                json!({"v": 3, "key": "k", "ephemeral": true, "monitor": {}}),
                Some("ephemeral"),
            ),
            (
                "ephemeral false with a lifecycle primitive",
                json!({"v": 3, "key": "k", "ephemeral": false, "monitor": {}}),
                None,
            ),
            (
                "hello on an update",
                json!({"v": 3, "key": "k", "proxy": {}}),
                Some("initialize"),
            ),
        ];
        for (name, aoe, expected) in cases {
            let got = Envelope::from_meta(&meta(json!({ "aoe": aoe })));
            match expected {
                None => assert!(got.unwrap().is_some(), "{name}"),
                Some(needle) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(needle), "{name}: {err}");
                }
            }
        }
    }

    #[test]
    fn published_schema_is_current() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../assets/aoe-meta-v3.schema.json"
        );
        let on_disk = std::fs::read_to_string(path).expect("schema file present");
        assert_eq!(on_disk, schema_json(), "run `cargo xtask gen-meta-schema`");
    }
}
