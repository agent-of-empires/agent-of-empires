//! The `_meta.aoe` primitive contract. See
//! `docs/development/internals/acp-primitive-contract.md`.
//!
//! Core consumes only these generic primitives plus standard ACP; agent
//! specific interpretation lives outside core.

pub mod lease;
pub mod lint;
pub mod ordering;

use aoe_plugin_api::agent_integration::{
    TOOL_PRESENTATION_CHIPS_MAX, TOOL_PRESENTATION_CHIP_MAX, TOOL_PRESENTATION_ICON_MAX,
    TOOL_PRESENTATION_LABEL_MAX, TOOL_PRESENTATION_PRIMARY_MAX,
};
use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Version of the `_meta.aoe` primitive wire shape.
pub const PRIMITIVE_SCHEMA_VERSION: u32 =
    aoe_plugin_api::agent_integration::ACP_PRIMITIVE_SCHEMA_VERSION;

/// The oldest shape still accepted. A frame may not carry a field newer than its
/// version, and v3 is not held to the `tool_presentation` limits.
pub const PRIMITIVE_SCHEMA_MIN_VERSION: u32 =
    aoe_plugin_api::agent_integration::ACP_PRIMITIVE_SCHEMA_MIN_VERSION;

fn speaks(version: u32) -> bool {
    (PRIMITIVE_SCHEMA_MIN_VERSION..=PRIMITIVE_SCHEMA_VERSION).contains(&version)
}

/// Version of the proxy hello and process contract.
pub const PROXY_PROTOCOL_VERSION: u32 =
    aoe_plugin_api::agent_integration::ACP_PROXY_PROTOCOL_VERSION;

/// Longest lease a single frame may grant.
pub const MAX_LEASE_TTL_MS: u64 = 60 * 60 * 1000;
const MAX_RATE_LIMIT_WINDOW_CHARS: usize = 64;
const MAX_RUN_AGENTS: usize = 256;

type Meta = serde_json::Map<String, serde_json::Value>;

/// `_meta.aoe.proxy` on the initialize response, next to the adapter's own
/// unchanged `agent_info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("allOf" = [
    {
        "if": {"properties": {"handles": {"contains": {"const": "monitor"}}}},
        "then": {"properties": {"handles": {"contains": {"const": "background_task"}}}}
    },
    {
        "if": {"properties": {"primitive_schema_version": {"const": 3}}},
        "then": {"properties": {"handles": {"items": {"not": {"enum": ["rate_limit", "turn_error"]}}}}}
    }
]))]
pub struct ProxyHello {
    #[schemars(regex(pattern = r"\S"))]
    pub plugin_id: String,
    #[schemars(range(min = 2, max = 2))]
    pub protocol_version: u32,
    #[schemars(range(min = 3, max = 5))]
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
    RateLimit,
    TurnError,
    // Keep last: `Handled` holds one bit per variant.
    WorkflowRun,
}

const _: () = assert!((Primitive::WorkflowRun as u32) < u16::BITS);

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
            Self::RateLimit => "rate_limit",
            Self::TurnError => "turn_error",
            Self::WorkflowRun => "workflow_run",
        }
    }
}

/// The primitives a connection's proxy claimed, as a cheap copy for the mapper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Handled(u16);

impl Handled {
    pub fn contains(self, primitive: Primitive) -> bool {
        self.0 & (1 << primitive as u16) != 0
    }

    pub(crate) fn to_bits(self) -> u16 {
        self.0
    }

    pub(crate) fn from_bits(bits: u16) -> Self {
        Self(bits)
    }
}

impl FromIterator<Primitive> for Handled {
    fn from_iter<I: IntoIterator<Item = Primitive>>(iter: I) -> Self {
        Self(iter.into_iter().fold(0, |bits, p| bits | 1 << p as u16))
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
    #[error("unsupported primitive_schema_version {0} (core speaks {PRIMITIVE_SCHEMA_MIN_VERSION} to {PRIMITIVE_SCHEMA_VERSION})")]
    UnsupportedSchema(u32),
    #[error("proxy hello handles monitor without background_task, which ends it")]
    MonitorWithoutBackgroundTask,
    /// A v3 frame cannot carry it, yet the claim turns core's own parsing off.
    #[error("proxy hello on primitive_schema_version 3 handles {}, which needs v 4", .0.as_str())]
    NeedsV4(Primitive),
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
        if !speaks(self.primitive_schema_version) {
            return Err(HelloError::UnsupportedSchema(self.primitive_schema_version));
        }
        if self.handles.contains(&Primitive::Monitor)
            && !self.handles.contains(&Primitive::BackgroundTask)
        {
            return Err(HelloError::MonitorWithoutBackgroundTask);
        }
        if self.primitive_schema_version < 4 {
            if let Some(&p) = self
                .handles
                .iter()
                .find(|p| matches!(p, Primitive::RateLimit | Primitive::TurnError))
            {
                return Err(HelloError::NeedsV4(p));
            }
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
/// Only `started` carries `description`, renewals included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend(
    "if" = {"properties": {"state": {"const": "ended"}}},
    "then" = {"properties": {"description": {"type": "null"}}}
))]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunAgentState {
    Running,
    Completed,
    Failed,
    Stopped,
}

