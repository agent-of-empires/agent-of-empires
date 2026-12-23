//! Values shared by REST responses and the root crate's persisted models.

use std::collections::BTreeMap;

use serde::{de, Deserialize, Serialize};

use crate::time::Timestamp;

/// Observed runtime facts, not readiness or authority to retry an operation.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEvidence {
    #[default]
    Unknown,
    PaneAlive,
    PaneExited {
        exit_code: Option<i32>,
    },
    AcpTransportClosed,
    /// Only a current qualified ACP channel observation, not native OS-process liveness.
    AcpTransportReady,
}

impl RuntimeEvidence {
    pub fn description(self) -> &'static str {
        match self {
            Self::Unknown => {
                "Runtime observation unknown; no liveness or input permission established"
            }
            Self::PaneAlive => "Owned terminal pane observed alive",
            Self::PaneExited { .. } => "Terminal pane observed exited",
            Self::AcpTransportClosed => "ACP channel unavailable; native process liveness unknown",
            Self::AcpTransportReady => {
                "ACP channel observed ready; not proof of native OS-process liveness"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorEvidenceSource {
    TerminalText,
    TmuxObservation,
    LocalPromptResult,
    RunnerCompletion,
    TranscriptRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorOperation {
    Prompt,
    ContextReset,
    TerminalObservation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorOrigin {
    TmuxObservation,
    AcpTransport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorBlockingScope {
    Operation,
    Runtime,
}

/// Worker epochs and terminal lifecycle generations are different namespaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorEvidenceGeneration {
    TerminalLifecycle(u64),
    AcpWorker(u64),
}

/// Metadata for the existing canonical diagnostic. Missing metadata is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OperationErrorEvidence {
    pub source: ErrorEvidenceSource,
    pub operation: ErrorOperation,
    #[serde(default)]
    pub runtime: RuntimeEvidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ErrorOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_scope: Option<ErrorBlockingScope>,
    /// `None` never grants retry permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    /// A reported code does not establish whether the SDK or agent produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_code: Option<i32>,
    /// Ingestion time, not the age of text retained on a terminal screen.
    pub observed_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<ErrorEvidenceGeneration>,
}

impl OperationErrorEvidence {
    /// Records the time this evidence was ingested.
    pub fn new(source: ErrorEvidenceSource, operation: ErrorOperation) -> Self {
        Self {
            source,
            operation,
            runtime: RuntimeEvidence::Unknown,
            origin: None,
            blocking_scope: None,
            retryable: None,
            reported_code: None,
            observed_at_ms: crate::time::Timestamp::now().as_millis(),
            generation: None,
        }
    }
}

pub type McpToggles = BTreeMap<String, bool>;

/// A tool's class, from the MCP annotation `readOnlyHint`; anything but `true` is write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum McpToolGroup {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpToolTarget {
    Tool(String),
    Group(McpToolGroup),
    /// Every switch of the server, its own one included; only clears.
    All,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpGroupToggles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<bool>,
}

impl McpGroupToggles {
    pub fn get(&self, group: McpToolGroup) -> Option<bool> {
        match group {
            McpToolGroup::Read => self.read,
            McpToolGroup::Write => self.write,
        }
    }

    fn set(&mut self, group: McpToolGroup, enabled: Option<bool>) {
        match group {
            McpToolGroup::Read => self.read = enabled,
            McpToolGroup::Write => self.write = enabled,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.read.is_none() && self.write.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerToolToggles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, bool>,
}

impl McpServerToolToggles {
    pub fn group(&self, group: McpToolGroup) -> Option<bool> {
        match group {
            McpToolGroup::Read => self.read,
            McpToolGroup::Write => self.write,
        }
    }

    fn is_empty(&self) -> bool {
        self.read.is_none() && self.write.is_none() && self.tools.is_empty()
    }
}

/// One layer's tool and tool group switches; absent means inherit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolToggles {
    /// Group switches for every server.
    #[serde(default, skip_serializing_if = "McpGroupToggles::is_empty")]
    pub all: McpGroupToggles,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, McpServerToolToggles>,
}

impl McpToolToggles {
    pub fn is_empty(&self) -> bool {
        self.all.is_empty() && self.servers.is_empty()
    }

    /// Set or clear one switch, dropping emptied entries. An empty `key` names all servers,
    /// which have no single tools.
    pub fn set(&mut self, key: &str, target: &McpToolTarget, enabled: Option<bool>) {
        if key.is_empty() {
            if let McpToolTarget::Group(group) = target {
                self.all.set(*group, enabled);
            }
            return;
        }
        let server = self.servers.entry(key.to_string()).or_default();
        match target {
            McpToolTarget::All => *server = McpServerToolToggles::default(),
            McpToolTarget::Group(McpToolGroup::Read) => server.read = enabled,
            McpToolTarget::Group(McpToolGroup::Write) => server.write = enabled,
            McpToolTarget::Tool(name) => match enabled {
                Some(enabled) => {
                    server.tools.insert(name.clone(), enabled);
                }
                None => {
                    server.tools.remove(name);
                }
            },
        }
        if server.is_empty() {
            self.servers.remove(key);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuxiliaryTarget {
    Host { index: u32 },
    Container { index: u32 },
    Tool { tool_name: String },
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PanePresence {
    Absent,
    Alive,
    Dead,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyToolIdentity {
    pub session_id: String,
    pub pane_id: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub pane_pid: Option<u32>,
}

impl std::fmt::Display for LegacyToolIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} / {}, ", self.session_id, self.pane_id)?;
        match self.pane_pid {
            Some(pid) => write!(formatter, "PID {pid}"),
            None => formatter.write_str("leader exited"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TmuxServerIdentity {
    pub socket: String,
    pub pid: u32,
    pub birth: ProcessBirthIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyToolObservation {
    pub identity: LegacyToolIdentity,
    pub server: std::sync::Arc<TmuxServerIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyToolAdoption {
    pub tmux_session: String,
    pub identity: LegacyToolIdentity,
    pub server: std::sync::Arc<TmuxServerIdentity>,
    pub profile: String,
    pub lifecycle_generation: u64,
}

/// Native handoff requires Alive without a pending ownership adoption.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneObservation {
    #[serde(default)]
    pub state: PanePresence,
    #[serde(default)]
    pub tmux_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_tool: Option<LegacyToolObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AuxiliaryObservation {
    pub target: AuxiliaryTarget,
    #[serde(flatten)]
    pub pane: PaneObservation,
}

/// ACP-native structured view or raw tmux terminal.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum View {
    #[default]
    Terminal,
    Structured,
}

impl View {
    /// `skip_serializing_if` predicate: only the non-default `Structured`
    /// value is persisted, mirroring the old `structured_view` bool shape.
    pub fn is_terminal(&self) -> bool {
        matches!(self, View::Terminal)
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct ProcessBirthIdentity {
    pub boot_id: String,
    pub start_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleOperation {
    Attach,
    Launch,
    Capture,
    Stop,
    Purge,
    Restore,
    Trash,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct LifecycleReservation {
    pub op: LifecycleOperation,
    pub generation: u64,
    pub at: Timestamp,
    /// Absent while user hooks run, since those outlive the process that started them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<ReservationOwner>,
}

/// The process behind a reservation, with the scope its PID is valid in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ReservationOwner {
    pub pid: u32,
    pub birth: ProcessBirthIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_namespace: Option<String>,
}

/// What the caller asked to keep or remove; the daemon fills the rest from config.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CleanupIntent {
    #[serde(default)]
    pub delete_worktree: bool,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub keep_container: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectScope {
    Global,
    Profile,
}

impl ProjectScope {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectScope::Global => "global",
            ProjectScope::Profile => "profile",
        }
    }
}

/// How far a session's `/mcp` credential reaches. `Inherit` defers to the next layer up and
/// is never an effective level.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum McpAccess {
    #[default]
    Inherit,
    Tree,
    Profile,
    Full,
}

impl McpAccess {
    pub fn is_inherit(&self) -> bool {
        matches!(self, McpAccess::Inherit)
    }

    /// `Tree` for `Inherit`: the level a chain of `Inherit` layers ends at.
    pub fn effective(self) -> McpAccess {
        match self {
            McpAccess::Inherit => McpAccess::Tree,
            other => other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            McpAccess::Inherit => "inherit",
            McpAccess::Tree => "tree",
            McpAccess::Profile => "profile",
            McpAccess::Full => "full",
        }
    }

    fn rank(self) -> u8 {
        match self {
            McpAccess::Inherit | McpAccess::Tree => 0,
            McpAccess::Profile => 1,
            McpAccess::Full => 2,
        }
    }

    /// The lower of the two levels, `Inherit` counting as `Tree`.
    pub fn min(self, other: McpAccess) -> McpAccess {
        if self.rank() <= other.rank() {
            self.effective()
        } else {
            other.effective()
        }
    }

    /// Whether `self` reaches at least as far as `other`.
    pub fn covers(self, other: McpAccess) -> bool {
        self.rank() >= other.rank()
    }
}

/// Per-project overrides for otherwise-global settings. Every field is
/// `None` when the project doesn't override that setting, so resolution
/// falls through to the global/profile default. Add a field here to make
/// a new global toggle project-overridable; existing call sites that
/// resolve overrides (`find_by_canonical_path`, `resolve_smart_rename_config`)
/// don't need to change shape, only the new call site that consults the
/// new field.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectOverrides {
    /// Overrides `worktree.enabled` (create-worktree-by-default) for new
    /// sessions launched against this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_enabled: Option<bool>,
    /// Overrides `session.smart_rename` (agent-driven auto-naming) for
    /// sessions launched against this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_rename: Option<bool>,
    /// Overrides `sandbox.enabled_by_default` (start in container by default)
    /// for new sessions launched against this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_enabled: Option<bool>,
    /// Overrides `session.default_tool` for new sessions started in this
    /// project, including suggested ones. `session.default_tool` is
    /// repo-denied, so this user-owned entry is how a project picks its agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tool: Option<String>,
    /// Overrides `mcp.access`: how far the `/mcp` credential of a session started in this
    /// project reaches. A session can still pin its own level.
    #[serde(default, skip_serializing_if = "McpAccess::is_inherit")]
    pub mcp_access: McpAccess,
    /// Plugin settings declared `per_project`, keyed by plugin id then setting key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_settings: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_toggles: McpToggles,
    #[serde(default, skip_serializing_if = "McpToolToggles::is_empty")]
    pub mcp_tool_toggles: McpToolToggles,
}

impl ProjectOverrides {
    pub fn is_empty(&self) -> bool {
        self.worktree_enabled.is_none()
            && self.smart_rename.is_none()
            && self.sandbox_enabled.is_none()
            && self.default_tool.is_none()
            && self.mcp_access.is_inherit()
            && self.plugin_settings.is_empty()
            && self.mcp_toggles.is_empty()
            && self.mcp_tool_toggles.is_empty()
    }

    /// Set (`Some`) or clear (`None`) one plugin setting, dropping emptied plugin entries.
    pub fn set_plugin_setting(
        &mut self,
        plugin_id: &str,
        key: &str,
        value: Option<serde_json::Value>,
    ) {
        match value {
            Some(value) => {
                self.plugin_settings
                    .entry(plugin_id.to_string())
                    .or_default()
                    .insert(key.to_string(), value);
            }
            None => {
                if let Some(settings) = self.plugin_settings.get_mut(plugin_id) {
                    settings.remove(key);
                    if settings.is_empty() {
                        self.plugin_settings.remove(plugin_id);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct ProjectPatch {
    /// Absent preserves the value; present None clears it.
    pub base_branch: Option<Option<String>>,
    pub pinned: Option<bool>,
    /// Absent preserves the override; present None restores inheritance.
    pub worktree_enabled: Option<Option<bool>>,
    pub smart_rename: Option<Option<bool>>,
    pub sandbox_enabled: Option<Option<bool>>,
    /// Absent preserves the override; present None restores inheritance.
    pub default_tool: Option<Option<String>>,
    /// Absent preserves the override; present `Inherit` restores inheritance.
    pub mcp_access: Option<McpAccess>,
    pub plugin_settings: BTreeMap<String, BTreeMap<String, Option<serde_json::Value>>>,
    pub mcp_toggles: BTreeMap<String, Option<bool>>,
}

impl Serialize for ProjectPatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Overrides<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            worktree_enabled: Option<&'a Option<bool>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            smart_rename: Option<&'a Option<bool>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            sandbox_enabled: Option<&'a Option<bool>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            default_tool: Option<&'a Option<String>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            mcp_access: Option<&'a McpAccess>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            plugin_settings: &'a BTreeMap<String, BTreeMap<String, Option<serde_json::Value>>>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            mcp_toggles: &'a BTreeMap<String, Option<bool>>,
        }
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            default_base_branch: Option<&'a Option<String>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            pinned: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            overrides: Option<Overrides<'a>>,
        }
        let overrides = (self.worktree_enabled.is_some()
            || self.smart_rename.is_some()
            || self.sandbox_enabled.is_some()
            || self.default_tool.is_some()
            || self.mcp_access.is_some()
            || !self.plugin_settings.is_empty()
            || !self.mcp_toggles.is_empty())
        .then_some(Overrides {
            worktree_enabled: self.worktree_enabled.as_ref(),
            smart_rename: self.smart_rename.as_ref(),
            sandbox_enabled: self.sandbox_enabled.as_ref(),
            default_tool: self.default_tool.as_ref(),
            mcp_access: self.mcp_access.as_ref(),
            plugin_settings: &self.plugin_settings,
            mcp_toggles: &self.mcp_toggles,
        });
        Body {
            default_base_branch: self.base_branch.as_ref(),
            pinned: self.pinned,
            overrides,
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<Timestamp>,
    /// Hides the group and every session under it, later ones included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_at: Option<Timestamp>,
    #[serde(skip)]
    pub children: Vec<Group>,
}

impl Group {
    pub fn new(name: &str, path: &str) -> Self {
        Self {
            name: name.to_string(),
            path: path.to_string(),
            collapsed: false,
            archived_at: None,
            hidden_at: None,
            children: Vec::new(),
        }
    }

    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }
}

/// Per-session smart-rename state surfaced to the dashboard so the sidebar can show that a session
/// will be (or is being) auto-named.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SmartRenameState {
    #[default]
    Inactive,
    /// Eligible and still default-named: will auto-name on the next prompt.
    Pending,
    /// A one-shot title call is in flight for this session right now.
    Running,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RateLimitInfo {
    pub status: String,
    /// When the quota window clears, if the agent reported it.
    pub resets_at: Option<Timestamp>,
    pub kind: String,
}

impl RateLimitInfo {
    /// A park whose reporting `RateLimit` event was pruned: a limit with no reset time.
    pub fn undated() -> Self {
        Self {
            status: "limited".into(),
            resets_at: None,
            kind: "rate_limit".into(),
        }
    }
}

/// Why a prompt was parked, or why a session's server queue is still waiting.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum QueueReason {
    /// A running turn that cannot take this prompt: the agent is not
    /// steerable, or the prompt is a command that must run on its own.
    TurnActive,
    /// A cancel is pending on the running turn.
    Cancelling,
    /// A `/compact` is running.
    Compacting,
    /// No live worker, and not a case this POST would wake (idle dormancy or a
    /// rate-limit park).
    WorkerDown,
    /// The agent's proxy broke the `_meta.aoe` contract, so core discards its
    /// output, or the agent's connection ended (for example for want of a sign-in); the
    /// queue drains once a new connection assigns a session.
    IntegrationLost,
}

/// Lifecycle hook commands; each accepts a string or an array in TOML.
/// `on_create` failures abort creation; `on_launch` and `on_destroy` failures
/// only warn, and `on_destroy` runs before worktree/sandbox cleanup.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "string_or_vec"
    )]
    pub on_create: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "string_or_vec"
    )]
    pub on_launch: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "string_or_vec"
    )]
    pub on_destroy: Vec<String>,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        self.on_create.is_empty() && self.on_launch.is_empty() && self.on_destroy.is_empty()
    }
}

/// Session list sort order. Only `LastActivity` reacts to session state; the others hold rows still.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    /// The order the user arranged. Rows never moved sit on top, newest first.
    #[default]
    Custom,
    /// Creation time, newest on top.
    Newest,
    /// Waiting sessions first, then running ones, then latest use (accessed, went idle or created), most recent on top.
    LastActivity,
    Name,
}

impl SortOrder {
    pub fn label(self) -> &'static str {
        match self {
            SortOrder::Custom => "Custom",
            SortOrder::Newest => "Newest first",
            SortOrder::LastActivity => "Last activity",
            SortOrder::Name => "Name",
        }
    }

    /// Letter that selects this order in the sort picker.
    pub fn mnemonic(self) -> char {
        match self {
            SortOrder::Custom => 'c',
            SortOrder::Newest => 'n',
            SortOrder::LastActivity => 'l',
            SortOrder::Name => 'a',
        }
    }
}

/// Session list grouping mode
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GroupByMode {
    /// Repository headers, with the user's Groups nested inside each.
    #[default]
    Project,
    /// The user's own Groups, across repositories.
    Group,
}

impl GroupByMode {
    pub fn label(self) -> &'static str {
        match self {
            GroupByMode::Project => "Repository",
            GroupByMode::Group => "Groups",
        }
    }

    /// Letter that selects this mode in the group-by picker.
    pub fn mnemonic(self) -> char {
        match self {
            GroupByMode::Project => 'p',
            GroupByMode::Group => 'g',
        }
    }
}

/// The kind of Client that sent a Daemon write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Tui,
    Web,
}