/// One agent of a workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunAgent {
    #[schemars(regex(pattern = r"\S"))]
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub state: RunAgentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

/// A workflow run, with the lease rules of [`BackgroundTask`]. Only `ended`
/// carries `status`. `agents` updates those it lists and leaves the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend(
    "if" = {"properties": {"state": {"const": "started"}}},
    "then" = {"properties": {"status": {"type": "null"}}}
))]
pub struct WorkflowRun {
    #[schemars(regex(pattern = r"\S"))]
    pub id: String,
    pub state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 3_600_000))]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<RunProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = MAX_RUN_AGENTS))]
    pub agents: Option<Vec<RunAgent>>,
}

/// A wakeup at an absolute RFC 3339 time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Wakeup {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitStatus {
    Allowed,
    Warning,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverageStatus {
    Allowed,
    Rejected,
}

/// One quota window's state. `resets_at` is an RFC 3339 time; overage `allowed` means extra
/// usage keeps serving turns, so the window does not park one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub status: RateLimitStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 64))]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overage: Option<OverageStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnErrorKind {
    RateLimit,
    Billing,
    AuthRequired,
    Overloaded,
    ServerError,
    Other,
}

/// Why the current turn is about to fail, sent before the `session/prompt` error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TurnError {
    pub kind: TurnErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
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

/// The card a tool call asks for where a header is not enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolRole {
    TodoList,
    Workflow,
}

/// A tool card header. `icon` is a name; a client draws its default icon for
/// one it does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolPresentation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = TOOL_PRESENTATION_ICON_MAX))]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = TOOL_PRESENTATION_LABEL_MAX))]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = TOOL_PRESENTATION_PRIMARY_MAX))]
    pub primary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = TOOL_PRESENTATION_CHIPS_MAX), inner(length(max = TOOL_PRESENTATION_CHIP_MAX)))]
    pub chips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ToolRole>,
}

impl ToolPresentation {
    /// The first field over its character limit.
    fn over_limit(&self) -> Option<&'static str> {
        let over = |s: &Option<String>, max| s.as_ref().is_some_and(|s| s.chars().count() > max);
        if over(&self.icon, TOOL_PRESENTATION_ICON_MAX) {
            Some("icon")
        } else if over(&self.label, TOOL_PRESENTATION_LABEL_MAX) {
            Some("label")
        } else if over(&self.primary, TOOL_PRESENTATION_PRIMARY_MAX) {
            Some("primary")
        } else if self.chips.len() > TOOL_PRESENTATION_CHIPS_MAX
            || self
                .chips
                .iter()
                .any(|c| c.chars().count() > TOOL_PRESENTATION_CHIP_MAX)
        {
            Some("chips")
        } else {
            None
        }
    }
}

impl From<aoe_plugin_api::agent_integration::AgentToolRole> for ToolRole {
    fn from(role: aoe_plugin_api::agent_integration::AgentToolRole) -> Self {
        use aoe_plugin_api::agent_integration::AgentToolRole;
        match role {
            AgentToolRole::TodoList => Self::TodoList,
            AgentToolRole::Workflow => Self::Workflow,
        }
    }
}

/// `s` cut to `max` characters.
fn clamp(s: String, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((end, _)) => s[..end].to_string(),
        None => s,
    }
}

/// Carries a header to state, clamped to the limits a v3 frame is not validated against.
impl From<ToolPresentation> for crate::acp::state::ToolPresentation {
    fn from(p: ToolPresentation) -> Self {
        Self {
            icon: p.icon.map(|s| clamp(s, TOOL_PRESENTATION_ICON_MAX)),
            label: p.label.map(|s| clamp(s, TOOL_PRESENTATION_LABEL_MAX)),
            primary: p.primary.map(|s| clamp(s, TOOL_PRESENTATION_PRIMARY_MAX)),
            chips: p
                .chips
                .into_iter()
                .take(TOOL_PRESENTATION_CHIPS_MAX)
                .map(|c| clamp(c, TOOL_PRESENTATION_CHIP_MAX))
                .collect(),
            role: p.role,
            omit_args: Vec::new(),
            synthesized: false,
        }
    }
}