/// The one grouping and sort the Daemon owns. Clients read it from the runtime snapshot
/// and change it through `PATCH /api/sidebar-view`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SidebarView {
    pub group_by: GroupByMode,
    pub sort: SortOrder,
    /// The kind of Client that last changed the grouping or the sort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<ClientKind>,
    /// Label of the plugin sort a web dashboard applies in place of `sort`, which only
    /// browsers can run; other Clients keep `sort`. Held in Daemon memory only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_plugin_sort: Option<String>,
}

/// Deserialize a field as either a single string or a Vec of strings.
/// Allows `key = "value"` as shorthand for `key = ["value"]` in TOML.
pub fn string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: de::Deserializer<'de>,
{
    struct Visitor;

    impl<'de> de::Visitor<'de> for Visitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string or array of strings")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<String>, E> {
            Ok(vec![value.to_string()])
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<String>, A::Error> {
            let mut vec = Vec::new();
            while let Some(val) = seq.next_element()? {
                vec.push(val);
            }
            Ok(vec)
        }
    }

    deserializer.deserialize_any(Visitor)
}

/// Explicit user intent. The selection token is not Native authority.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionRecoveryAction {
    Same,
    Fresh,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct SessionRecoveryRequest {
    pub action: SessionRecoveryAction,
    pub expected: String,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SessionRecoveryReason {
    OperationFailed,
    ChannelUnavailable,
    ProbeFailed,
    IdentityUnattested,
    RuntimeExited,
    ObservationUnknown,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub struct RecoveryActions {
    pub attach: bool,
    pub retry_operation: bool,
    pub restart_same: bool,
    pub stop: bool,
    pub fresh: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct SessionRecovery {
    pub reason: SessionRecoveryReason,
    pub diagnostic: String,
    pub evidence: Option<OperationErrorEvidence>,
    pub runtime: RuntimeEvidence,
    pub work_in_progress: bool,
    pub uncertainty: Option<String>,
    pub guidance: std::borrow::Cow<'static, str>,
    pub actions: RecoveryActions,
    pub expected: String,
    // Selection tied to the observed physical pane or a ready native runner.
    pub observe_expected: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_patch_serializes_mcp_toggle_sets_and_clears() {
        let patch = ProjectPatch {
            mcp_toggles: [
                ("docs".to_string(), Some(false)),
                ("gone".to_string(), None),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            serde_json::json!({"overrides": {"mcp_toggles": {"docs": false, "gone": null}}})
        );
    }
}