/// Markdown previewing one option of a permission request or form elicitation,
/// matched by `option_id` (a permission option's id, an elicitation option's value).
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
    #[schemars(range(min = 3, max = 5))]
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
    /// Read on any update kind, live only, and also on an `ephemeral` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_error: Option<TurnError>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    #[error("malformed _meta.aoe: {0}")]
    Malformed(String),
    #[error("unsupported primitive schema version {0} (core speaks {PRIMITIVE_SCHEMA_MIN_VERSION} to {PRIMITIVE_SCHEMA_VERSION})")]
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
    #[error("{0} {1:?}: an outcome is only allowed on ended")]
    OutcomeOnStart(&'static str, String),
    #[error("background_task {0:?}: description is only allowed on started")]
    DescriptionOnEnd(String),
    #[error("workflow_run.agents holds at most {MAX_RUN_AGENTS} agents")]
    TooManyAgents,
    #[error("workflow_run.progress.completed exceeds total")]
    BadProgress,
    #[error("wakeup.at {0:?} is not an RFC 3339 time")]
    BadWakeupAt(String),
    #[error("rate_limit.resets_at {0:?} is not an RFC 3339 time")]
    BadResetsAt(String),
    #[error("rate_limit.window must be at most {MAX_RATE_LIMIT_WINDOW_CHARS} characters")]
    WindowTooLong,
    #[error("background_task, workflow_run, wakeup and monitor are not allowed with ephemeral")]
    EphemeralLifecycle,
    #[error("tool_presentation.{0} is over its limit")]
    ToolPresentationTooLong(&'static str),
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
            rate_limit,
            turn_error,
        } = self;
        [
            (parent_tool_call.is_some(), Primitive::ParentToolCall),
            (memory_recall.is_some(), Primitive::MemoryRecall),
            (*ephemeral == Some(true), Primitive::Ephemeral),
            (wakeup.is_some(), Primitive::Wakeup),
            (monitor.is_some(), Primitive::Monitor),
            (background_task.is_some(), Primitive::BackgroundTask),
            (rate_limit.is_some(), Primitive::RateLimit),
            (turn_error.is_some(), Primitive::TurnError),
            (workflow_run.is_some(), Primitive::WorkflowRun),
        ]
        .into_iter()
        .filter_map(|(present, primitive)| present.then_some(primitive))
        .collect()
    }

    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if !speaks(self.v) {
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
        if let Some(presentation) = &self.tool_presentation {
            if self.v < 4 {
                if presentation.role.is_some() {
                    return Err(EnvelopeError::Malformed(
                        "tool_presentation.role needs v 4".into(),
                    ));
                }
            } else if let Some(field) = presentation.over_limit() {
                return Err(EnvelopeError::ToolPresentationTooLong(field));
            }
        }
        if self.v < 4 && (self.rate_limit.is_some() || self.turn_error.is_some()) {
            return Err(EnvelopeError::Malformed(
                "rate_limit and turn_error need v 4".into(),
            ));
        }
        if self.v < 5
            && (self
                .background_task
                .as_ref()
                .is_some_and(|t| t.description.is_some())
                || self
                    .workflow_run
                    .as_ref()
                    .is_some_and(|r| r.status.is_some() || r.agents.is_some()))
        {
            return Err(EnvelopeError::Malformed(
                "background_task.description, workflow_run.status and workflow_run.agents need v 5"
                    .into(),
            ));
        }
        if let Some(task) = &self.background_task {
            validate_run("background_task", &task.id, task.state, task.ttl_ms)?;
            if task.state == RunState::Started
                && (task.status.is_some() || task.exit_code.is_some())
            {
                return Err(EnvelopeError::OutcomeOnStart(
                    "background_task",
                    task.id.clone(),
                ));
            }
            if task.state == RunState::Ended && task.description.is_some() {
                return Err(EnvelopeError::DescriptionOnEnd(task.id.clone()));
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
            if run.state == RunState::Started && run.status.is_some() {
                return Err(EnvelopeError::OutcomeOnStart(
                    "workflow_run",
                    run.id.clone(),
                ));
            }
            if let Some(agents) = &run.agents {
                if agents.len() > MAX_RUN_AGENTS {
                    return Err(EnvelopeError::TooManyAgents);
                }
                if agents.iter().any(|a| a.id.trim().is_empty()) {
                    return Err(EnvelopeError::BlankId("workflow_run.agents"));
                }
            }
        }
        if let Some(wakeup) = &self.wakeup {
            if crate::time::Timestamp::parse_rfc3339(&wakeup.at).is_err() {
                return Err(EnvelopeError::BadWakeupAt(wakeup.at.clone()));
            }
        }
        if let Some(at) = self.rate_limit.as_ref().and_then(|r| r.resets_at.as_ref()) {
            if crate::time::Timestamp::parse_rfc3339(at).is_err() {
                return Err(EnvelopeError::BadResetsAt(at.clone()));
            }
        }
        if self
            .rate_limit
            .as_ref()
            .and_then(|r| r.window.as_ref())
            .is_some_and(|w| w.chars().count() > MAX_RATE_LIMIT_WINDOW_CHARS)
        {
            return Err(EnvelopeError::WindowTooLong);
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

/// `session/update` params `_meta` key: when the runner received the update, in
/// epoch milliseconds.
pub const RECEIVED_AT_META: &str = "_aoe/received_at";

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

/// The `option_preview` of each envelope in `metas`. Requests bypass ingress, so
/// a malformed envelope there reads as absent instead of failing the integration.
pub fn option_previews<'a>(
    metas: impl IntoIterator<Item = &'a Option<Meta>>,
) -> Vec<OptionPreview> {
    metas
        .into_iter()
        .filter_map(|meta| envelope_of(meta)?.option_preview)
        .collect()
}

/// The `plan_proposal` of a request's envelope; a malformed one reads as absent.
pub fn plan_proposal_of(meta: &Option<Meta>) -> Option<PlanProposal> {
    envelope_of(meta)?.plan_proposal
}

/// The markdown `previews` holds for `option_id`.
pub fn preview_for(previews: &[OptionPreview], option_id: &str) -> Option<String> {
    previews
        .iter()
        .find(|p| p.option_id == option_id)
        .map(|p| p.markdown.clone())
}

/// The published schema: `proxy` is the hello, `primitive` an update's
/// `_meta.aoe`.
#[derive(JsonSchema)]
pub struct Contract {
    pub proxy: ProxyHello,
    pub primitive: Envelope,
}

pub fn schema_json() -> String {
    let mut schema =
        serde_json::to_value(schemars::schema_for!(Contract)).expect("schema serializes");
    split_versions(&mut schema);
    let mut out = serde_json::to_string_pretty(&schema).expect("schema serializes");
    out.push('\n');
    out
}

/// Matches `Envelope::validate`: a v3 `tool_presentation` has no `role` and no limits,
/// a v3 frame has no `rate_limit` or `turn_error`, and only v5 has a task
/// `description` or a run `status` and `agents`.
fn split_versions(schema: &mut serde_json::Value) {
    let defs = &mut schema["$defs"];
    let mut v3 = defs["ToolPresentation"].clone();
    let props = v3["properties"]
        .as_object_mut()
        .expect("presentation properties");
    props.remove("role");
    for prop in props.values_mut().filter_map(|p| p.as_object_mut()) {
        prop.remove("maxLength");
        prop.remove("maxItems");
        if let Some(items) = prop.get_mut("items").and_then(|i| i.as_object_mut()) {
            items.remove("maxLength");
        }
    }
    defs["ToolPresentationV3"] = v3;
    let envelope = &mut defs["Envelope"];
    let v4 = envelope["properties"]["tool_presentation"].take();
    let v3 =
        serde_json::json!({"anyOf": [{"$ref": "#/$defs/ToolPresentationV3"}, {"type": "null"}]});
    envelope["properties"]["tool_presentation"] = serde_json::json!(true);
    envelope["if"] = serde_json::json!({"properties": {"v": {"const": 3}}});
    let absent = serde_json::json!({"type": "null"});
    envelope["then"] = serde_json::json!({"properties": {
        "tool_presentation": v3, "rate_limit": absent.clone(), "turn_error": absent
    }});
    envelope["else"] = serde_json::json!({"properties": {"tool_presentation": v4}});
    let absent = serde_json::json!({"type": "null"});
    envelope["allOf"] = serde_json::json!([{
        "if": {"properties": {"v": {"enum": [3, 4]}}},
        "then": {"properties": {
            "background_task": {"properties": {"description": absent.clone()}},
            "workflow_run": {"properties": {"status": absent.clone(), "agents": absent}}
        }}
    }]);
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
                json!({"aoe": {"proxy": {"plugin_id": "p.claude", "protocol_version": 2, "primitive_schema_version": 4, "handles": []}}}),
                Ok(Some("p.claude")),
            ),
            (
                "handles",
                json!({"aoe": {"proxy": {"plugin_id": "p.claude", "protocol_version": 2, "primitive_schema_version": 4, "handles": ["rate_limit", "turn_error"]}}}),
                Ok(Some("p.claude")),
            ),
            (
                "empty id",
                json!({"aoe": {"proxy": {"plugin_id": " ", "protocol_version": 2, "primitive_schema_version": 4, "handles": []}}}),
                Err("empty"),
            ),
            (
                "future protocol",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 3, "primitive_schema_version": 4, "handles": []}}}),
                Err("protocol_version"),
            ),
            (
                "future schema",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 9, "handles": []}}}),
                Err("primitive_schema_version"),
            ),
            (
                "unknown field",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 4, "handles": [], "x": 1}}}),
                Err("malformed"),
            ),
            (
                "handles required",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 4}}}),
                Err("handles"),
            ),
            (
                "v3 rate_limit",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 3, "handles": ["rate_limit"]}}}),
                Err("handles rate_limit, which needs v 4"),
            ),
            (
                "v3 turn_error",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 3, "handles": ["turn_error"]}}}),
                Err("handles turn_error, which needs v 4"),
            ),
            (
                "monitor without background_task",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 4, "handles": ["monitor"]}}}),
                Err("without background_task"),
            ),
            (
                "unknown primitive",
                json!({"aoe": {"proxy": {"plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 4, "handles": ["tool_name"]}}}),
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
            ("minimal", json!({"v": 4, "key": "k"}), None),
            (
                "wrong version",
                json!({"v": 2, "key": "k"}),
                Some("version"),
            ),
            ("empty key", json!({"v": 4, "key": ""}), Some("key")),
            (
                "unknown field",
                json!({"v": 4, "key": "k", "nope": 1}),
                Some("malformed"),
            ),
            (
                "acquire needs ttl",
                json!({"v": 4, "key": "k", "lease": {"id": "a", "kind": "busy"}}),
                Some("ttl_ms"),
            ),
            (
                "ttl over cap",
                json!({"v": 4, "key": "k", "lease": {"id": "a", "kind": "busy", "ttl_ms": MAX_LEASE_TTL_MS + 1}}),
                Some("ttl_ms"),
            ),
            (
                "release without ttl",
                json!({"v": 4, "key": "k", "lease": {"id": "a", "kind": "task", "op": "release"}}),
                None,
            ),
            (
                "task started with a ttl",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": 5}}),
                None,
            ),
            (
                "task ended",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "ended"}}),
                None,
            ),
            (
                "task ended with an outcome",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "ended", "status": "failed", "exit_code": 2}}),
                None,
            ),
            (
                "task started with a status",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": 5, "status": "failed"}}),
                Some("only allowed on ended"),
            ),
            (
                "task started with an exit code",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": 5, "exit_code": 0}}),
                Some("only allowed on ended"),
            ),
            (
                "unknown task status",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "ended", "status": "running"}}),
                Some("malformed"),
            ),
            (
                "blank task id",
                json!({"v": 4, "key": "k", "background_task": {"id": " ", "state": "ended"}}),
                Some("must not be blank"),
            ),
            (
                "task started without a ttl",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "started"}}),
                Some("ttl_ms"),
            ),
            (
                "task started over the cap",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "started", "ttl_ms": MAX_LEASE_TTL_MS + 1}}),
                Some("ttl_ms"),
            ),
            (
                "task ended with a ttl",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "ended", "ttl_ms": 5}}),
                Some("ttl_ms"),
            ),
            (
                "unknown state",
                json!({"v": 4, "key": "k", "background_task": {"id": "t", "state": "paused"}}),
                Some("malformed"),
            ),
            (
                "run with progress",
                json!({"v": 4, "key": "k", "workflow_run": {"id": "w", "state": "started", "ttl_ms": 5, "progress": {"label": "a", "completed": 2, "total": 2}}}),
                None,
            ),
            (
                "progress past its total",
                json!({"v": 4, "key": "k", "workflow_run": {"id": "w", "state": "started", "ttl_ms": 5, "progress": {"completed": 3, "total": 2}}}),
                Some("exceeds"),
            ),
            (
                "run ended with a ttl",
                json!({"v": 4, "key": "k", "workflow_run": {"id": "w", "state": "ended", "ttl_ms": 5}}),
                Some("ttl_ms"),
            ),
            (
                "wakeup",
                json!({"v": 4, "key": "k", "wakeup": {"at": "2026-01-01T00:00:00+02:00", "reason": "r"}}),
                None,
            ),
            (
                "wakeup that is not a time",
                json!({"v": 4, "key": "k", "wakeup": {"at": "tomorrow"}}),
                Some("RFC 3339"),
            ),
            ("monitor", json!({"v": 4, "key": "k", "monitor": {}}), None),
            (
                "rate limit and turn error",
                json!({"v": 4, "key": "k", "rate_limit": {"status": "rejected", "resets_at": "2026-01-01T00:00:00Z", "window": "five_hour", "overage": "rejected"}, "turn_error": {"kind": "auth_required"}}),
                None,
            ),
            (
                "rate limit reset that is not a time",
                json!({"v": 4, "key": "k", "rate_limit": {"status": "rejected", "resets_at": "1700000000"}}),
                Some("RFC 3339"),
            ),
            (
                "rate limit window over 64 characters",
                json!({"v": 4, "key": "k", "rate_limit": {"status": "rejected", "window": "w".repeat(65)}}),
                Some("window"),
            ),
            (
                "rate limit window of 33 two-byte characters",
                json!({"v": 4, "key": "k", "rate_limit": {"status": "rejected", "window": "é".repeat(33)}}),
                None,
            ),
            (
                "rate limit window of 65 two-byte characters",
                json!({"v": 4, "key": "k", "rate_limit": {"status": "rejected", "window": "é".repeat(65)}}),
                Some("window"),
            ),
            (
                "lifecycle primitive with ephemeral",
                json!({"v": 4, "key": "k", "ephemeral": true, "monitor": {}}),
                Some("ephemeral"),
            ),
            (
                "ephemeral false with a lifecycle primitive",
                json!({"v": 4, "key": "k", "ephemeral": false, "monitor": {}}),
                None,
            ),
            (
                "tool presentation",
                json!({"v": 4, "key": "k", "tool_presentation": {"icon": "clock", "label": "l", "primary": "p", "chips": ["c"], "role": "todo_list"}}),
                None,
            ),
            (
                "tool presentation label over its limit",
                json!({"v": 4, "key": "k", "tool_presentation": {"label": "x".repeat(TOOL_PRESENTATION_LABEL_MAX + 1)}}),
                Some("tool_presentation.label"),
            ),
            (
                "v3 tool presentation is accepted and clamped when carried",
                json!({"v": 3, "key": "k", "tool_presentation": {"label": "é".repeat(TOOL_PRESENTATION_LABEL_MAX + 1), "chips": vec!["c"; TOOL_PRESENTATION_CHIPS_MAX + 1]}}),
                None,
            ),
            (
                "role on a v3 frame",
                json!({"v": 3, "key": "k", "tool_presentation": {"role": "workflow"}}),
                Some("needs v 4"),
            ),
            (
                "rate_limit on a v3 frame",
                json!({"v": 3, "key": "k", "rate_limit": {"status": "allowed"}}),
                Some("need v 4"),
            ),
            (
                "unknown tool role",
                json!({"v": 4, "key": "k", "tool_presentation": {"role": "kanban"}}),
                Some("malformed"),
            ),
            (
                "hello on an update",
                json!({"v": 4, "key": "k", "proxy": {}}),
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
        let v3 = json!({"aoe": {"v": 3, "key": "k", "tool_presentation": {"label": "é".repeat(TOOL_PRESENTATION_LABEL_MAX + 1), "chips": vec!["c"; TOOL_PRESENTATION_CHIPS_MAX + 1]}}});
        let carried: crate::acp::state::ToolPresentation = Envelope::from_meta(&meta(v3))
            .unwrap()
            .and_then(|e| e.tool_presentation)
            .unwrap()
            .into();
        assert_eq!(
            (carried.label.unwrap().chars().count(), carried.chips.len()),
            (TOOL_PRESENTATION_LABEL_MAX, TOOL_PRESENTATION_CHIPS_MAX)
        );
    }

    #[test]
    fn published_schema_is_current() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../assets/aoe-meta-v5.schema.json"
        );
        let on_disk = std::fs::read_to_string(path).expect("schema file present");
        assert_eq!(on_disk, schema_json(), "run `cargo xtask gen-meta-schema`");
    }
}
