//! `AcpState`: the structured view session state, folded from `Event`s by a single writer.

use crate::daemon::PromptAttachmentRef;
use crate::session::Status;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::approvals::{Approval, ApprovalDecision, Nonce};
use super::elicitations::{Elicitation, ElicitationAnswer, ElicitationOutcome};

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AcpSessionId(pub String);

/// Which backend agent is running this session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentName(pub String);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub title: String,
    pub detail: Option<String>,
    pub status: PlanStepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Done,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub plan_id: String,
    pub version: u32,
    pub steps: Vec<PlanStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Todo {
    pub id: String,
    pub text: String,
    pub completed: bool,
}

/// Ends an `args_preview` that was cut at the ingest cap.
pub(crate) const ARGS_CUT_MARKER: &str = "\u{2026}[truncated]";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// ACP `ToolKind`, lowercased.
    #[serde(default)]
    pub kind: String,
    /// Capped at 16 KB at ingest, control chars stripped.
    pub args_preview: String,
    /// The `prompt` argument in full, set only when `args_preview` was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    pub started_at: Timestamp,
    /// The sub-agent `Task` call this call runs under, from `_meta.claudeCode.parentToolUseId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_recall: Option<MemoryRecall>,
    /// File diffs attached via ACP `ToolCallContent::Diff`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<DiffPreview>,
}

/// Structured payload for a `memory_recall` tool call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryRecall {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesized_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffPreview {
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    pub created_at: Timestamp,
}

/// One renderable block of a tool call's completion, bridged from ACP `ToolCallContent`.
/// Binary `data` fields carry base64.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolOutputBlock {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
    Audio {
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
    },
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThinkingSignal {
    pub started_at: Timestamp,
}

pub use aoe_daemon_client::RateLimitInfo;
/// Maximum length of a standalone quota notice.
pub(super) const AGENT_TEXT_MAX_CHARS: usize = 200;

/// Recognize a provider quota notice without interpreting its reset time.
pub(crate) fn rate_limit_from_agent_text(text: &str) -> Option<RateLimitInfo> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') || text.chars().count() > AGENT_TEXT_MAX_CHARS {
        return None;
    }
    let lower = text.to_lowercase().replace('\u{2019}', "'");
    let clause = lower
        .split(['·', '∙', '|'])
        .next()
        .unwrap_or_default()
        .trim();
    const WINDOWS: [&str; 8] = [
        "5-hour",
        "five-hour",
        "session",
        "daily",
        "weekly",
        "monthly",
        "usage",
        "opus",
    ];
    let named_window = clause
        .strip_prefix("you've hit your")
        .and_then(|rest| rest.strip_suffix("limit"))
        .is_some_and(|name| name.split_whitespace().all(|word| WINDOWS.contains(&word)));
    let matched = named_window
        || matches!(
            clause,
            "usage limit reached" | "claude usage limit reached" | "claude ai usage limit reached"
        );
    matched.then(|| RateLimitInfo {
        status: text.to_string(),
        resets_at: None,
        kind: "rate_limit".into(),
    })
}

/// A live advisory the agent pushed outside the turn flow (approaching a rate
/// limit, a model fallback), per the ACP session-notices extension. Each
/// surface derives its own tone from the raw `severity` string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionNotice {
    /// Minted from the event seq, so a client keys its local dismissal on it.
    pub id: String,
    pub severity: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Key of the notice a `neutral_boot` fallback posts; it lasts as long as the degraded session.
pub const PROXY_DEGRADED_NOTICE_KEY: &str = "proxy-degraded";

/// Key of the notice that reports installing aoe's pinned adapter at a Session start.
pub const ADAPTER_SETUP_NOTICE_KEY: &str = "adapter-setup";

/// A keyed notice keeps one id across updates; others are minted from the seq.
pub fn notice_id(key: Option<&str>, seq: u64) -> String {
    match key {
        Some(key) => format!("notice-{key}"),
        None => format!("notice-{seq}"),
    }
}

/// Snapshot of the most recent ACP agent handoff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSwitchInfo {
    pub from: String,
    pub to: String,
    pub reason: String,
    pub switched_at: Timestamp,
}

/// The agent's last-reported context-window usage and cumulative cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionUsage {
    pub used: u64,
    pub size: u64,
    #[serde(default)]
    pub cost: Option<UsageCost>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageCost {
    pub amount: f64,
    /// ISO 4217 code.
    pub currency: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionMode {
    #[default]
    Default,
    Plan,
    AcceptEdits,
    BypassPermissions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// Title of the tool call the adapter opens for `/compact`; newer adapters emit
/// it instead of the `Compacting...` text chunk.
const COMPACT_TOOL_NAME: &str = "Compact conversation";

/// Agent-to-client notification carrying the agent's own auth identity.
pub const AUTH_STATUS_UPDATE_METHOD: &str = "_auth/status_update";

/// Which auth identity the agent process resolved for itself. An interim
/// `_meta` extension, so an unrecognised kind still renders from `label`
/// rather than dropping the whole report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatusKind {
    Account,
    ApiKey,
    Gateway,
    External,
    /// The agent knows it is logged out. Distinct from never reporting.
    None,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthStatusAccount {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// Vendor plan string, not normalised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

/// The agent's own `_auth/status_update` payload. The upstream `vendor` bag is
/// deliberately not kept: nothing reads it, and it would persist unbounded
/// third-party data into the session log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthStatus {
    pub kind: AuthStatusKind,
    /// Usable as a UI string on its own ("Claude Max", "Anthropic API key").
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AuthStatusAccount>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub accepts_input: bool,
    /// Argument hint the agent advertises, e.g. `[reconnect|enable|disable]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
}

/// The `Other` category claude-agent-acp uses for Fast mode and Ultracode.
pub const MODEL_CONFIG_CATEGORY: &str = "model_config";

/// Semantic category of an ACP `SessionConfigOption`; unknown values round-trip as `Other`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigOptionCategory {
    Mode,
    Model,
    ThoughtLevel,
    #[serde(untagged)]
    Other(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigOptionChoice {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One ACP `SessionConfigOption` selector.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigOptionDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub category: ConfigOptionCategory,
    pub current_value: String,
    pub options: Vec<ConfigOptionChoice>,
}

impl ConfigOptionDescriptor {
    /// A `model_config` option whose only choices are `on` and `off`.
    pub fn is_model_config_toggle(&self) -> bool {
        let mut values: Vec<&str> = self.options.iter().map(|o| o.value.as_str()).collect();
        values.sort_unstable();
        self.category == ConfigOptionCategory::Other(MODEL_CONFIG_CATEGORY.into())
            && values == ["off", "on"]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigOptionSwitchFailure {
    pub config_id: String,
    pub value: String,
    pub reason: String,
}

/// A startup failure aoe has diagnosed; clients branch on it instead of the message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartupCause {
    /// The sandboxed Session's container no longer exists, so a respawn can't reach it.
    ContainerMissing,
    /// The launch waits for the sandbox login. `tool`, `command` and `profile` are what its
    /// `aoe sandbox login` needs: the session's tool and profile and, only when it matters,
    /// its command.
    SandboxLoginRequired {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    /// The container runtime cannot run the sandbox login; the setting or the runtime has to change.
    SandboxLoginUnsupported,
    /// aoe could not install its pinned copy of the adapter.
    AdapterSetupFailed { adapter: String },
    /// The agent CLI the adapter drives, named by `agent`, isn't installed where the Daemon runs.
    AgentCliMissing { agent: String },
    /// aoe's copy of `adapter` can't start until the user acts on `reason`.
    AdapterUnavailable {
        adapter: String,
        reason: AdapterUnavailable,
    },
    /// A cause a newer daemon wrote that this reader does not know.
    #[serde(other)]
    Unknown,
}

/// Why a pinned adapter can't start without a step from the user.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdapterUnavailable {
    /// Not installed, and `acp.auto_install_adapters` is off.
    AutoInstallOff,
    /// Missing from `AOE_ACP_ADAPTERS_DIR`, which replaces aoe's installs.
    NotInAdaptersDir,
    /// The Node aoe found can't run its sources.
    NodeTooOld,
    /// `AOE_ACP_NODE` names a Node too old to run its sources.
    NodeOverrideTooOld,
    #[serde(other)]
    Unknown,
}

impl StartupCause {
    /// How to fix this cause, usually a command, if aoe knows one.
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::SandboxLoginRequired {
                tool: Some(tool),
                command,
                profile,
            } => Some(crate::session::sandbox_login_command(
                profile.as_deref(),
                tool,
                command.as_deref(),
            )),
            Self::AdapterSetupFailed { adapter } => Some(format!(
                "Retry; if it fails again, run `aoe acp doctor --fix --adapter {adapter}`"
            )),
            Self::AgentCliMissing { agent } => Some(format!("Install {agent}, then Retry")),
            Self::AdapterUnavailable { adapter, reason } => match reason {
                AdapterUnavailable::AutoInstallOff | AdapterUnavailable::NodeTooOld => Some(
                    format!("Run `aoe acp doctor --fix --adapter {adapter}`, then Retry"),
                ),
                AdapterUnavailable::NotInAdaptersDir => Some(format!(
                    "Add `{adapter}` to AOE_ACP_ADAPTERS_DIR, then Retry"
                )),
                AdapterUnavailable::NodeOverrideTooOld => {
                    Some("Point AOE_ACP_NODE at a newer Node or unset it, then Retry".into())
                }
                AdapterUnavailable::Unknown => None,
            },
            Self::SandboxLoginRequired { tool: None, .. }
            | Self::ContainerMissing
            | Self::SandboxLoginUnsupported
            | Self::Unknown => None,
        }
    }
}

impl Event {
    /// An [`Event::AgentStartupError`] with no diagnosed cause.
    pub fn startup_error(message: impl Into<String>) -> Self {
        Self::AgentStartupError {
            message: message.into(),
            cause: None,
        }
    }
}

/// Why aoe refused a session whose adapter failed the compatibility check
/// after `initialize`. `auto_install` means "Update & restart" can fix it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartupErrorDetail {
    IncompatibleAgentVersion {
        package_name: String,
        installed: String,
        required: String,
        install_command: String,
        #[serde(default)]
        auto_install: bool,
    },
    MissingAgentInfo {
        expected_package: String,
        install_command: String,
        #[serde(default)]
        auto_install: bool,
    },
    MismatchedAgentName {
        expected: String,
        received: String,
        install_command: String,
        #[serde(default)]
        auto_install: bool,
    },
    UnparseableAgentVersion {
        package_name: String,
        raw_version: String,
        required: String,
        install_command: String,
        #[serde(default)]
        auto_install: bool,
    },
    UnsupportedProtocolVersion {
        expected: String,
        received: String,
        /// Set only for an adapter older than aoe's protocol, the one side updating the adapter fixes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        install_command: Option<String>,
    },
    /// The adapter's proxy sent a `_meta.aoe.proxy` hello core cannot accept.
    InvalidProxyHello { reason: String },
}

/// Why a proxied session's integration was lost mid-session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrationLostReason {
    /// A `_meta.aoe` frame broke the contract.
    ContractViolation { detail: String },
    /// Too many frames waited on an adapter sequence that never arrived.
    HoldOverflow,
    /// The proxy held more leases than any real agent does.
    LeaseOverflow,
    /// The proxy, or the agent behind it, exited after its hello.
    ProxyExited,
}

/// Lifecycle status of an async background sub-agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundAgentStatus {
    Running,
    /// No transcript growth for the idle window.
    Stalled,
    /// A subagent session is blocked on the user (RFD `requires_action`).
    RequiresAction,
    /// The agent cannot say what the subagent is doing (RFD `unknown`).
    Unknown,
    Completed,
    /// Cancelled before it finished.
    Stopped,
    /// The parent session ended before the agent finished.
    Detached,
    /// The transcript could not be read or parsed.
    Error,
}

impl BackgroundAgentStatus {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Stopped | Self::Detached | Self::Error
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskLaunch {
    pub task_id: String,
    pub tool_call_id: Option<String>,
    pub workflow: Option<WorkflowLaunch>,
    /// What the log already recorded for the workflow's agents, so a resumed
    /// journal read neither repeats nor misses an event.
    pub workflow_agents: WorkflowAgents,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowAgents {
    pub launched: std::collections::HashSet<String>,
    pub completed: std::collections::HashSet<String>,
}

/// A Claude `Workflow` run, from its launch result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowLaunch {
    pub run_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Host directory holding the run's journal and agent transcripts.
    /// Stripped before any client-facing frame, like
    /// `BackgroundAgentLaunched::output_file`.
    #[serde(default)]
    pub transcript_dir: String,
}

/// A workflow run of the session, kept like `background_agents` so a client
/// whose replay window misses its launch or finish still ties the task to its
/// tool call and end time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRunRecord {
    pub task_id: String,
    pub tool_call_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Closed by its task's finish, or by a later start reusing the task id.
    #[serde(default)]
    pub finished: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
}

/// Progress a `_meta.aoe` workflow run reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// An open workflow run a `_meta.aoe` primitive reported, with its latest
/// progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleRunRecord {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<WorkflowProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
}

/// The latest `ScheduleWakeup`; a client hides it once `at` has passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWakeup {
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// An armed `Monitor`, until the user takes over or the work it fired ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedMonitor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A tool call ran since arming, so the next `Stopped` ends the monitor.
    #[serde(skip)]
    worked: bool,
}

/// Finished background tasks, and finished background agents, kept for the
/// Background panel's Recent group.
pub const MAX_FINISHED_BACKGROUND_TASKS: usize = 20;

/// How a background task stands. Everything but `Running` is terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Stopped,
    Killed,
}

/// A Bash `run_in_background` task or a workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTaskRecord {
    pub task_id: String,
    /// The Bash command, or the workflow's name.
    pub command: String,
    pub status: BackgroundTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    /// A workflow run's task, not a shell command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workflow: bool,
}

/// The workflow run and phase a background sub-agent belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRef {
    pub run_id: String,
    pub name: String,
    pub phase: String,
}

/// Work state of a subagent session, from the ACP subagents RFD snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    Running,
    RequiresAction,
    /// Ready for another prompt; `SubagentRecord::stop_reason` says why.
    Idle,
    /// Also the state before the agent has reported one.
    #[default]
    Unknown,
}

impl SubagentState {
    /// Still working: it holds its parent busy until it idles.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::RequiresAction)
    }
}

/// One subagent session announced by its parent. The event carries the whole
/// merged snapshot, so replay is last-write-wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub session_id: String,
    pub parent_session_id: String,
    /// The card for the delegation message that launched it (its message id).
    /// Unset renders the child in a flat roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub state: SubagentState,
    /// Open string: the RFD reserves values for future stop reasons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// The error message an `error` stop carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether `session/cancel` may target this child.
    #[serde(default)]
    pub cancel_capable: bool,
    /// Read-only: the child's own model selector, never set by aoe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Launched in the background: its card stays open until it goes idle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Number of runs: 1 is the first, each later idle -> active transition adds one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One tool call a background sub-agent made, parsed from its transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundAgentTool {
    /// The transcript's `tool_use` id, a stable key while the list grows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    /// Short label from the tool input (command, file path, pattern).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `None` while running, then whether it succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Transcript timestamp of the call; `None` when the line carried none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    /// Transcript timestamp of the matching result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
}

/// One async background sub-agent, built up from `BackgroundAgent*` events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundAgentRecord {
    pub agent_id: String,
    /// The parent `Task` tool call that launched this agent.
    pub tool_call_id: String,
    pub description: String,
    pub prompt: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowRef>,
    pub status: BackgroundAgentStatus,
    pub started_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    #[serde(default)]
    pub tool_count: u32,
    #[serde(default)]
    pub tools: Vec<BackgroundAgentTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// Preview of the most recent assistant text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_text: Option<String>,
    /// The terminal assistant message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Non-fatal note, e.g. an unrecognized transcript format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// What the main turn is doing for the sidebar. Kept apart from `turn_active`,
/// which dispatch reads and which must not follow display-only signals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SidebarPhase {
    #[default]
    Idle,
    Active,
    Waiting,
    Error,
    PromptFailed,
    PromptFailedDisconnected,
}

impl SidebarPhase {
    fn is_error(self) -> bool {
        matches!(
            self,
            Self::Error | Self::PromptFailed | Self::PromptFailedDisconnected
        )
    }
}

/// One turn of one worker: the worker's lifecycle epoch and a per-turn ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnIdentity {
    pub generation: u64,
    pub ordinal: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcpState {
    pub session_id: AcpSessionId,
    pub agent: AgentName,
    pub model: Option<String>,
    pub mode: SessionMode,

    pub current_plan: Option<Plan>,
    pub todos: Vec<Todo>,
    pub in_flight_tool: Option<ToolCall>,
    pub pending_approvals: Vec<Approval>,
    #[serde(default)]
    pub pending_elicitations: Vec<Elicitation>,
    #[serde(default)]
    pub recent_diffs: Vec<DiffPreview>,
    pub thinking: Option<ThinkingSignal>,
    pub rate_limit: Option<RateLimitInfo>,
    #[serde(default)]
    pub usage: Option<SessionUsage>,
    #[serde(default)]
    pub available_commands: Vec<AvailableCommand>,
    /// Modes the adapter advertised; adapter-scoped, so they survive `/clear`.
    #[serde(default)]
    pub available_modes: Vec<ModeInfo>,
    #[serde(default)]
    pub current_mode_id: Option<String>,
    /// Identity the adapter reported for itself. `None` means it never
    /// reported, which the UI shows as nothing rather than as logged out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_status: Option<AuthStatus>,
    #[serde(default)]
    pub last_agent_switch: Option<AgentSwitchInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_error: Option<StartupErrorDetail>,
    /// The diagnostic message stays in the event/transcript, independently of liveness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_error: Option<crate::session::OperationErrorEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_lost: Option<IntegrationLostReason>,
    /// Full snapshot of the adapter's per-session selectors.
    #[serde(default)]
    pub config_options: Vec<ConfigOptionDescriptor>,
    /// Notice for the most recent rejected `session/set_config_option`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_option_switch_failed: Option<ConfigOptionSwitchFailure>,
    /// Undismissed advisories for the current turn; the next prompt clears them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_notices: Vec<SessionNotice>,
    #[serde(default)]
    pub background_agents: Vec<BackgroundAgentRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentRecord>,
    /// Background tasks that are not sub-agents, running and recently
    /// finished, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_tasks: Vec<BackgroundTaskRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflow_runs: Vec<WorkflowRunRecord>,
    /// Open workflow runs reported through `_meta.aoe`, not a Claude `Workflow`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lifecycle_runs: Vec<LifecycleRunRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_wakeup: Option<PendingWakeup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub armed_monitor: Option<ArmedMonitor>,

    /// Whether the main turn is in flight. Dispatch (`acp::dispatch::decide`)
    /// and the queue drain gate on this directly, so it tracks only the main
    /// turn, never a background sub-agent; display signals combine it with
    /// `has_active_background_agent()`.
    #[serde(default)]
    pub turn_active: bool,
    /// Sidebar projection input. Off the wire; a checkpoint persists it.
    #[serde(skip)]
    pub sidebar_phase: SidebarPhase,
    /// A mid-turn prompt is injected into the running turn rather than queued.
    #[serde(default)]
    pub steering: bool,
    /// A cancel was requested and its terminal `Stopped` has not arrived.
    #[serde(default)]
    pub cancelling: bool,
    /// Seq of the running turn's `TurnStarted`: the token a conditional cancel
    /// names. A steered prompt does not change it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seq: Option<u64>,
    /// What `turn_seq` resolves to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_identity: Option<TurnIdentity>,
    /// A `/compact` is running; the adapter goes silent for minutes.
    #[serde(default)]
    pub compacting: bool,
    /// The adapter's `/compact` tool call, whose completion ends `compacting`.
    /// Held by id because a later update can retitle the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_tool_id: Option<String>,

    pub last_seq: u64,
    pub updated_at: Timestamp,
}

/// Version of a persisted fold checkpoint. Bump it whenever `apply_event`
/// semantics or `AcpState`'s fields change: a checkpoint from another version
/// is discarded and the log replayed from the start. Bump it too when
/// `AcpState::sidebar_status` changes, since boot trusts the stored status.
pub const FOLD_VERSION: u32 = 4;

/// A fold as persisted: `AcpState`'s wire form omits fields the fold needs.
#[derive(Serialize)]
struct CheckpointRef<'a> {
    state: &'a AcpState,
    sidebar_phase: SidebarPhase,
    armed_monitor_worked: bool,
}

#[derive(Deserialize)]
struct Checkpoint {
    state: AcpState,
    sidebar_phase: SidebarPhase,
    armed_monitor_worked: bool,
}

impl AcpState {
    /// The whole fold as JSON, for [`Self::from_checkpoint`].
    pub fn to_checkpoint(&self) -> serde_json::Result<String> {
        // Exhaustive, so a new field fails to compile here: make sure it
        // survives the round trip, then bump `FOLD_VERSION`.
        let AcpState {
            session_id: _,
            agent: _,
            model: _,
            mode: _,
            current_plan: _,
            todos: _,
            in_flight_tool: _,
            pending_approvals: _,
            pending_elicitations: _,
            recent_diffs: _,
            thinking: _,
            rate_limit: _,
            usage: _,
            available_commands: _,
            available_modes: _,
            current_mode_id: _,
            auth_status: _,
            last_agent_switch: _,
            startup_error: _,
            integration_lost: _,
            operation_error: _,
            config_options: _,
            config_option_switch_failed: _,
            session_notices: _,
            background_agents: _,
            subagents: _,
            background_tasks: _,
            workflow_runs: _,
            lifecycle_runs: _,
            pending_wakeup: _,
            armed_monitor,
            turn_active: _,
            sidebar_phase,
            steering: _,
            cancelling: _,
            turn_seq: _,
            turn_identity: _,
            compacting: _,
            compaction_tool_id: _,
            last_seq: _,
            updated_at: _,
        } = self;
        serde_json::to_string(&CheckpointRef {
            state: self,
            sidebar_phase: *sidebar_phase,
            armed_monitor_worked: armed_monitor.as_ref().is_some_and(|m| m.worked),
        })
    }

    pub fn from_checkpoint(json: &str) -> serde_json::Result<Self> {
        let Checkpoint {
            mut state,
            sidebar_phase,
            armed_monitor_worked,
        } = serde_json::from_str(json)?;
        state.sidebar_phase = sidebar_phase;
        if let Some(monitor) = state.armed_monitor.as_mut() {
            monitor.worked = armed_monitor_worked;
        }
        Ok(state)
    }
}

#[derive(Debug, Error)]
pub enum StateError {
    #[error("approval nonce {0:?} did not match any pending approval")]
    UnknownApprovalNonce(Nonce),
    #[error("approval nonce {0:?} already resolved")]
    ApprovalAlreadyResolved(Nonce),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffComment {
    pub id: String,
    /// Workspace member name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_name: Option<String>,
    pub file_path: String,
    /// `"old"` or `"new"`; a string so an unknown side cannot fail replay.
    pub side: String,
    pub start_line: u32,
    pub end_line: u32,
    pub body: String,
    pub captured_snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Terminal park reason once rate-limit auto-resume exhausts its redelivery budget.
pub(crate) const RATE_LIMIT_EXHAUSTED_RETRIES_REASON: &str = "rate_limit_exhausted_retries";

/// A state mutation, persisted verbatim in the event log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    PlanUpdated {
        plan: Plan,
    },
    /// The agent dropped plan `plan_id`; clears the strip only if it shows that plan.
    PlanRemoved {
        plan_id: String,
    },
    TodoListUpdated {
        todos: Vec<Todo>,
    },
    /// Legacy: agent-pushed `session_info_update` titles.
    SessionTitleSuggested {
        title: String,
    },
    ToolCallStarted {
        tool_call: ToolCall,
    },
    ToolCallCompleted {
        tool_call_id: String,
        is_error: bool,
        /// Concatenated text blocks of the final `ToolCallUpdate` content.
        #[serde(default)]
        content: String,
        /// Structured completion blocks (images, audio, resources, text).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        output: Vec<ToolOutputBlock>,
        #[serde(default = "crate::time::Timestamp::now")]
        completed_at: Timestamp,
        #[serde(default)]
        async_subagent: bool,
    },
    ToolCallContent {
        tool_call_id: String,
        content: String,
    },
    /// Late-arriving fields for an in-flight tool call.
    ToolCallUpdated {
        tool_call_id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        args_preview: Option<String>,
        /// The `prompt` argument in full when `args_preview` was cut.
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        started_at: Option<Timestamp>,
        /// Replaces the call's diffs when present (Codex sends them on updates).
        #[serde(default)]
        diffs: Option<Vec<DiffPreview>>,
    },
    ApprovalRequested {
        approval: Approval,
    },
    ApprovalResolved {
        nonce: Nonce,
        decision: ApprovalDecision,
    },
    /// The agent asked a structured question (`AskUserQuestion` via `elicitation/create`).
    ElicitationRequested {
        elicitation: Elicitation,
    },
    ElicitationResolved {
        nonce: Nonce,
        outcome: ElicitationOutcome,
        #[serde(default)]
        answers: Vec<ElicitationAnswer>,
    },
    DiffEmitted {
        diff: DiffPreview,
    },
    ThinkingStarted,
    ThinkingEnded,
    RateLimit {
        info: RateLimitInfo,
    },
    /// An ACP session notice: a live advisory, not conversation history.
    SessionNotice {
        /// Raw wire severity, so a future ACP level survives the log unchanged.
        severity: String,
        title: String,
        #[serde(default)]
        description: Option<String>,
        /// A later notice with the same key replaces this one in place.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Auto-resume breadcrumb; `manual` when the user pressed RESUME NOW.
    RateLimitAutoResumed {
        resets_at: Timestamp,
        #[serde(default)]
        manual: bool,
    },
    UsageUpdated {
        usage: SessionUsage,
    },
    ModeChanged {
        mode: SessionMode,
    },
    ModesAvailable {
        current_mode_id: String,
        modes: Vec<ModeInfo>,
    },
    CurrentModeChanged {
        current_mode_id: String,
    },
    ModeSwitchFailed {
        mode_id: String,
        reason: String,
    },
    AvailableCommandsUpdated {
        commands: Vec<AvailableCommand>,
    },
    ConfigOptionsUpdated {
        options: Vec<ConfigOptionDescriptor>,
    },
    ConfigOptionSwitchFailed {
        config_id: String,
        value: String,
        reason: String,
    },
    /// The agent reported which auth identity it runs under. `None` clears a
    /// report inherited from an earlier adapter process that this one cannot
    /// refresh; see `AcpState::auth_status`.
    AuthStatusUpdated {
        status: Option<AuthStatus>,
    },
    /// An ACP `session/update` payload with no typed variant yet.
    RawAgentUpdate {
        payload: serde_json::Value,
    },
    /// An async sub-agent (Claude `Task` with isAsync) was launched.
    BackgroundAgentLaunched {
        agent_id: String,
        tool_call_id: String,
        description: String,
        prompt: String,
        model: String,
        /// Local transcript path the daemon tails. Persisted so a daemon that
        /// restarts mid-run can re-tail a sub-agent that survived it; an event
        /// from before this field existed defaults to empty, which the resume
        /// sweep treats as untrackable and detaches. A host fs path, stripped
        /// before any client-facing frame (`protocol::strip_transcript_path`).
        #[serde(default)]
        output_file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow: Option<WorkflowRef>,
        started_at: Timestamp,
    },
    /// Throttled snapshot of a running background sub-agent.
    BackgroundAgentProgress {
        agent_id: String,
        status: BackgroundAgentStatus,
        tool_count: u32,
        #[serde(default)]
        tools: Vec<BackgroundAgentTool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_tool: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_text: Option<String>,
        at: Timestamp,
    },
    /// Terminal state for a background sub-agent.
    BackgroundAgentCompleted {
        agent_id: String,
        status: BackgroundAgentStatus,
        #[serde(default)]
        tools: Vec<BackgroundAgentTool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
        ended_at: Timestamp,
    },
    /// A subagent session was announced or its snapshot changed.
    SubagentUpdated {
        subagent: SubagentRecord,
        at: Timestamp,
    },
    /// A background task that is not a sub-agent (Bash `run_in_background`, or
    /// a `Workflow` run) started, from the tool result's `toolResponse`. Its
    /// end is read from the session transcript (`acp::task_transcript`).
    BackgroundTaskStarted {
        task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        /// The Bash command, or the workflow's name. A `_meta.aoe` task has
        /// none and is listed as a commandless shell row labelled with its id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow: Option<WorkflowLaunch>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<Timestamp>,
    },
    /// A background task reached a terminal state.
    BackgroundTaskFinished {
        task_id: String,
        /// `None` when nothing saw the end, so the task may still run, and in older logs.
        /// Clients show it as `Completed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<BackgroundTaskStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_at: Option<Timestamp>,
    },
    /// A prompt operation failed, possibly after transcript or tool output.
    /// This does not establish process death or invalidate conversation history.
    PromptRuntimeError {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<crate::session::OperationErrorEvidence>,
    },
    AgentMessageChunk {
        text: String,
        /// The ACP message this chunk belongs to; a change starts a new message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    /// Summarized model thinking. Never fed back as context.
    AgentThoughtChunk {
        text: String,
        /// The ACP message this chunk belongs to; a change starts a new thought.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    /// aoe sent `session/cancel` and armed the escalation watchdog.
    CancelRequested {
        escalates_at: Timestamp,
    },
    Stopped {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initiator: Option<String>,
    },
    /// The agent failed to spawn or never completed `initialize`.
    AgentStartupError {
        message: String,
        /// Set when aoe knows why, so clients never match `message` text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<StartupCause>,
    },
    /// `initialize` completed but the adapter failed the compatibility policy.
    IncompatibleAgent {
        detail: StartupErrorDetail,
    },
    /// A proxied agent broke the `_meta.aoe` contract mid-session; core stops
    /// interpreting its frames.
    IntegrationLost {
        reason: IntegrationLostReason,
    },
    UserPromptSent {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PromptAttachmentRef>,
        /// Client-minted id so a web client reconciles its optimistic row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_id: Option<String>,
        /// Ids of the other queued rows folded into this turn (queue drain or
        /// send-now), so a web client settles each of their optimistic rows.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        merged_prompt_ids: Vec<String>,
        /// True when the daemon queued this turn itself (a rate-limit resume
        /// continuation) rather than the user typing it just now. The
        /// transcript model skips rendering a row for it: the user already
        /// saw this text once, before the park. `#[serde(default)]` keeps
        /// pre-existing persisted events deserialising as non-synthesized.
        #[serde(default)]
        synthesized: bool,
        /// Id of the plugin that sent this through `sessions.message.send`; the
        /// text was not typed by the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_plugin: Option<String>,
        /// Id of the session that sent this over MCP.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_session: Option<String>,
        /// Where the prompt entered AoE. `Unknown` on events recorded before it existed.
        #[serde(
            default,
            skip_serializing_if = "crate::daemon::PromptOrigin::is_unknown"
        )]
        origin: crate::daemon::PromptOrigin,
    },
    PromptCapabilities {
        image: bool,
        audio: bool,
        embedded_context: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        load_session: Option<bool>,
        /// Whether the agent accepts `_session/steering` mid-turn prompts.
        #[serde(default)]
        steering: bool,
    },
    /// A "Send diff comments" submission; `assembled_markdown` is what the agent receives.
    #[serde(rename_all = "camelCase")]
    UserDiffCommentsPrompt {
        intro: String,
        outro: String,
        is_multi_repo: bool,
        comments: Vec<DiffComment>,
        assembled_markdown: String,
    },
    /// A prompt that did not run, carried back for a retry: it arrived while
    /// another `session/prompt` was in flight, or the agent answered it with
    /// an error.
    PromptRejected {
        reason: String,
        text: String,
        /// Refs to the prompt's stored attachments, resent with `text`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PromptAttachmentRef>,
    },
    /// Native ACP session id admitted by a successful new, load, fork, or
    /// resume. The server listener persists it on `Instance.acp_session_id` so
    /// the next spawn can `session/load`.
    AcpSessionAssigned {
        acp_session_id: String,
    },
    /// Native context continuity was lost or a fork could not be established.
    SessionContextReset {
        reason: String,
    },
    /// The agent called the Claude SDK's `ScheduleWakeup` tool.
    WakeupScheduled {
        at: Timestamp,
        reason: Option<String>,
        /// The call that asked for it. If that call fails, nothing was scheduled.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    /// The agent armed the Claude SDK's `Monitor` tool.
    MonitorArmed {
        description: Option<String>,
        /// How long the monitor can last: 0 for a background command tracked as a
        /// task, `None` when nothing tells.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// The `Monitor` call that asked for it. If that call fails, nothing was armed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    /// The conversation was cleared (`/clear` or a driven reset).
    SessionCleared,
    /// `/compact` started; the adapter goes silent while it summarizes.
    ConversationCompactionStarted,
    /// `/compact` replaced the model's context with a summary.
    ConversationCompacted,
    /// A compaction ended without replacing the context.
    ConversationCompactionFailed,
    /// The summary the agent retained when compacting, after its
    /// `ConversationCompacted`. A later one for the same compaction replaces
    /// it; empty `text` clears it.
    ConversationCompactionSummary {
        compaction_id: String,
        text: String,
    },
    AgentSwitched {
        from: String,
        to: String,
        reason: String,
    },
    /// An aoe-generated recap of the conversation so far.
    ConversationSummary {
        text: String,
        summarized_until_seq: u64,
    },
    /// A `_meta.aoe` workflow run started; a repeat for an open run is a
    /// lease renewal.
    WorkflowRunStarted {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<Timestamp>,
    },
    WorkflowRunProgress {
        run_id: String,
        progress: WorkflowProgress,
    },
    WorkflowRunFinished {
        run_id: String,
    },
    /// A turn began, whoever started it. Its seq is the token for cancelling
    /// exactly that turn.
    TurnStarted {
        generation: u64,
        ordinal: u64,
    },
}

impl AcpState {
    const MAX_RECENT_DIFFS: usize = 16;
    /// A chatty turn must not push the banner past the strip's useful height.
    const MAX_SESSION_NOTICES: usize = 3;

    pub fn new(session_id: AcpSessionId, agent: AgentName, model: Option<String>) -> Self {
        Self {
            session_id,
            agent,
            model,
            updated_at: Timestamp::now(),
            ..Self::default()
        }
    }

    /// Whether any background sub-agent, subagent session or task is still in
    /// flight. Agents are keyed on `ended_at`, not `status`: a terminal
    /// `BackgroundAgentCompleted` can carry `status: Stalled` (the tailer's
    /// abort timeout gives up without a clean `end_turn`), and that record is
    /// done like any other (#4001).
    pub fn has_active_background_agent(&self) -> bool {
        self.background_tasks
            .iter()
            .any(|t| t.status == BackgroundTaskStatus::Running)
            || !self.lifecycle_runs.is_empty()
            || self.background_agents.iter().any(|a| a.ended_at.is_none())
            || self.subagents.iter().any(|s| s.state.is_active())
    }

    /// Task ids can be reused, so only the run still open on `task_id` closes.
    fn close_workflow_run(&mut self, task_id: &str, ended_at: Option<Timestamp>) {
        if let Some(run) = self
            .workflow_runs
            .iter_mut()
            .find(|run| run.task_id == task_id && !run.finished)
        {
            run.finished = true;
            run.ended_at = ended_at;
        }
    }

    /// Queue delivery ignores background work, but never overlaps a foreground turn.
    pub fn accepts_queue_drain(&self) -> bool {
        !self.turn_active
            && matches!(
                self.sidebar_phase,
                SidebarPhase::Idle | SidebarPhase::PromptFailed
            )
            && !self.cancelling
            && !self.has_pending_request()
            && !self.compacting
    }

    /// The sidebar status this state implies. A live background agent keeps
    /// the row `Running` between main turns.
    // A change to this fold's semantics needs a FOLD_VERSION bump.
    pub fn sidebar_status(&self) -> Status {
        match self.sidebar_phase {
            SidebarPhase::Error
            | SidebarPhase::PromptFailed
            | SidebarPhase::PromptFailedDisconnected => Status::Error,
            SidebarPhase::Waiting => Status::Waiting,
            // Subagent and late parent events re-arm `Active` while a question is open.
            SidebarPhase::Active if self.has_pending_request() => Status::Waiting,
            SidebarPhase::Active => Status::Running,
            SidebarPhase::Idle if self.has_active_background_agent() => Status::Running,
            SidebarPhase::Idle => Status::Idle,
        }
    }

    pub(crate) fn prompt_failed(&self) -> bool {
        matches!(
            self.sidebar_phase,
            SidebarPhase::PromptFailed | SidebarPhase::PromptFailedDisconnected
        )
    }

    fn has_pending_request(&self) -> bool {
        !self.pending_approvals.is_empty() || !self.pending_elicitations.is_empty()
    }

    // A change to this fold's semantics needs a FOLD_VERSION bump.
    pub fn apply_event(&mut self, seq: u64, event: Event) -> Result<u64, StateError> {
        match event {
            Event::PlanUpdated { plan } => self.current_plan = Some(plan),
            Event::PlanRemoved { plan_id } => {
                if self
                    .current_plan
                    .as_ref()
                    .is_some_and(|plan| plan.plan_id == plan_id)
                {
                    self.current_plan = None;
                }
            }
            Event::TodoListUpdated { todos } => self.todos = todos,
            Event::ToolCallStarted { tool_call } => {
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
                self.start_tool_call(tool_call)
            }
            Event::ToolCallCompleted { tool_call_id, .. } => {
                if self
                    .in_flight_tool
                    .as_ref()
                    .is_some_and(|t| t.id == tool_call_id)
                {
                    self.in_flight_tool = None;
                }
                if self.compaction_tool_id.as_ref() == Some(&tool_call_id) {
                    self.compaction_tool_id = None;
                    self.compacting = false;
                }
            }
            Event::ToolCallUpdated {
                tool_call_id,
                title,
                args_preview,
                prompt,
                started_at,
                diffs,
            } => {
                if let Some(tool) = self
                    .in_flight_tool
                    .as_mut()
                    .filter(|t| t.id == tool_call_id)
                {
                    if let Some(title) = title {
                        tool.name = title;
                    }
                    if let Some(args_preview) = args_preview {
                        // An uncut preview means the prompt is no longer oversized; a cut
                        // one with no prompt is a deduplicated repeat of the stored prompt.
                        if prompt.is_some() || !args_preview.ends_with(ARGS_CUT_MARKER) {
                            tool.prompt = prompt;
                        }
                        tool.args_preview = args_preview;
                    }
                    if let Some(started_at) = started_at {
                        tool.started_at = started_at;
                    }
                    if let Some(diffs) = diffs {
                        tool.diffs = diffs;
                    }
                }
            }
            Event::ApprovalRequested { approval } => {
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Waiting;
                }
                self.pending_approvals.push(approval)
            }
            Event::ApprovalResolved { nonce, .. } => {
                let pos = self
                    .pending_approvals
                    .iter()
                    .position(|a| a.nonce == nonce)
                    .ok_or_else(|| StateError::UnknownApprovalNonce(nonce.clone()))?;
                if self.pending_approvals.remove(pos).resolved.is_some() {
                    return Err(StateError::ApprovalAlreadyResolved(nonce));
                }
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
            }
            Event::ElicitationRequested { elicitation } => {
                // The asking tool call is now waiting on the user, not running.
                if elicitation.tool_call_id.is_some()
                    && self.in_flight_tool.as_ref().map(|t| &t.id)
                        == elicitation.tool_call_id.as_ref()
                {
                    self.in_flight_tool = None;
                }
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Waiting;
                }
                self.pending_elicitations.push(elicitation)
            }
            Event::ElicitationResolved { nonce, .. } => {
                self.pending_elicitations.retain(|e| e.nonce != nonce);
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
            }
            Event::DiffEmitted { diff } => {
                self.recent_diffs.push(diff);
                let excess = self
                    .recent_diffs
                    .len()
                    .saturating_sub(Self::MAX_RECENT_DIFFS);
                self.recent_diffs.drain(..excess);
            }
            Event::ThinkingStarted | Event::AgentThoughtChunk { .. } => {
                if !self.prompt_failed() {
                    self.thinking = Some(ThinkingSignal {
                        started_at: Timestamp::now(),
                    });
                    self.turn_active = true;
                    self.sidebar_phase = SidebarPhase::Active;
                }
            }
            Event::ThinkingEnded => self.thinking = None,
            Event::RateLimit { info } => self.rate_limit = Some(info),
            Event::SessionNotice {
                severity,
                title,
                description,
                key,
            } => {
                let notice = SessionNotice {
                    id: notice_id(key.as_deref(), seq),
                    severity,
                    title,
                    description,
                };
                match self.session_notices.iter_mut().find(|n| n.id == notice.id) {
                    Some(existing) => *existing = notice,
                    None => self.session_notices.push(notice),
                }
                // The degraded-proxy banner outlives the cap: it stays true
                // until the proxy is back.
                let degraded = notice_id(Some(PROXY_DEGRADED_NOTICE_KEY), 0);
                while self.session_notices.len() > Self::MAX_SESSION_NOTICES {
                    match self.session_notices.iter().position(|n| n.id != degraded) {
                        Some(oldest) => self.session_notices.remove(oldest),
                        None => break,
                    };
                }
            }
            Event::UsageUpdated { usage } => self.usage = Some(usage),
            Event::ModeChanged { mode } => self.mode = mode,
            Event::ModesAvailable {
                current_mode_id,
                modes,
            } => {
                self.available_modes = modes;
                self.current_mode_id = Some(current_mode_id);
            }
            Event::CurrentModeChanged { current_mode_id } => {
                self.current_mode_id = Some(current_mode_id)
            }
            Event::AuthStatusUpdated { status } => self.auth_status = status,
            Event::AvailableCommandsUpdated { commands } => self.available_commands = commands,
            Event::ConfigOptionsUpdated { options } => {
                // The failed value is now current, so the notice is moot.
                let confirmed = self.config_option_switch_failed.as_ref().is_some_and(|f| {
                    options
                        .iter()
                        .find(|opt| opt.id == f.config_id)
                        .is_some_and(|opt| opt.current_value == f.value)
                });
                if confirmed {
                    self.config_option_switch_failed = None;
                }
                self.config_options = options;
            }
            Event::ConfigOptionSwitchFailed {
                config_id,
                value,
                reason,
            } => {
                self.config_option_switch_failed = Some(ConfigOptionSwitchFailure {
                    config_id,
                    value,
                    reason,
                });
            }
            Event::PromptRuntimeError { evidence, .. } => {
                self.operation_error = evidence;
                self.turn_active = false;
                self.cancelling = false;
                self.sidebar_phase = SidebarPhase::Error;
            }
            Event::AgentStartupError { .. } => {
                self.turn_active = false;
                self.clear_turn_token();
                self.cancelling = false;
                self.mark_connection_error();
            }
            Event::CancelRequested { .. } => self.cancelling = true,
            Event::Stopped { reason, .. } => self.end_turn(&reason),
            Event::IncompatibleAgent { detail } => {
                self.startup_error = Some(detail);
                self.mark_connection_error();
            }
            Event::IntegrationLost { reason } => {
                self.integration_lost = Some(reason);
                self.turn_active = false;
                self.clear_turn_token();
                self.cancelling = false;
                self.mark_connection_error();
            }
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. } => self.open_turn(),
            Event::PromptCapabilities { steering, .. } => self.steering = steering,
            Event::AcpSessionAssigned { .. } => {
                self.startup_error = None;
                self.integration_lost = None;
                self.rate_limit = None;
                // A degraded worker re-asserts the notice after assignment.
                let degraded = notice_id(Some(PROXY_DEGRADED_NOTICE_KEY), 0);
                // A failed install is stale once a start succeeds, even one another Session installed for.
                let setup = notice_id(Some(ADAPTER_SETUP_NOTICE_KEY), 0);
                self.session_notices
                    .retain(|n| n.id != degraded && !(n.id == setup && n.severity == "error"));
                if self.sidebar_phase == SidebarPhase::PromptFailedDisconnected {
                    self.sidebar_phase = SidebarPhase::PromptFailed;
                } else {
                    self.heal_sidebar_phase();
                }
            }
            Event::RateLimitAutoResumed { .. } => self.heal_sidebar_phase(),
            Event::SessionContextReset { .. } => {
                self.lifecycle_runs.clear();
                self.pending_wakeup = None;
                self.armed_monitor = None;
                self.usage = None;
            }
            // Clears the conversation; adapter-scoped commands, modes and
            // selectors are never re-announced, so they stay.
            Event::SessionCleared => {
                self.lifecycle_runs.clear();
                self.pending_wakeup = None;
                self.armed_monitor = None;
                self.usage = None;
                self.operation_error = None;
                self.clear_failed_prompt();
                self.current_plan = None;
                self.mode = SessionMode::Default;
                self.pending_approvals = Vec::new();
                self.pending_elicitations = Vec::new();
            }
            Event::ConversationCompactionStarted => self.compacting = true,
            Event::ConversationCompacted => {
                self.compacting = false;
                self.usage = None;
            }
            Event::ConversationCompactionFailed => {
                self.compacting = false;
                self.compaction_tool_id = None;
            }
            Event::PromptRejected { .. } => self.turn_active = false,
            Event::AgentSwitched { from, to, reason } => self.switch_agent(from, to, reason),
            Event::BackgroundAgentLaunched {
                agent_id,
                tool_call_id,
                description,
                prompt,
                model,
                output_file: _,
                workflow,
                started_at,
            } => {
                let mut record = BackgroundAgentRecord {
                    agent_id,
                    tool_call_id,
                    description,
                    prompt,
                    model,
                    workflow,
                    status: BackgroundAgentStatus::Running,
                    started_at,
                    ended_at: None,
                    tool_count: 0,
                    tools: Vec::new(),
                    last_tool: None,
                    last_text: None,
                    result: None,
                    warning: None,
                };
                // A child's snapshot may predate the launch event.
                if let Some(child) = self.subagents.iter().find(|s| {
                    s.parent_tool_call_id.as_deref() == Some(record.tool_call_id.as_str())
                }) {
                    record.reconcile(child, started_at);
                }
                self.launch_background_agent(record);
            }
            Event::BackgroundAgentProgress {
                agent_id,
                status,
                tool_count,
                tools,
                last_tool,
                last_text,
                ..
            } => {
                // A terminal record never reopens. `ended_at` is part of the
                // guard because the tailer's abort timeout closes a record
                // with the non-terminal `Stalled` status.
                if let Some(a) = self
                    .background_agent(&agent_id)
                    .filter(|a| a.ended_at.is_none() && !a.status.is_terminal())
                {
                    a.status = status;
                    a.tool_count = tool_count;
                    replace_if_some(&mut a.last_tool, last_tool);
                    replace_if_some(&mut a.last_text, last_text);
                    if !tools.is_empty() {
                        a.tools = tools;
                    }
                }
            }
            Event::BackgroundAgentCompleted {
                agent_id,
                status,
                tools,
                result,
                warning,
                ended_at,
            } => {
                if let Some(a) = self.background_agent(&agent_id) {
                    a.status = status;
                    a.ended_at = Some(ended_at);
                    replace_if_some(&mut a.result, result);
                    replace_if_some(&mut a.warning, warning);
                    if !tools.is_empty() {
                        a.tools = tools;
                    }
                }
                self.cap_finished_background_agents();
            }
            Event::SubagentUpdated { subagent, at } => {
                self.apply_subagent(subagent, at);
                self.cap_finished_background_agents();
            }
            Event::BackgroundTaskStarted {
                task_id,
                tool_call_id,
                description,
                workflow,
                started_at,
            } => {
                // A reused task id replaces whatever run held it.
                self.close_workflow_run(&task_id, None);
                self.background_tasks.retain(|t| t.task_id != task_id);
                self.background_tasks.push(BackgroundTaskRecord {
                    task_id: task_id.clone(),
                    command: workflow
                        .as_ref()
                        .map_or(description.unwrap_or_default(), |workflow| {
                            workflow.name.clone()
                        }),
                    status: BackgroundTaskStatus::Running,
                    exit_code: None,
                    started_at,
                    ended_at: None,
                    workflow: workflow.is_some(),
                });
                if let (Some(workflow), Some(tool_call_id)) = (workflow, tool_call_id) {
                    self.workflow_runs.push(WorkflowRunRecord {
                        task_id,
                        tool_call_id,
                        name: workflow.name,
                        summary: workflow.summary,
                        finished: false,
                        ended_at: None,
                    });
                }
            }
            Event::BackgroundTaskFinished {
                task_id,
                status,
                exit_code,
                ended_at,
            } => {
                self.close_workflow_run(&task_id, ended_at);
                if let Some(task) = self
                    .background_tasks
                    .iter_mut()
                    .find(|t| t.task_id == task_id && t.status == BackgroundTaskStatus::Running)
                {
                    task.status = status
                        .filter(|s| *s != BackgroundTaskStatus::Running)
                        .unwrap_or(BackgroundTaskStatus::Completed);
                    task.exit_code = exit_code;
                    task.ended_at = ended_at;
                }
                // Workflows are capped apart from shells so they cannot evict one.
                for workflow in [false, true] {
                    let finished = |t: &BackgroundTaskRecord| {
                        t.workflow == workflow && t.status != BackgroundTaskStatus::Running
                    };
                    let excess = self
                        .background_tasks
                        .iter()
                        .filter(|t| finished(t))
                        .count()
                        .saturating_sub(MAX_FINISHED_BACKGROUND_TASKS);
                    let mut drop = excess;
                    self.background_tasks.retain(|t| {
                        !(finished(t) && drop > 0 && {
                            drop -= 1;
                            true
                        })
                    });
                }
            }
            Event::WorkflowRunStarted { run_id, started_at } => {
                if !self.lifecycle_runs.iter().any(|r| r.run_id == run_id) {
                    self.lifecycle_runs.push(LifecycleRunRecord {
                        run_id,
                        progress: None,
                        started_at,
                    });
                }
            }
            Event::WorkflowRunProgress { run_id, progress } => {
                match self.lifecycle_runs.iter_mut().find(|r| r.run_id == run_id) {
                    Some(run) => run.progress = Some(progress),
                    None => self.lifecycle_runs.push(LifecycleRunRecord {
                        run_id,
                        progress: Some(progress),
                        started_at: None,
                    }),
                }
            }
            Event::WorkflowRunFinished { run_id } => {
                self.lifecycle_runs.retain(|r| r.run_id != run_id);
            }
            Event::WakeupScheduled { at, reason, .. } => {
                self.pending_wakeup = Some(PendingWakeup { at, reason });
            }
            Event::MonitorArmed { description, .. } => {
                self.armed_monitor = Some(ArmedMonitor {
                    description,
                    worked: false,
                });
            }
            Event::AgentMessageChunk { .. } => {
                if !self.prompt_failed() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
            }
            Event::SessionTitleSuggested { .. }
            | Event::ToolCallContent { .. }
            | Event::ModeSwitchFailed { .. }
            | Event::RawAgentUpdate { .. }
            | Event::ConversationSummary { .. }
            | Event::ConversationCompactionSummary { .. } => {}
            Event::TurnStarted {
                generation,
                ordinal,
            } => {
                self.turn_seq = Some(seq);
                self.turn_identity = Some(TurnIdentity {
                    generation,
                    ordinal,
                });
            }
        }
        self.last_seq = seq;
        self.updated_at = Timestamp::now();
        Ok(self.last_seq)
    }

    fn start_tool_call(&mut self, tool_call: ToolCall) {
        if let Some(monitor) = self.armed_monitor.as_mut() {
            monitor.worked = true;
        }
        if tool_call.name == COMPACT_TOOL_NAME {
            self.compacting = true;
            self.compaction_tool_id = Some(tool_call.id.clone());
        }
        match self.in_flight_tool.as_mut() {
            // A repeated start frame for the same call keeps diffs an update already attached.
            Some(existing) if existing.id == tool_call.id => {
                let diffs = std::mem::take(&mut existing.diffs);
                *existing = tool_call;
                if existing.diffs.is_empty() {
                    existing.diffs = diffs;
                }
            }
            _ => self.in_flight_tool = Some(tool_call),
        }
        self.thinking = None;
    }

    /// A prompt opens a turn (or steers the running one) and ends any rate-limit park.
    fn open_turn(&mut self) {
        let steered = self.turn_active && self.steering;
        self.turn_active = true;
        self.armed_monitor = None;
        self.sidebar_phase = SidebarPhase::Active;
        self.operation_error = None;
        if !steered {
            self.cancelling = false;
        }
        self.rate_limit = None;
        // Advisories describe the turn they arrived in, so a new prompt retires
        // them, except the degraded-proxy banner. Their transcript rows keep the history.
        let degraded = notice_id(Some(PROXY_DEGRADED_NOTICE_KEY), 0);
        self.session_notices.retain(|n| n.id == degraded);
    }

    pub(crate) fn clear_turn_token(&mut self) {
        self.turn_seq = None;
        self.turn_identity = None;
    }

    fn mark_connection_error(&mut self) {
        self.sidebar_phase = if self.prompt_failed() {
            SidebarPhase::PromptFailedDisconnected
        } else {
            SidebarPhase::Error
        };
    }

    fn clear_failed_prompt(&mut self) {
        self.sidebar_phase = match self.sidebar_phase {
            SidebarPhase::PromptFailed => SidebarPhase::Idle,
            SidebarPhase::PromptFailedDisconnected => SidebarPhase::Error,
            phase => phase,
        };
    }

    /// A fresh worker attached: a startup error no longer holds the row.
    fn heal_sidebar_phase(&mut self) {
        if self.sidebar_phase == SidebarPhase::Error {
            self.sidebar_phase = SidebarPhase::Idle;
        }
    }

    /// The turn is over however it ended, so every in-turn phase clears.
    fn end_turn(&mut self, reason: &str) {
        self.turn_active = false;
        if self.armed_monitor.as_ref().is_some_and(|m| m.worked) {
            self.armed_monitor = None;
        }
        self.clear_turn_token();
        // Only a new turn or a context change clears a failed prompt.
        if matches!(reason, "prompt_failed" | "prompt_rejected") {
            self.sidebar_phase = if self.integration_lost.is_some()
                || self.sidebar_phase == SidebarPhase::PromptFailedDisconnected
            {
                SidebarPhase::PromptFailedDisconnected
            } else {
                SidebarPhase::PromptFailed
            };
        } else if self.integration_lost.is_none() && !self.prompt_failed() {
            self.sidebar_phase = if reason == "session_reset_failed" {
                SidebarPhase::Error
            } else {
                SidebarPhase::Idle
            };
        }
        self.cancelling = false;
        self.compacting = false;
        self.compaction_tool_id = None;
        self.in_flight_tool = None;
        self.thinking = None;
        if reason != "rate_limited" && reason != RATE_LIMIT_EXHAUSTED_RETRIES_REASON {
            self.rate_limit = None;
        }
    }

    /// The new backend knows nothing of the prior agent's session or capabilities.
    fn switch_agent(&mut self, from: String, to: String, reason: String) {
        self.agent = AgentName(to.clone());
        self.rate_limit = None;
        self.operation_error = None;
        self.clear_failed_prompt();
        // The prior agent's advisories say nothing about the new one.
        self.session_notices.clear();
        self.in_flight_tool = None;
        self.thinking = None;
        self.pending_approvals = Vec::new();
        self.pending_elicitations = Vec::new();
        self.usage = None;
        self.available_commands = Vec::new();
        self.available_modes = Vec::new();
        self.current_mode_id = None;
        self.current_plan = None;
        self.mode = SessionMode::Default;
        self.config_options = Vec::new();
        self.config_option_switch_failed = None;
        self.subagents = Vec::new();
        self.pending_wakeup = None;
        self.armed_monitor = None;
        self.last_agent_switch = Some(AgentSwitchInfo {
            from,
            to,
            reason,
            switched_at: Timestamp::now(),
        });
    }

    /// Idempotent on replay: a relaunch replaces the record for the same agent id.
    fn launch_background_agent(&mut self, record: BackgroundAgentRecord) {
        match self.background_agent(&record.agent_id) {
            Some(existing) => *existing = record,
            None => self.background_agents.push(record),
        }
        self.cap_finished_background_agents();
    }

    /// The RFD snapshot is authoritative for the async agent that child
    /// belongs to, so it replaces the transcript tailer's heuristics and,
    /// unlike them, may reopen an idle agent that was messaged again.
    fn apply_subagent(&mut self, mut subagent: SubagentRecord, at: Timestamp) {
        if let Some(tool_call_id) = subagent.parent_tool_call_id.as_deref() {
            if let Some(agent) = self
                .background_agents
                .iter_mut()
                .find(|a| a.tool_call_id == tool_call_id)
            {
                agent.reconcile(&subagent, at);
            }
        }
        match self
            .subagents
            .iter_mut()
            .find(|s| s.session_id == subagent.session_id)
        {
            Some(existing) => {
                let resumed = existing.state == SubagentState::Idle && subagent.state.is_active();
                subagent.runs = existing.runs + u32::from(resumed);
                *existing = subagent;
            }
            None => {
                subagent.runs = subagent.runs.max(1);
                self.subagents.push(subagent);
            }
        }
    }

    /// Drop the oldest finished agents past the cap. A dropped agent's
    /// record does not come back if its child runs again.
    fn cap_finished_background_agents(&mut self) {
        let mut drop = self
            .background_agents
            .iter()
            .filter(|a| a.ended_at.is_some())
            .count()
            .saturating_sub(MAX_FINISHED_BACKGROUND_TASKS);
        self.background_agents.retain(|a| {
            !(a.ended_at.is_some() && drop > 0 && {
                drop -= 1;
                true
            })
        });
    }

    fn background_agent(&mut self, agent_id: &str) -> Option<&mut BackgroundAgentRecord> {
        self.background_agents
            .iter_mut()
            .find(|a| a.agent_id == agent_id)
    }
}

/// Whether `apply_event` can change a field a client reads from the control snapshot.
pub fn projects_control_state(event: &Event) -> bool {
    match event {
        Event::AgentMessageChunk { .. }
        | Event::SessionTitleSuggested { .. }
        | Event::ToolCallContent { .. }
        | Event::ModeSwitchFailed { .. }
        | Event::RawAgentUpdate { .. }
        | Event::ConversationSummary { .. }
        | Event::ConversationCompactionSummary { .. } => false,
        Event::PlanUpdated { .. }
        | Event::PlanRemoved { .. }
        | Event::TodoListUpdated { .. }
        | Event::ToolCallStarted { .. }
        | Event::ToolCallCompleted { .. }
        | Event::ToolCallUpdated { .. }
        | Event::ApprovalRequested { .. }
        | Event::ApprovalResolved { .. }
        | Event::ElicitationRequested { .. }
        | Event::ElicitationResolved { .. }
        | Event::DiffEmitted { .. }
        | Event::ThinkingStarted
        | Event::ThinkingEnded
        | Event::RateLimit { .. }
        | Event::SessionNotice { .. }
        | Event::RateLimitAutoResumed { .. }
        | Event::UsageUpdated { .. }
        | Event::ModeChanged { .. }
        | Event::ModesAvailable { .. }
        | Event::CurrentModeChanged { .. }
        | Event::AvailableCommandsUpdated { .. }
        | Event::ConfigOptionsUpdated { .. }
        | Event::ConfigOptionSwitchFailed { .. }
        | Event::AuthStatusUpdated { .. }
        | Event::BackgroundAgentLaunched { .. }
        | Event::BackgroundAgentProgress { .. }
        | Event::BackgroundAgentCompleted { .. }
        | Event::SubagentUpdated { .. }
        | Event::BackgroundTaskStarted { .. }
        | Event::BackgroundTaskFinished { .. }
        | Event::WorkflowRunStarted { .. }
        | Event::WorkflowRunProgress { .. }
        | Event::WorkflowRunFinished { .. }
        | Event::WakeupScheduled { .. }
        | Event::MonitorArmed { .. }
        | Event::PromptRuntimeError { .. }
        | Event::AgentThoughtChunk { .. }
        | Event::CancelRequested { .. }
        | Event::Stopped { .. }
        | Event::AgentStartupError { .. }
        | Event::IncompatibleAgent { .. }
        | Event::IntegrationLost { .. }
        | Event::UserPromptSent { .. }
        | Event::PromptCapabilities { .. }
        | Event::UserDiffCommentsPrompt { .. }
        | Event::PromptRejected { .. }
        | Event::AcpSessionAssigned { .. }
        | Event::SessionContextReset { .. }
        | Event::SessionCleared
        | Event::ConversationCompactionStarted
        | Event::ConversationCompacted
        | Event::ConversationCompactionFailed
        | Event::AgentSwitched { .. }
        | Event::TurnStarted { .. } => true,
    }
}

impl BackgroundAgentRecord {
    /// Folds a child's RFD snapshot in; `at` stamps a newly ended agent.
    fn reconcile(&mut self, child: &SubagentRecord, at: Timestamp) {
        let (status, ended) = match child.state {
            SubagentState::Running => (BackgroundAgentStatus::Running, false),
            SubagentState::RequiresAction => (BackgroundAgentStatus::RequiresAction, false),
            SubagentState::Unknown => (BackgroundAgentStatus::Unknown, false),
            SubagentState::Idle => match child.stop_reason.as_deref() {
                Some("error") => (BackgroundAgentStatus::Error, true),
                Some("cancelled") => (BackgroundAgentStatus::Stopped, true),
                _ => (BackgroundAgentStatus::Completed, true),
            },
        };
        self.status = status;
        self.ended_at = ended.then(|| self.ended_at.unwrap_or(at));
    }
}

fn replace_if_some<T>(slot: &mut Option<T>, value: Option<T>) {
    if value.is_some() {
        *slot = value;
    }
}

/// Event fixtures shared by every module that folds the log.
#[cfg(test)]
pub(crate) mod test_support {
    use super::Event;

    pub(crate) fn prompt(text: &str) -> Event {
        Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: text.into(),
            attachments: Vec::new(),
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        }
    }

    pub(crate) fn chunk(text: &str) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: None,
        }
    }

    pub(crate) fn stopped(reason: &str) -> Event {
        Event::Stopped {
            reason: reason.into(),
            initiator: None,
        }
    }

    pub(crate) fn tool_started(id: &str) -> Event {
        Event::ToolCallStarted {
            tool_call: super::ToolCall {
                prompt: None,
                id: id.into(),
                name: "Bash".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: crate::time::Timestamp::default(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
        }
    }

    pub(crate) fn form_elicitation(tool_call_id: &str) -> Event {
        Event::ElicitationRequested {
            elicitation: crate::acp::elicitations::Elicitation {
                nonce: crate::acp::approvals::Nonce("e-1".into()),
                message: "Pick one".into(),
                title: None,
                description: None,
                tool_call_id: Some(tool_call_id.into()),
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: crate::time::Timestamp::default(),
                resolved: None,
            },
        }
    }

    /// Every field of a fold, with `updated_at` (the wall clock of the last
    /// apply) cleared.
    pub(crate) fn comparable(state: &super::AcpState) -> String {
        let mut state = state.clone();
        state.updated_at = crate::time::Timestamp::default();
        format!("{state:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{chunk, comparable, prompt, stopped};
    use super::*;

    fn fresh_state() -> AcpState {
        AcpState::new(
            AcpSessionId("s-1".into()),
            AgentName("aoe-agent".into()),
            Some("claude-opus-4-7".into()),
        )
    }

    fn applied(events: impl IntoIterator<Item = Event>) -> AcpState {
        let mut s = fresh_state();
        for event in events {
            s.apply_event(s.last_seq.saturating_add(1), event).unwrap();
        }
        s
    }

    #[test]
    fn failed_operation_metadata_replays_without_erasing_owned_state() {
        use crate::session::{
            ErrorEvidenceSource, ErrorOperation, OperationErrorEvidence, RuntimeEvidence,
        };
        let evidence = OperationErrorEvidence::new(
            ErrorEvidenceSource::LocalPromptResult,
            ErrorOperation::Prompt,
        );
        let mut state = applied([prompt("work"), super::test_support::chunk("partial output")]);
        state.usage = Some(SessionUsage {
            used: 12,
            size: 100,
            cost: None,
        });
        let approval = crate::acp::permissions::build_approval(
            ToolCall {
                prompt: None,
                id: "pending".into(),
                name: "shell".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
            Vec::new(),
        );
        state.pending_approvals.push(approval);
        state.pending_elicitations.push(Elicitation {
            nonce: Nonce("pending-question".into()),
            message: "Choose".into(),
            title: None,
            description: None,
            tool_call_id: None,
            kind: crate::acp::elicitations::ElicitationKind::Form {
                questions: Vec::new(),
            },
            requested_at: crate::time::Timestamp::now(),
            resolved: None,
        });
        for metadata in [Some(evidence), None] {
            let mut replay = state.clone();
            let event = Event::PromptRuntimeError {
                message: "request failed".into(),
                evidence: metadata,
            };
            let decoded: Event =
                serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
            replay.apply_event(replay.last_seq + 1, decoded).unwrap();
            replay
                .apply_event(replay.last_seq + 1, stopped("prompt_failed"))
                .unwrap();
            replay
                .apply_event(replay.last_seq + 1, Event::ThinkingStarted)
                .unwrap();
            replay
                .apply_event(
                    replay.last_seq + 1,
                    super::test_support::chunk("late native output"),
                )
                .unwrap();
            replay
                .apply_event(
                    replay.last_seq + 1,
                    Event::BackgroundTaskStarted {
                        task_id: "owned-background-work".into(),
                        tool_call_id: Some("background-tool".into()),
                        description: Some("background activity remains observed".into()),
                        workflow: None,
                        started_at: None,
                    },
                )
                .unwrap();
            assert!(
                replay.has_active_background_agent(),
                "background observations survive the failed main turn"
            );
            assert!(!replay.turn_active);
            assert_eq!(replay.sidebar_status(), Status::Error);
            assert_eq!(replay.operation_error, metadata);
            assert_eq!(replay.pending_approvals.len(), 1);
            assert_eq!(replay.pending_elicitations.len(), 1);
            assert_eq!(
                serde_json::to_value(&replay.usage).unwrap(),
                serde_json::to_value(&state.usage).unwrap()
            );
            assert!(replay.startup_error.is_none());
            if let Some(evidence) = replay.operation_error {
                assert_eq!(evidence.runtime, RuntimeEvidence::Unknown);
                assert_eq!(evidence.retryable, None);
            }
            replay
                .apply_event(
                    replay.last_seq + 1,
                    Event::AcpSessionAssigned {
                        acp_session_id: "same-native-history".into(),
                    },
                )
                .unwrap();
            assert_eq!(
                replay.sidebar_status(),
                Status::Error,
                "reattach is not a new successful operation"
            );
            assert_eq!(replay.operation_error, metadata);
            replay
                .apply_event(replay.last_seq + 1, prompt("next explicit request"))
                .unwrap();
            assert!(replay.turn_active && replay.operation_error.is_none());
        }
        for json in [
            r#"{"PromptRuntimeError":{"message":"old failure"}}"#,
            r#"{"PromptRuntimeError":{"message":"old failure","evidence":null}}"#,
        ] {
            assert!(matches!(
                serde_json::from_str::<Event>(json).unwrap(),
                Event::PromptRuntimeError { evidence: None, .. }
            ));
        }
    }

    fn turn_started(ordinal: u64) -> Event {
        Event::TurnStarted {
            generation: 3,
            ordinal,
        }
    }

    #[test]
    fn turn_token_follows_the_turn_it_names() {
        let identity = |ordinal| TurnIdentity {
            generation: 3,
            ordinal,
        };

        let s = applied([prompt("hi"), turn_started(1)]);
        assert_eq!((s.turn_seq, s.turn_identity), (Some(2), Some(identity(1))));

        // A steered prompt joins the running turn, so the token stays.
        let s = applied([caps(true), turn_started(1), prompt("steered")]);
        assert_eq!((s.turn_seq, s.turn_identity), (Some(2), Some(identity(1))));

        let s = applied([turn_started(1), prompt("hi"), turn_started(2)]);
        assert_eq!((s.turn_seq, s.turn_identity), (Some(3), Some(identity(2))));

        for end in [
            stopped("end_turn"),
            Event::startup_error("boom"),
            Event::IntegrationLost {
                reason: IntegrationLostReason::HoldOverflow,
            },
        ] {
            let s = applied([turn_started(1), end.clone()]);
            assert_eq!((s.turn_seq, s.turn_identity), (None, None), "{end:?}");
        }
    }

    #[test]
    fn projects_control_state_matches_what_apply_event_changes() {
        let snapshot = |s: &AcpState| {
            let mut v = serde_json::to_value(s).unwrap();
            let obj = v.as_object_mut().unwrap();
            obj.remove("last_seq");
            obj.remove("updated_at");
            v
        };
        let cases = [
            (chunk("hi"), false),
            (Event::SessionTitleSuggested { title: "t".into() }, false),
            (
                Event::ToolCallContent {
                    tool_call_id: "t-1".into(),
                    content: "c".into(),
                },
                false,
            ),
            (
                Event::ModeSwitchFailed {
                    mode_id: "plan".into(),
                    reason: "no".into(),
                },
                false,
            ),
            (
                Event::RawAgentUpdate {
                    payload: serde_json::json!({"a": 1}),
                },
                false,
            ),
            (
                Event::ConversationSummary {
                    text: "s".into(),
                    summarized_until_seq: 1,
                },
                false,
            ),
            (
                Event::ConversationCompactionSummary {
                    compaction_id: "c-1".into(),
                    text: "s".into(),
                },
                false,
            ),
            (
                Event::WakeupScheduled {
                    at: Timestamp::now(),
                    reason: None,
                    tool_call_id: None,
                },
                true,
            ),
            (
                Event::MonitorArmed {
                    description: None,
                    timeout_ms: None,
                    tool_call_id: None,
                },
                true,
            ),
            (Event::ThinkingStarted, true),
            (
                Event::WorkflowRunProgress {
                    run_id: "r-1".into(),
                    progress: WorkflowProgress {
                        label: None,
                        completed: Some(1),
                        total: Some(3),
                    },
                },
                true,
            ),
            (
                Event::AgentThoughtChunk {
                    text: "hm".into(),
                    message_id: None,
                },
                true,
            ),
            (prompt("go"), true),
            (stopped("done"), true),
            (
                Event::TurnStarted {
                    generation: 1,
                    ordinal: 1,
                },
                true,
            ),
        ];
        for (event, projects) in cases {
            assert_eq!(projects_control_state(&event), projects, "{event:?}");
            let mut s = fresh_state();
            let before = snapshot(&s);
            s.apply_event(1, event.clone()).unwrap();
            if !projects {
                assert_eq!(snapshot(&s), before, "{event:?} changed the snapshot");
            }
        }
    }

    #[test]
    fn usage_limit_is_read_only_from_a_lone_limit_sentence() {
        let cases = [
            (
                "You've hit your 5-hour limit · resets 10pm (America/New_York) · out of usage credits",
                true,
            ),
            ("You\u{2019}ve hit your weekly limit ∙ resets Nov 18, 12am", true),
            ("  You've hit your limit · resets 3pm\n", true),
            ("You've hit your weekly Opus limit · resets Mon", true),
            ("Context limit reached", false),
            ("You've hit your context limit", false),
            ("You've hit your token limit · try a shorter prompt", false),
            ("No usage limit reached", false),
            ("Claude AI usage limit not reached", false),
            ("Claude AI usage limit reached|1700000000", true),
            ("You've hit your limit on retries; trying another approach.", false),
            ("I fixed the rate limit handling.", false),
            ("You've hit your limit · resets 3pm\n\nThen the build passed.", false),
            ("", false),
        ];
        for (text, limited) in cases {
            let info = rate_limit_from_agent_text(text);
            assert_eq!(info.is_some(), limited, "{text:?}");
            if let Some(info) = info {
                assert_eq!(info.status, text.trim());
                assert_eq!(info.resets_at, None);
            }
        }
    }

    #[test]
    fn failed_prompt_survives_transport_recovery_until_the_next_prompt() {
        let startup_error = || Event::startup_error("runner lost connection");
        for recovery in [
            vec![startup_error()],
            vec![
                Event::IntegrationLost {
                    reason: IntegrationLostReason::ProxyExited,
                },
                stopped("runner_control_lost"),
            ],
        ] {
            let mut state = AcpState::default();
            let assignment_index = 3 + recovery.len();
            let events = [
                prompt("first"),
                Event::PromptRuntimeError {
                    message: "first failed".into(),
                    evidence: None,
                },
                stopped("prompt_failed"),
            ]
            .into_iter()
            .chain(recovery)
            .chain([Event::AcpSessionAssigned {
                acp_session_id: "native-id".into(),
            }]);
            for (index, event) in events.enumerate() {
                state.apply_event(index as u64 + 1, event).unwrap();
                if index >= 2 {
                    assert!(state.prompt_failed());
                    assert_eq!(state.sidebar_status(), Status::Error);
                    assert!(!state.turn_active);
                    assert_eq!(
                        state.accepts_queue_drain(),
                        index == 2 || index == assignment_index
                    );
                }
            }
            let mut state = AcpState::from_checkpoint(&state.to_checkpoint().unwrap()).unwrap();
            assert_eq!(state.sidebar_phase, SidebarPhase::PromptFailed);
            state
                .apply_event(state.last_seq + 1, prompt("explicit retry"))
                .unwrap();
            assert_eq!(state.sidebar_status(), Status::Running);
        }
    }

    /// The sidebar projection over event sequences, including the ones the old
    /// per-event table got right only by reading outside activity flags.
    #[test]
    fn sidebar_status_projects_the_folded_events() {
        use super::test_support::chunk;
        use crate::acp::permissions::build_approval;
        let tool = || ToolCall {
            prompt: None,
            id: "t".into(),
            name: "shell".into(),
            kind: "execute".into(),
            args_preview: "{}".into(),
            started_at: Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: Vec::new(),
        };
        let approval = build_approval(tool(), Vec::new());
        let nonce = approval.nonce.clone();
        let elicitation = Elicitation {
            nonce: Nonce("e-1".into()),
            message: "Pick".into(),
            title: None,
            description: None,
            tool_call_id: None,
            kind: crate::acp::elicitations::ElicitationKind::Form {
                questions: Vec::new(),
            },
            requested_at: Timestamp::now(),
            resolved: None,
        };
        let launched = || Event::BackgroundAgentLaunched {
            agent_id: "bg-1".into(),
            tool_call_id: "tc-1".into(),
            description: "map backend".into(),
            prompt: "do it".into(),
            model: "claude-opus-4-8".into(),
            output_file: "/tmp/bg-1.output".into(),
            started_at: Timestamp::now(),
            workflow: None,
        };
        let completed = |status| Event::BackgroundAgentCompleted {
            agent_id: "bg-1".into(),
            status,
            tools: Vec::new(),
            result: None,
            warning: None,
            ended_at: Timestamp::now(),
        };
        let startup_error = || Event::startup_error("boom");
        let assigned = || Event::AcpSessionAssigned {
            acp_session_id: "a-1".into(),
        };
        let cases: Vec<(&str, Vec<Event>, Status)> = vec![
            ("nothing yet", vec![], Status::Idle),
            ("open turn", vec![prompt("go")], Status::Running),
            (
                "turn ended",
                vec![prompt("go"), stopped("end_turn")],
                Status::Idle,
            ),
            // A turn resumed agent-side (fired wakeup, background output) streams
            // these without a UserPromptSent.
            ("chunk without a prompt", vec![chunk("x")], Status::Running),
            (
                "thinking without a prompt",
                vec![Event::ThinkingStarted],
                Status::Running,
            ),
            (
                "tool call without a prompt",
                vec![Event::ToolCallStarted { tool_call: tool() }],
                Status::Running,
            ),
            (
                "pending approval",
                vec![
                    prompt("go"),
                    Event::ApprovalRequested {
                        approval: approval.clone(),
                    },
                ],
                Status::Waiting,
            ),
            (
                "approval answered",
                vec![
                    prompt("go"),
                    Event::ApprovalRequested { approval },
                    Event::ApprovalResolved {
                        nonce,
                        decision: ApprovalDecision::Allow,
                    },
                ],
                Status::Running,
            ),
            (
                "pending elicitation",
                vec![
                    prompt("go"),
                    Event::ElicitationRequested {
                        elicitation: elicitation.clone(),
                    },
                ],
                Status::Waiting,
            ),
            (
                "question open while a subagent runs tools",
                vec![
                    prompt("go"),
                    Event::ElicitationRequested {
                        elicitation: elicitation.clone(),
                    },
                    Event::ToolCallStarted {
                        tool_call: ToolCall {
                            parent_tool_call_id: Some("task-1".into()),
                            ..tool()
                        },
                    },
                    chunk("x"),
                ],
                Status::Waiting,
            ),
            (
                "one of two questions answered",
                vec![
                    prompt("go"),
                    Event::ElicitationRequested {
                        elicitation: elicitation.clone(),
                    },
                    Event::ElicitationRequested {
                        elicitation: Elicitation {
                            nonce: Nonce("e-2".into()),
                            ..elicitation.clone()
                        },
                    },
                    Event::ElicitationResolved {
                        nonce: Nonce("e-1".into()),
                        outcome: ElicitationOutcome::Cancelled,
                        answers: Vec::new(),
                    },
                ],
                Status::Waiting,
            ),
            (
                "elicitation answered",
                vec![
                    prompt("go"),
                    Event::ElicitationRequested { elicitation },
                    Event::ElicitationResolved {
                        nonce: Nonce("e-1".into()),
                        outcome: ElicitationOutcome::Cancelled,
                        answers: Vec::new(),
                    },
                ],
                Status::Running,
            ),
            // The stop ends the turn even though the request was never answered.
            (
                "stopped while blocked",
                vec![
                    prompt("go"),
                    Event::ApprovalRequested {
                        approval: build_approval(tool(), Vec::new()),
                    },
                    stopped("cancelled"),
                ],
                Status::Idle,
            ),
            (
                "background agent outlives the turn",
                vec![prompt("go"), launched(), stopped("end_turn")],
                Status::Running,
            ),
            // #4001: a detach closes the record like any terminal status.
            (
                "detached agent then stopped",
                vec![
                    prompt("go"),
                    launched(),
                    completed(BackgroundAgentStatus::Detached),
                    stopped("user_stopped"),
                ],
                Status::Idle,
            ),
            (
                "agent completes mid-turn",
                vec![
                    prompt("go"),
                    launched(),
                    completed(BackgroundAgentStatus::Completed),
                ],
                Status::Running,
            ),
            (
                "background task outlives the turn",
                vec![
                    prompt("go"),
                    Event::BackgroundTaskStarted {
                        task_id: "task-1".into(),
                        tool_call_id: None,
                        description: Some("sleep".into()),
                        workflow: None,
                        started_at: None,
                    },
                    stopped("end_turn"),
                ],
                Status::Running,
            ),
            (
                "startup error",
                vec![prompt("go"), startup_error()],
                Status::Error,
            ),
            (
                "startup error then a new prompt",
                vec![startup_error(), prompt("retry")],
                Status::Running,
            ),
            (
                "worker reattached",
                vec![startup_error(), assigned()],
                Status::Idle,
            ),
            (
                "assignment mid-turn",
                vec![prompt("go"), assigned()],
                Status::Running,
            ),
            (
                "incompatible agent",
                vec![Event::IncompatibleAgent {
                    detail: StartupErrorDetail::MissingAgentInfo {
                        expected_package: "pkg".into(),
                        install_command: "install".into(),
                        auto_install: false,
                    },
                }],
                Status::Error,
            ),
        ];
        for (name, events, want) in cases {
            assert_eq!(applied(events).sidebar_status(), want, "{name}");
        }
    }

    fn notice(title: &str) -> Event {
        Event::SessionNotice {
            severity: "warning".into(),
            title: title.into(),
            description: None,
            key: None,
        }
    }

    #[test]
    fn assignment_retires_a_failed_adapter_install_but_keeps_a_finished_one() {
        let setup = |severity: &str, title: &str| Event::SessionNotice {
            severity: severity.into(),
            title: title.into(),
            description: None,
            key: Some(ADAPTER_SETUP_NOTICE_KEY.into()),
        };
        let assigned = || Event::AcpSessionAssigned {
            acp_session_id: "a".into(),
        };
        let failed = applied([setup("error", "Couldn't install x."), assigned()]);
        assert!(failed.session_notices.is_empty());
        let installed = applied([setup("info", "Installed x."), assigned()]);
        assert_eq!(installed.session_notices[0].title, "Installed x.");

        // The start that recovers leaves an earlier failed prompt as it was.
        let recovered = applied([
            prompt("first"),
            stopped("prompt_failed"),
            setup("error", "Couldn't install x."),
            Event::startup_error("npm ci failed"),
            assigned(),
        ]);
        assert!(recovered.session_notices.is_empty());
        assert_eq!(recovered.sidebar_phase, SidebarPhase::PromptFailed);
    }

    #[test]
    fn keyed_session_notice_replaces_in_place() {
        let keyed = |description: &str| Event::SessionNotice {
            severity: "error".into(),
            title: "Compaction failed".into(),
            description: Some(description.into()),
            key: Some("compaction-a".into()),
        };
        let s = applied([keyed("aborted"), notice("other"), keyed("out of tokens")]);
        let got: Vec<(&str, Option<&str>)> = s
            .session_notices
            .iter()
            .map(|n| (n.id.as_str(), n.description.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("notice-compaction-a", Some("out of tokens")),
                ("notice-2", None)
            ]
        );
    }

    /// #4242: notices are live advisories, so they are capped and retired on
    /// the next turn rather than accumulating for the life of the session.
    #[test]
    fn session_notices_are_capped_and_retired_by_the_next_turn() {
        let titles = |s: &AcpState| -> Vec<String> {
            s.session_notices.iter().map(|n| n.title.clone()).collect()
        };

        let one = applied([notice("first")]);
        assert_eq!(titles(&one), ["first"]);
        assert_eq!(one.session_notices[0].id, "notice-1", "id keys dismissal");

        let overflowed =
            applied((0..AcpState::MAX_SESSION_NOTICES + 2).map(|i| notice(&format!("n{i}"))));
        assert_eq!(
            overflowed.session_notices.len(),
            AcpState::MAX_SESSION_NOTICES
        );
        assert_eq!(titles(&overflowed), ["n2", "n3", "n4"], "oldest drop first");

        assert!(
            titles(&applied([notice("stale"), prompt("next")])).is_empty(),
            "a new turn retires the previous turn's advisories"
        );
        let degraded = Event::SessionNotice {
            severity: "warning".into(),
            title: "Fake features unavailable".into(),
            description: None,
            key: Some(PROXY_DEGRADED_NOTICE_KEY.into()),
        };
        assert_eq!(
            titles(&applied([degraded, notice("stale"), prompt("next")])),
            ["Fake features unavailable"],
            "a degraded proxy's banner outlives the turn"
        );
        let degraded = || Event::SessionNotice {
            severity: "warning".into(),
            title: "Fake features unavailable".into(),
            description: None,
            key: Some(PROXY_DEGRADED_NOTICE_KEY.into()),
        };
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "acp-2".into(),
        };
        assert_eq!(
            titles(&applied([degraded(), assigned.clone(), degraded()])),
            ["Fake features unavailable"],
            "a degraded worker re-asserts the notice after assignment"
        );
        let flood = (0..AcpState::MAX_SESSION_NOTICES + 2).map(|i| notice(&format!("n{i}")));
        let flooded = applied(
            std::iter::once(degraded())
                .chain(flood)
                .chain([prompt("next")]),
        );
        assert_eq!(
            titles(&flooded),
            ["Fake features unavailable"],
            "later notices do not evict the banner, and a turn keeps it"
        );
        assert!(
            titles(&applied([degraded(), assigned])).is_empty(),
            "a healthy worker's assignment retires the degraded notice"
        );
        assert!(
            titles(&applied([
                notice("stale"),
                Event::AgentSwitched {
                    from: "claude".into(),
                    to: "codex".into(),
                    reason: "user".into(),
                },
            ]))
            .is_empty(),
            "the prior agent's advisories do not carry over"
        );
    }

    fn auth(kind: AuthStatusKind, label: &str) -> AuthStatus {
        AuthStatus {
            kind,
            label: label.into(),
            detail: None,
            account: None,
        }
    }

    #[test]
    fn auth_status_tracks_the_latest_report_and_clears() {
        let max = auth(AuthStatusKind::Account, "Claude Max");
        let key = auth(AuthStatusKind::ApiKey, "Anthropic API key");

        // Never reported is not the same as logged out: it renders as nothing.
        assert_eq!(fresh_state().auth_status, None);

        let s = applied([Event::AuthStatusUpdated {
            status: Some(max.clone()),
        }]);
        assert_eq!(s.auth_status.as_ref(), Some(&max));

        // A later report replaces the earlier one wholesale.
        let s = applied([
            Event::AuthStatusUpdated {
                status: Some(max.clone()),
            },
            Event::AuthStatusUpdated {
                status: Some(key.clone()),
            },
        ]);
        assert_eq!(s.auth_status.as_ref(), Some(&key));

        // An adapter that cannot report clears the previous process's value
        // rather than leaving it on screen.
        let s = applied([
            Event::AuthStatusUpdated { status: Some(max) },
            Event::AuthStatusUpdated { status: None },
        ]);
        assert_eq!(s.auth_status, None);
    }

    #[test]
    fn auth_status_drops_the_vendor_bag_but_keeps_the_account() {
        let status: AuthStatus = serde_json::from_value(serde_json::json!({
            "kind": "account",
            "label": "Claude Max",
            "account": {"email": "a@b.co", "organization": "Acme", "plan": "max"},
            "vendor": {"claudeCode": {"secret": "x"}},
        }))
        .unwrap();
        assert_eq!(
            status.account.as_ref().unwrap().email.as_deref(),
            Some("a@b.co")
        );
        let round_tripped = serde_json::to_value(&status).unwrap();
        assert!(
            round_tripped.get("vendor").is_none(),
            "vendor must not reach the event log: {round_tripped}"
        );
    }

    fn caps(steering: bool) -> Event {
        Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering,
        }
    }

    fn cancel() -> Event {
        Event::CancelRequested {
            escalates_at: Timestamp::now(),
        }
    }

    fn tool_call(id: &str) -> ToolCall {
        ToolCall {
            prompt: None,
            id: id.into(),
            name: "Read".into(),
            kind: "read".into(),
            args_preview: "{}".into(),
            started_at: Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: Vec::new(),
        }
    }

    fn diff(path: &str) -> DiffPreview {
        DiffPreview {
            path: path.into(),
            old_text: None,
            new_text: Some("new".into()),
            created_at: Timestamp::now(),
        }
    }

    fn tool_update(title: Option<&str>, diffs: Option<Vec<DiffPreview>>) -> Event {
        Event::ToolCallUpdated {
            prompt: None,
            tool_call_id: "tc-1".into(),
            title: title.map(Into::into),
            args_preview: None,
            started_at: None,
            diffs,
        }
    }

    fn switch_agent() -> Event {
        Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "rate_limit".into(),
        }
    }

    fn rate_limit() -> Event {
        Event::RateLimit {
            info: RateLimitInfo::undated(),
        }
    }

    #[test]
    fn legacy_and_open_serde_shapes_still_decode() {
        let event: Event = serde_json::from_value(serde_json::json!({
            "PromptCapabilities": {
                "image": false,
                "audio": false,
                "embedded_context": false,
                "steering": false
            }
        }))
        .unwrap();
        assert!(matches!(
            event,
            Event::PromptCapabilities {
                load_session: None,
                ..
            }
        ));

        let legacy: Event =
            serde_json::from_value(serde_json::json!({ "AgentStartupError": { "message": "x" } }))
                .unwrap();
        assert!(matches!(
            legacy,
            Event::AgentStartupError { cause: None, .. }
        ));
        let future: Event = serde_json::from_value(serde_json::json!({
            "AgentStartupError": { "message": "x", "cause": { "kind": "future_cause", "extra": 1 } }
        }))
        .unwrap();
        assert!(matches!(
            future,
            Event::AgentStartupError {
                cause: Some(StartupCause::Unknown),
                ..
            }
        ));
        for (event, wire) in [
            (
                Event::startup_error("x"),
                serde_json::json!({ "AgentStartupError": { "message": "x" } }),
            ),
            (
                Event::AgentStartupError {
                    message: "x".into(),
                    cause: Some(StartupCause::ContainerMissing),
                },
                serde_json::json!({ "AgentStartupError": {
                    "message": "x", "cause": { "kind": "container_missing" }
                } }),
            ),
            (
                Event::AgentStartupError {
                    message: "x".into(),
                    cause: Some(StartupCause::SandboxLoginRequired {
                        tool: None,
                        command: Some("my claude".into()),
                        profile: Some("work".into()),
                    }),
                },
                serde_json::json!({ "AgentStartupError": {
                    "message": "x",
                    "cause": { "kind": "sandbox_login_required", "command": "my claude", "profile": "work" }
                } }),
            ),
            (
                Event::AgentStartupError {
                    message: "x".into(),
                    cause: Some(StartupCause::SandboxLoginRequired {
                        tool: None,
                        command: None,
                        profile: None,
                    }),
                },
                serde_json::json!({ "AgentStartupError": {
                    "message": "x", "cause": { "kind": "sandbox_login_required" }
                } }),
            ),
            (
                Event::AgentStartupError {
                    message: "x".into(),
                    cause: Some(StartupCause::SandboxLoginUnsupported),
                },
                serde_json::json!({ "AgentStartupError": {
                    "message": "x", "cause": { "kind": "sandbox_login_unsupported" }
                } }),
            ),
        ] {
            assert_eq!(serde_json::to_value(&event).unwrap(), wire);
        }

        for (json, want) in [
            ("\"model\"", ConfigOptionCategory::Model),
            ("\"thought_level\"", ConfigOptionCategory::ThoughtLevel),
            (
                "\"future_category\"",
                ConfigOptionCategory::Other("future_category".into()),
            ),
        ] {
            assert_eq!(
                serde_json::from_str::<ConfigOptionCategory>(json).unwrap(),
                want
            );
        }
        let back = serde_json::to_string(&ConfigOptionCategory::Other("x".into())).unwrap();
        assert_eq!(back, "\"x\"");
    }

    #[test]
    fn turn_flags_and_rate_limit_park_follow_their_edges() {
        let mut s = fresh_state();
        assert!(!s.turn_active);
        s.apply_event(s.last_seq.saturating_add(1), prompt("hi"))
            .unwrap();
        s.apply_event(s.last_seq.saturating_add(1), Event::ThinkingStarted)
            .unwrap();
        assert!(s.turn_active && s.thinking.is_some());
        s.apply_event(s.last_seq.saturating_add(1), stopped("end_turn"))
            .unwrap();
        assert!(!s.turn_active && s.thinking.is_none());

        for terminal in [
            Event::startup_error("boom"),
            Event::PromptRuntimeError {
                message: "boom".into(),
                evidence: None,
            },
            Event::PromptRejected {
                reason: "agent_busy".into(),
                text: "hi".into(),
                attachments: Vec::new(),
            },
        ] {
            let s = applied([prompt("hi"), terminal.clone()]);
            assert!(!s.turn_active, "{terminal:?} clears turn_active");
        }

        assert!(applied([caps(true)]).steering);
        assert!(!applied([caps(true), caps(false)]).steering);

        assert!(applied([prompt("hi"), cancel()]).cancelling);
        assert!(!applied([prompt("hi"), cancel(), stopped("cancelled")]).cancelling);
        assert!(!applied([prompt("one"), cancel(), prompt("fresh turn")]).cancelling);
        assert!(
            applied([prompt("one"), cancel(), caps(true), prompt("steered")]).cancelling,
            "a steered continuation keeps cancelling"
        );

        let s = applied([Event::ConversationCompactionStarted]);
        assert!(s.compacting);
        assert!(
            !applied([
                Event::ConversationCompactionStarted,
                Event::ConversationCompacted
            ])
            .compacting
        );
        assert!(
            !applied([Event::ConversationCompactionStarted, stopped("end_turn")]).compacting,
            "Stopped self-heals a stuck compaction"
        );

        let compact_tool = || {
            let mut tc = tool_call("tc-compact");
            tc.name = COMPACT_TOOL_NAME.into();
            Event::ToolCallStarted { tool_call: tc }
        };
        let tool_done = |id: &str, is_error: bool| Event::ToolCallCompleted {
            tool_call_id: id.into(),
            is_error,
            content: String::new(),
            output: Vec::new(),
            completed_at: Timestamp::now(),
            async_subagent: false,
        };
        assert!(
            applied([compact_tool()]).compacting,
            "the adapter's compact tool call marks compaction"
        );
        assert!(
            !applied([compact_tool(), tool_done("tc-compact", true)]).compacting,
            "a failed compaction clears the flag"
        );
        assert!(
            applied([compact_tool(), tool_done("other", false)]).compacting,
            "another tool's completion leaves it set"
        );
        let retitle = Event::ToolCallUpdated {
            prompt: None,
            tool_call_id: "tc-compact".into(),
            title: Some("Compacting context".into()),
            args_preview: None,
            started_at: None,
            diffs: None,
        };
        assert!(
            !applied([compact_tool(), retitle, tool_done("tc-compact", false)]).compacting,
            "a retitled compact call still clears by id"
        );
        assert!(
            !applied([compact_tool(), Event::ConversationCompactionFailed]).compacting,
            "a reported failure clears the flag"
        );
        assert!(
            !applied([
                Event::ConversationCompactionStarted,
                Event::ConversationCompactionFailed
            ])
            .compacting,
            "a failure also ends a text-marked compaction"
        );

        let mut s = fresh_state();
        let before = s.updated_at;
        let seq = s
            .apply_event(
                s.last_seq.saturating_add(1),
                Event::ModeSwitchFailed {
                    mode_id: "bypassPermissions".into(),
                    reason: "Mode bypassPermissions is not available.".into(),
                },
            )
            .unwrap();
        assert_eq!(seq, 1);
        assert_eq!(
            s.mode,
            SessionMode::Default,
            "a failed switch changes nothing"
        );
        assert!(s.updated_at >= before);
        let result = s.apply_event(
            s.last_seq.saturating_add(1),
            Event::ApprovalResolved {
                nonce: Nonce::new(),
                decision: ApprovalDecision::Allow,
            },
        );
        assert!(matches!(result, Err(StateError::UnknownApprovalNonce(_))));

        // A rate-limit park ends on a live prompt, session, or organic stop.
        assert!(applied([rate_limit()]).rate_limit.is_some());
        let resumed = Event::RateLimitAutoResumed {
            resets_at: Timestamp::now(),
            manual: false,
        };
        assert!(
            applied([rate_limit(), resumed]).rate_limit.is_some(),
            "a resume that has not come up yet keeps the park"
        );
        assert!(applied([rate_limit(), stopped("rate_limited")])
            .rate_limit
            .is_some());
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "acp-2".into(),
        };
        for end in [
            prompt("go"),
            assigned,
            stopped("user_stopped"),
            switch_agent(),
        ] {
            assert!(
                applied([rate_limit(), end.clone()]).rate_limit.is_none(),
                "{end:?}"
            );
        }
    }

    #[test]
    fn tool_calls_keep_their_diffs_across_updates_and_repeated_starts() {
        let s = applied(
            (0..AcpState::MAX_RECENT_DIFFS + 5).map(|i| Event::DiffEmitted {
                diff: diff(&format!("/tmp/file{i}.txt")),
            }),
        );
        assert_eq!(s.recent_diffs.len(), AcpState::MAX_RECENT_DIFFS);
        assert!(
            s.recent_diffs[0].path.contains("file5"),
            "oldest dropped first"
        );

        let completed = Event::ToolCallCompleted {
            tool_call_id: "tc-1".into(),
            is_error: false,
            content: String::new(),
            output: Vec::new(),
            completed_at: Timestamp::now(),
            async_subagent: false,
        };
        assert!(applied([Event::ToolCallStarted {
            tool_call: tool_call("tc-1")
        }])
        .in_flight_tool
        .is_some());
        assert!(applied([
            Event::ToolCallStarted {
                tool_call: tool_call("tc-1")
            },
            completed
        ])
        .in_flight_tool
        .is_none());

        let mut s = applied([
            Event::ToolCallStarted {
                tool_call: tool_call("tc-1"),
            },
            tool_update(None, Some(vec![diff("src/foo.rs")])),
            tool_update(Some("Edit src/foo.rs"), None),
        ]);
        let tool = s.in_flight_tool.as_ref().unwrap();
        assert_eq!(tool.name, "Edit src/foo.rs");
        assert_eq!(tool.diffs.len(), 1, "a text-only update keeps the diffs");

        let mut restated = s.clone();
        restated.in_flight_tool.as_mut().unwrap().prompt = Some("full prompt".into());
        restated
            .apply_event(
                restated.last_seq.saturating_add(1),
                Event::ToolCallUpdated {
                    prompt: None,
                    tool_call_id: "tc-1".into(),
                    title: None,
                    args_preview: Some("{\"prompt\":\"cut\u{2026}[truncated]".into()),
                    started_at: None,
                    diffs: None,
                },
            )
            .unwrap();
        assert_eq!(
            restated.in_flight_tool.as_ref().unwrap().prompt.as_deref(),
            Some("full prompt"),
            "a cut preview without its own prompt keeps the stored one"
        );
        restated
            .apply_event(
                restated.last_seq.saturating_add(1),
                Event::ToolCallUpdated {
                    prompt: None,
                    tool_call_id: "tc-1".into(),
                    title: None,
                    args_preview: Some("{\"prompt\":\"B\"}".into()),
                    started_at: None,
                    diffs: None,
                },
            )
            .unwrap();
        assert_eq!(
            restated.in_flight_tool.unwrap().prompt,
            None,
            "an uncut preview means the prompt was replaced by a short one"
        );

        let mut richer = tool_call("tc-1");
        richer.name = "Write src/foo.rs".into();
        s.apply_event(
            s.last_seq.saturating_add(1),
            Event::ToolCallStarted { tool_call: richer },
        )
        .unwrap();
        let tool = s.in_flight_tool.as_ref().unwrap();
        assert_eq!(tool.name, "Write src/foo.rs", "richer fields still apply");
        assert_eq!(
            tool.diffs[0].path, "src/foo.rs",
            "the repeated start keeps the diff"
        );

        // Phases clear when a tool or question takes over.
        let elicitation = |nonce: &str, tool_call_id: &str| Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce(nonce.into()),
                message: "Which one?".into(),
                title: None,
                description: None,
                tool_call_id: Some(tool_call_id.into()),
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: Timestamp::now(),
                resolved: None,
            },
        };
        let start = |id: &str| Event::ToolCallStarted {
            tool_call: tool_call(id),
        };
        assert!(
            applied([Event::ThinkingStarted, start("t-1")])
                .thinking
                .is_none(),
            "a tool call ends the reasoning block"
        );
        assert!(applied([start("ask-1"), elicitation("n-1", "ask-1")])
            .in_flight_tool
            .is_none());
        let s = applied([start("t-2"), elicitation("n-2", "other")]);
        assert_eq!(s.in_flight_tool.map(|t| t.id).as_deref(), Some("t-2"));
    }

    #[test]
    fn background_agent_lifecycle_builds_record() {
        let progress = |tool_count, tools| Event::BackgroundAgentProgress {
            agent_id: "a1".into(),
            status: BackgroundAgentStatus::Running,
            tool_count,
            tools,
            last_tool: Some("Read".into()),
            last_text: None,
            at: Timestamp::now(),
        };
        let mut s = applied([
            Event::BackgroundAgentLaunched {
                agent_id: "a1".into(),
                tool_call_id: "tc1".into(),
                description: "map backend".into(),
                prompt: "do the thing".into(),
                model: "claude-opus-4-8".into(),
                output_file: "/tmp/a1.output".into(),
                started_at: Timestamp::now(),
                workflow: None,
            },
            progress(
                3,
                vec![BackgroundAgentTool {
                    id: None,
                    name: "Read".into(),
                    title: Some("x.rs".into()),
                    ok: Some(true),
                    started_at: None,
                    ended_at: None,
                }],
            ),
        ]);
        let agent = &s.background_agents[0];
        assert_eq!(
            (agent.status, agent.tool_count),
            (BackgroundAgentStatus::Running, 3)
        );
        assert_eq!(agent.tool_call_id, "tc1");
        assert_eq!(agent.tools[0].name, "Read");
        assert_eq!(agent.last_tool.as_deref(), Some("Read"));

        s.apply_event(
            s.last_seq.saturating_add(1),
            Event::BackgroundAgentCompleted {
                agent_id: "a1".into(),
                status: BackgroundAgentStatus::Completed,
                tools: vec![],
                result: Some("done".into()),
                warning: None,
                ended_at: Timestamp::now(),
            },
        )
        .unwrap();
        s.apply_event(s.last_seq.saturating_add(1), progress(9, vec![]))
            .unwrap();
        let agent = &s.background_agents[0];
        assert_eq!(
            agent.status,
            BackgroundAgentStatus::Completed,
            "late progress cannot reopen"
        );
        assert_eq!((agent.tool_count, agent.tools.len()), (3, 1));
        assert_eq!(agent.result.as_deref(), Some("done"));

        // A stalled Progress sets no `ended_at`, so the next one resumes it.
        let s = applied([launched(), bg_progress(BackgroundAgentStatus::Stalled, 4)]);
        assert_eq!(
            s.background_agents[0].status,
            BackgroundAgentStatus::Stalled
        );
        assert!(s.background_agents[0].ended_at.is_none());
        assert!(s.has_active_background_agent());

        let s = applied([
            launched(),
            bg_progress(BackgroundAgentStatus::Stalled, 4),
            bg_progress(BackgroundAgentStatus::Running, 5),
        ]);
        assert_eq!(
            s.background_agents[0].status,
            BackgroundAgentStatus::Running
        );
    }

    /// Finished agents past the cap drop oldest first; running ones stay,
    /// and a dropped agent's child running again does not bring it back.
    #[test]
    fn finished_background_agents_are_capped_oldest_first() {
        let launch = |id: &str| Event::BackgroundAgentLaunched {
            agent_id: id.into(),
            tool_call_id: format!("tc-{id}"),
            description: String::new(),
            prompt: String::new(),
            model: String::new(),
            output_file: String::new(),
            started_at: Timestamp::now(),
            workflow: None,
        };
        let complete = |id: &str| Event::BackgroundAgentCompleted {
            agent_id: id.into(),
            status: BackgroundAgentStatus::Completed,
            tools: vec![],
            result: None,
            warning: None,
            ended_at: Timestamp::now(),
        };
        let mut s = applied([launch("run")]);
        for i in 0..MAX_FINISHED_BACKGROUND_TASKS + 3 {
            let id = format!("a{i}");
            s.apply_event(s.last_seq + 1, launch(&id)).unwrap();
            s.apply_event(s.last_seq + 1, complete(&id)).unwrap();
        }
        let ids: Vec<_> = s
            .background_agents
            .iter()
            .map(|a| a.agent_id.as_str())
            .collect();
        assert_eq!(ids.len(), MAX_FINISHED_BACKGROUND_TASKS + 1);
        assert_eq!(ids[0], "run", "running is never dropped");
        assert_eq!(ids[1], "a3", "oldest finished dropped first");

        let reopened = Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: "child-a0".into(),
                parent_session_id: "root".into(),
                parent_tool_call_id: Some("tc-a0".into()),
                title: None,
                description: None,
                state: SubagentState::Running,
                stop_reason: None,
                error: None,
                cancel_capable: true,
                model: None,
                background: true,
                runs: 0,
            },
            at: Timestamp::now(),
        };
        s.apply_event(s.last_seq + 1, reopened).unwrap();
        assert!(s.background_agents.iter().all(|a| a.agent_id != "a0"));
    }

    /// A launch whose child already finished adds a finished record, which
    /// must respect the cap like any other finish.
    #[test]
    fn a_launch_of_an_already_finished_agent_respects_the_cap() {
        let mut events = Vec::new();
        for i in 0..MAX_FINISHED_BACKGROUND_TASKS {
            events.push(Event::BackgroundAgentLaunched {
                agent_id: format!("f{i}"),
                tool_call_id: format!("tc-f{i}"),
                description: String::new(),
                prompt: String::new(),
                model: String::new(),
                output_file: String::new(),
                started_at: Timestamp::now(),
                workflow: None,
            });
            events.push(Event::BackgroundAgentCompleted {
                agent_id: format!("f{i}"),
                status: BackgroundAgentStatus::Completed,
                tools: vec![],
                result: None,
                warning: None,
                ended_at: Timestamp::now(),
            });
        }
        events.push(subagent(SubagentState::Idle, Some("end_turn")));
        events.push(launched());
        let s = applied(events);
        assert_eq!(s.background_agents.len(), MAX_FINISHED_BACKGROUND_TASKS);
        assert_eq!(s.background_agents[0].agent_id, "f1", "oldest dropped");
        assert_eq!(s.background_agents.last().unwrap().agent_id, "a1");
    }

    fn launched() -> Event {
        Event::BackgroundAgentLaunched {
            agent_id: "a1".into(),
            tool_call_id: "tc1".into(),
            description: "map backend".into(),
            prompt: "do the thing".into(),
            model: "claude-opus-4-8".into(),
            output_file: "/tmp/a1.output".into(),
            started_at: Timestamp::now(),
            workflow: None,
        }
    }

    fn subagent(state: SubagentState, stop_reason: Option<&str>) -> Event {
        Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: "child".into(),
                parent_session_id: "root".into(),
                parent_tool_call_id: Some("tc1".into()),
                title: Some("map backend".into()),
                description: None,
                state,
                stop_reason: stop_reason.map(str::to_owned),
                error: None,
                cancel_capable: true,
                model: None,
                background: false,
                runs: 0,
            },
            at: Timestamp::now(),
        }
    }

    #[test]
    fn subagent_runs_count_each_resume_and_replay_the_same() {
        let run = |events: Vec<Event>| applied(events).subagents[0].runs;
        use SubagentState::{Idle, Running, Unknown};
        let idle = || subagent(Idle, Some("end_turn"));
        assert_eq!(run(vec![subagent(Running, None)]), 1);
        assert_eq!(run(vec![idle()]), 1);
        let twice = vec![
            subagent(Running, None),
            idle(),
            subagent(Running, None),
            idle(),
        ];
        assert_eq!(run(twice.clone()), 2);
        assert_eq!(applied(twice.clone()).subagents, applied(twice).subagents);
        assert_eq!(
            run(vec![subagent(Unknown, None), subagent(Running, None)]),
            1
        );
        assert_eq!(run(vec![idle(), idle()]), 1);
    }

    #[test]
    fn launch_reconciles_a_child_snapshot_that_arrived_first() {
        let cases = [
            (
                SubagentState::Idle,
                Some("end_turn"),
                BackgroundAgentStatus::Completed,
                true,
            ),
            (
                SubagentState::Idle,
                Some("error"),
                BackgroundAgentStatus::Error,
                true,
            ),
            (
                SubagentState::Idle,
                Some("cancelled"),
                BackgroundAgentStatus::Stopped,
                true,
            ),
            (
                SubagentState::RequiresAction,
                None,
                BackgroundAgentStatus::RequiresAction,
                false,
            ),
        ];
        for (state, stop, expected, ended) in cases {
            let s = applied([subagent(state, stop), launched()]);
            let agent = &s.background_agents[0];
            assert_eq!(agent.status, expected);
            assert_eq!(agent.ended_at.is_some(), ended);
        }
    }

    /// The RFD snapshot replaces the tailer's heuristics, and an idle child that
    /// is messaged again runs again, which no tailer status could express.
    #[test]
    fn subagent_state_drives_the_async_agent_it_belongs_to() {
        let mut s = applied([launched()]);
        let steps = [
            (
                SubagentState::Running,
                None,
                BackgroundAgentStatus::Running,
                true,
            ),
            (
                SubagentState::RequiresAction,
                None,
                BackgroundAgentStatus::RequiresAction,
                true,
            ),
            (
                SubagentState::Unknown,
                None,
                BackgroundAgentStatus::Unknown,
                true,
            ),
            (
                SubagentState::Idle,
                Some("end_turn"),
                BackgroundAgentStatus::Completed,
                false,
            ),
            (
                SubagentState::Running,
                None,
                BackgroundAgentStatus::Running,
                true,
            ),
            (
                SubagentState::Idle,
                Some("error"),
                BackgroundAgentStatus::Error,
                false,
            ),
        ];
        for (state, reason, status, active) in steps {
            s.apply_event(s.last_seq + 1, subagent(state, reason))
                .unwrap();
            assert_eq!(s.background_agents[0].status, status, "{state:?}");
            assert_eq!(s.has_active_background_agent(), active, "{state:?}");
        }
        assert_eq!(s.subagents.len(), 1, "snapshots upsert by session id");
        assert_eq!(s.subagents[0].stop_reason.as_deref(), Some("error"));
    }

    /// A child with no `BackgroundAgentLaunched` record keeps the row busy past
    /// the root's terminal without reopening the main turn.
    #[test]
    fn a_working_child_holds_the_sidebar_past_the_root_terminal() {
        for (state, reason, busy) in [
            (SubagentState::Running, None, true),
            (SubagentState::RequiresAction, None, true),
            (SubagentState::Unknown, None, false),
            (SubagentState::Idle, Some("end_turn"), false),
        ] {
            let mut s = applied([
                prompt("go"),
                subagent(SubagentState::Running, None),
                stopped("end_turn"),
            ]);
            assert!(!s.turn_active);
            assert_eq!(s.sidebar_status(), Status::Running);
            s.apply_event(s.last_seq + 1, subagent(state, reason))
                .unwrap();
            assert!(!s.turn_active, "{state:?}");
            assert_eq!(s.has_active_background_agent(), busy, "{state:?}");
            let want = if busy { Status::Running } else { Status::Idle };
            assert_eq!(s.sidebar_status(), want, "{state:?}");
        }
    }

    fn bg_progress(status: BackgroundAgentStatus, tool_count: u32) -> Event {
        Event::BackgroundAgentProgress {
            agent_id: "a1".into(),
            status,
            tool_count,
            tools: vec![],
            last_tool: None,
            last_text: None,
            at: Timestamp::now(),
        }
    }

    fn bg_completed(status: BackgroundAgentStatus) -> Event {
        Event::BackgroundAgentCompleted {
            agent_id: "a1".into(),
            status,
            tools: vec![],
            result: None,
            warning: None,
            ended_at: Timestamp::now(),
        }
    }

    /// #4001: a completion closes the record whatever status it carries, and
    /// a late Progress never reopens it. `Stalled` is the case the old
    /// status-only guard missed: the tailer's abort timeout ends a run with a
    /// status that is not otherwise terminal, which both wedged the busy
    /// signal on and let a straggling Progress revive the record.
    #[test]
    fn a_terminal_background_record_never_reopens_and_goes_idle() {
        for status in [
            BackgroundAgentStatus::Stalled,
            BackgroundAgentStatus::Detached,
            BackgroundAgentStatus::Completed,
        ] {
            let mut s = applied([launched()]);
            assert!(s.has_active_background_agent(), "{status:?}");

            s.apply_event(s.last_seq.saturating_add(1), bg_completed(status))
                .unwrap();
            s.apply_event(
                s.last_seq.saturating_add(1),
                bg_progress(BackgroundAgentStatus::Running, 9),
            )
            .unwrap();
            let agent = &s.background_agents[0];
            assert_eq!(agent.status, status, "{status:?} must not reopen");
            assert!(agent.ended_at.is_some(), "{status:?}");
            assert!(!s.has_active_background_agent(), "{status:?}");
        }
    }

    /// A backgrounded command keeps the session busy after the turn that
    /// started it ends, until its own finish event.
    #[test]
    fn a_background_task_holds_the_busy_signal_until_it_finishes() {
        let started = |id: &str| Event::BackgroundTaskStarted {
            task_id: id.into(),
            tool_call_id: None,
            description: Some("sleep".into()),
            workflow: None,
            started_at: None,
        };
        let finished = |id: &str| Event::BackgroundTaskFinished {
            task_id: id.into(),
            status: None,
            exit_code: None,
            ended_at: None,
        };
        let mut s = applied([prompt("go"), started("t-1"), started("t-2"), stopped("end")]);
        assert!(!s.turn_active);
        assert!(s.has_active_background_agent());

        s.apply_event(s.last_seq.saturating_add(1), finished("t-1"))
            .unwrap();
        assert!(s.has_active_background_agent(), "t-2 still runs");
        s.apply_event(s.last_seq.saturating_add(1), finished("t-2"))
            .unwrap();
        assert!(!s.has_active_background_agent());
    }

    #[test]
    fn a_generic_background_task_is_idempotent_and_lists_a_commandless_shell() {
        let started = Event::BackgroundTaskStarted {
            task_id: "g".into(),
            tool_call_id: None,
            description: None,
            workflow: None,
            started_at: None,
        };
        let mut s = applied([prompt("go"), started.clone(), started, stopped("end")]);
        assert_eq!(
            s.background_tasks.len(),
            1,
            "a renewal adds no second entry"
        );
        assert_eq!(s.background_tasks[0].task_id, "g");
        assert_eq!(s.background_tasks[0].command, "");
        assert_eq!(s.background_tasks[0].status, BackgroundTaskStatus::Running);
        assert!(s.workflow_runs.is_empty());
        assert!(s.has_active_background_agent());
        s.apply_event(
            s.last_seq + 1,
            Event::BackgroundTaskFinished {
                task_id: "g".into(),
                status: None,
                exit_code: None,
                ended_at: None,
            },
        )
        .unwrap();
        assert!(!s.has_active_background_agent());
        assert_eq!(
            s.background_tasks[0].status,
            BackgroundTaskStatus::Completed
        );
    }

    #[test]
    fn wakeup_and_monitor_are_reduced_and_monitor_ends_with_its_work() {
        let at = Timestamp::now();
        let armed = || Event::MonitorArmed {
            description: Some("watch ci".into()),
            timeout_ms: None,
            tool_call_id: None,
        };
        let s = applied([
            Event::WakeupScheduled {
                at,
                reason: Some("check".into()),
                tool_call_id: None,
            },
            armed(),
            stopped("end"),
        ]);
        let wakeup = s.pending_wakeup.expect("wakeup");
        assert_eq!((wakeup.at, wakeup.reason.as_deref()), (at, Some("check")));
        assert!(
            s.armed_monitor.is_some(),
            "a Stopped with no work since arming keeps it"
        );

        let worked = |tail| {
            applied([
                armed(),
                Event::ToolCallStarted {
                    tool_call: tool_call("t"),
                },
                tail,
            ])
        };
        assert!(worked(stopped("end")).armed_monitor.is_none());
        assert!(worked(prompt("hi")).armed_monitor.is_none());
        assert!(applied([armed(), prompt("hi")]).armed_monitor.is_none());
    }

    #[test]
    fn a_reset_or_clear_drops_the_pending_wakeup_and_monitor() {
        let scheduled = || {
            [
                Event::WakeupScheduled {
                    at: Timestamp::now(),
                    reason: None,
                    tool_call_id: None,
                },
                Event::MonitorArmed {
                    description: None,
                    timeout_ms: None,
                    tool_call_id: None,
                },
            ]
        };
        for end in [
            Event::SessionContextReset {
                reason: "reset".into(),
            },
            Event::SessionCleared,
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "user".into(),
            },
        ] {
            let mut s = applied(scheduled());
            assert!(s.pending_wakeup.is_some() && s.armed_monitor.is_some());
            s.apply_event(s.last_seq + 1, end).unwrap();
            assert!(s.pending_wakeup.is_none() && s.armed_monitor.is_none());
        }
        let mut bare = applied([]);
        bare.apply_event(
            bare.last_seq + 1,
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "user".into(),
            },
        )
        .unwrap();
        assert!(bare.pending_wakeup.is_none() && bare.armed_monitor.is_none());
    }

    #[test]
    fn lifecycle_runs_track_progress_and_clear_on_end_and_reset() {
        let started = |id: &str| Event::WorkflowRunStarted {
            run_id: id.into(),
            started_at: None,
        };
        let progress = |id: &str, completed| Event::WorkflowRunProgress {
            run_id: id.into(),
            progress: WorkflowProgress {
                label: Some("step".into()),
                completed: Some(completed),
                total: Some(3),
            },
        };
        let finished = |id: &str| Event::WorkflowRunFinished { run_id: id.into() };
        let mut s = applied([prompt("go"), started("a"), progress("a", 1), stopped("end")]);
        assert!(s.has_active_background_agent(), "an open run keeps it busy");

        s.apply_event(s.last_seq + 1, started("a")).unwrap();
        s.apply_event(s.last_seq + 1, started("b")).unwrap();
        assert_eq!(s.lifecycle_runs.len(), 2, "a repeated start adds no run");
        assert_eq!(
            s.lifecycle_runs[0]
                .progress
                .as_ref()
                .and_then(|p| p.completed),
            Some(1),
            "a renewal keeps the latest progress"
        );
        s.apply_event(s.last_seq + 1, progress("a", 2)).unwrap();
        assert_eq!(
            s.lifecycle_runs[0]
                .progress
                .as_ref()
                .and_then(|p| p.completed),
            Some(2)
        );

        s.apply_event(s.last_seq + 1, finished("a")).unwrap();
        assert_eq!(s.lifecycle_runs.len(), 1);
        assert!(s.has_active_background_agent());
        s.apply_event(
            s.last_seq + 1,
            Event::SessionContextReset {
                reason: "reset".into(),
            },
        )
        .unwrap();
        assert!(s.lifecycle_runs.is_empty());
        assert!(!s.has_active_background_agent());

        s.apply_event(s.last_seq + 1, started("c")).unwrap();
        s.apply_event(s.last_seq + 1, Event::SessionCleared)
            .unwrap();
        assert!(s.lifecycle_runs.is_empty());
    }

    #[test]
    fn background_task_records_keep_how_each_task_ended() {
        use BackgroundTaskStatus::*;
        let started = |id: &str, workflow: Option<WorkflowLaunch>| Event::BackgroundTaskStarted {
            task_id: id.into(),
            tool_call_id: workflow.as_ref().map(|_| format!("call-{id}")),
            description: Some(format!("cmd {id}")),
            workflow,
            started_at: None,
        };
        let finished = |id: &str, status, exit_code| Event::BackgroundTaskFinished {
            task_id: id.into(),
            status,
            exit_code,
            ended_at: None,
        };
        let wf = WorkflowLaunch {
            run_id: "wf_1".into(),
            name: "drafts".into(),
            summary: None,
            transcript_dir: String::new(),
        };
        let view = |s: &AcpState| {
            s.background_tasks
                .iter()
                .map(|t| (t.task_id.clone(), t.command.clone(), t.status, t.exit_code))
                .collect::<Vec<_>>()
        };
        let cases = [
            ("legacy finish", None, None, Completed, None),
            (
                "running is not terminal",
                Some(Running),
                None,
                Completed,
                None,
            ),
            ("failed", Some(Failed), Some(2), Failed, Some(2)),
            ("stopped", Some(Stopped), None, Stopped, None),
            ("killed", Some(Killed), Some(-9), Killed, Some(-9)),
        ];
        for (label, status, code, want, want_code) in cases {
            let mut s = applied([started("a", None), started("wf", Some(wf.clone()))]);
            assert_eq!(
                view(&s),
                [
                    ("a".into(), "cmd a".into(), Running, None),
                    ("wf".into(), "drafts".into(), Running, None)
                ],
                "{label}"
            );
            assert_eq!(s.workflow_runs.len(), 1, "{label}");
            let flags = |s: &AcpState| {
                s.background_tasks
                    .iter()
                    .map(|t| t.workflow)
                    .collect::<Vec<_>>()
            };
            assert_eq!(flags(&s), [false, true], "{label}");
            s.apply_event(s.last_seq + 1, started("wf", None)).unwrap();
            assert_eq!(
                flags(&s),
                [false, false],
                "{label}: a reused id sheds the flag"
            );
            s.apply_event(s.last_seq + 1, started("wf", Some(wf.clone())))
                .unwrap();
            s.apply_event(s.last_seq + 1, finished("a", status, code))
                .unwrap();
            assert_eq!(
                view(&s)[0],
                ("a".into(), "cmd a".into(), want, want_code),
                "{label}"
            );
            assert!(
                s.has_active_background_agent(),
                "{label}: the workflow runs"
            );

            // A duplicate finish does not rewrite a terminal record.
            s.apply_event(s.last_seq + 1, finished("a", Some(Killed), Some(1)))
                .unwrap();
            assert_eq!(view(&s)[0].2, want, "{label}");
        }

        let mut s = applied([
            started("a", None),
            finished("a", Some(Failed), Some(1)),
            started("a", None),
        ]);
        assert_eq!(
            view(&s),
            [("a".into(), "cmd a".into(), Running, None)],
            "a reused id replaces its finished record"
        );

        s = applied([started("run", None)]);
        for i in 0..MAX_FINISHED_BACKGROUND_TASKS + 3 {
            let id = format!("t{i}");
            s.apply_event(s.last_seq + 1, started(&id, None)).unwrap();
            s.apply_event(s.last_seq + 1, finished(&id, None, None))
                .unwrap();
        }
        assert_eq!(s.background_tasks.len(), MAX_FINISHED_BACKGROUND_TASKS + 1);
        assert_eq!(
            s.background_tasks[0].task_id, "run",
            "running is never pruned"
        );
        assert_eq!(
            s.background_tasks[1].task_id, "t3",
            "oldest finished dropped first"
        );
    }

    #[test]
    fn workflow_runs_keep_their_end_after_their_task() {
        let workflow = |id: &str, call: &str| Event::BackgroundTaskStarted {
            task_id: id.into(),
            tool_call_id: Some(call.into()),
            description: Some("drafts".into()),
            workflow: Some(WorkflowLaunch {
                run_id: "wf_1".into(),
                name: "drafts".into(),
                summary: None,
                transcript_dir: "/home/u/.claude/wf".into(),
            }),
            started_at: None,
        };
        let runs = |s: &AcpState| {
            s.workflow_runs
                .iter()
                .map(|run| {
                    (
                        run.tool_call_id.clone(),
                        run.finished,
                        run.ended_at.map(|at| at.to_rfc3339()),
                    )
                })
                .collect::<Vec<_>>()
        };
        let ended_at = Timestamp::parse_rfc3339("2026-10-30T10:01:00Z").ok();
        let mut s = applied([workflow("wfx", "toolu_a"), workflow("wfy", "toolu_b")]);
        assert_eq!(
            runs(&s),
            [
                ("toolu_a".into(), false, None),
                ("toolu_b".into(), false, None)
            ]
        );
        for event in [
            Event::BackgroundTaskStarted {
                task_id: "wfx".into(),
                tool_call_id: Some("toolu_bash".into()),
                description: Some("sleep".into()),
                workflow: None,
                started_at: None,
            },
            Event::BackgroundTaskFinished {
                task_id: "wfy".into(),
                status: None,
                exit_code: None,
                ended_at,
            },
            // The command reusing `wfx` ends; the replaced run keeps no time.
            Event::BackgroundTaskFinished {
                task_id: "wfx".into(),
                status: None,
                exit_code: None,
                ended_at,
            },
        ] {
            s.apply_event(s.last_seq.saturating_add(1), event).unwrap();
        }
        assert_eq!(
            runs(&s),
            [
                ("toolu_a".into(), true, None),
                (
                    "toolu_b".into(),
                    true,
                    Some("2026-10-30T10:01:00+00:00".into())
                ),
            ]
        );
    }

    /// #4001: `turn_active` gates prompt dispatch and the queue drain, not
    /// just display, so `Stopped` clears it even while a sub-agent the turn
    /// spawned runs on. The busy display signal is the pair of flags.
    #[test]
    fn turn_active_tracks_only_the_main_turn() {
        let mut s = applied([prompt("go"), launched()]);
        assert!(s.turn_active && s.has_active_background_agent());

        s.apply_event(
            s.last_seq.saturating_add(1),
            bg_completed(BackgroundAgentStatus::Completed),
        )
        .unwrap();
        assert!(
            s.turn_active,
            "the main turn's own Stopped never fired, so it is still live"
        );
        assert!(!s.has_active_background_agent());

        let mut s = applied([prompt("go"), launched(), stopped("prompt_complete")]);
        assert!(
            !s.turn_active,
            "dispatch must send the next prompt rather than queue it behind a background agent"
        );
        assert!(
            s.has_active_background_agent(),
            "the display signal stays busy"
        );

        s.apply_event(
            s.last_seq.saturating_add(1),
            bg_completed(BackgroundAgentStatus::Completed),
        )
        .unwrap();
        assert!(!s.turn_active && !s.has_active_background_agent());
    }

    fn config_options(model: &str) -> Event {
        let choice = |value: &str| ConfigOptionChoice {
            value: value.into(),
            name: value.to_uppercase(),
            description: None,
        };
        Event::ConfigOptionsUpdated {
            options: vec![
                ConfigOptionDescriptor {
                    id: "model".into(),
                    name: "Model".into(),
                    description: None,
                    category: ConfigOptionCategory::Model,
                    current_value: model.into(),
                    options: vec![choice("claude-opus-4-7"), choice("claude-sonnet-4-6")],
                },
                ConfigOptionDescriptor {
                    id: "effort".into(),
                    name: "Reasoning Effort".into(),
                    description: None,
                    category: ConfigOptionCategory::ThoughtLevel,
                    current_value: "default".into(),
                    options: vec![choice("default"), choice("high")],
                },
            ],
        }
    }

    #[test]
    fn config_option_failure_notice_clears_only_when_the_value_lands() {
        let failed = || Event::ConfigOptionSwitchFailed {
            config_id: "model".into(),
            value: "claude-sonnet-4-6".into(),
            reason: "rate limited".into(),
        };
        let s = applied([config_options("claude-opus-4-7"), failed()]);
        assert_eq!(
            s.config_option_switch_failed,
            Some(ConfigOptionSwitchFailure {
                config_id: "model".into(),
                value: "claude-sonnet-4-6".into(),
                reason: "rate limited".into(),
            })
        );
        assert_eq!(s.config_options[0].current_value, "claude-opus-4-7");

        let s = applied([
            config_options("claude-opus-4-7"),
            failed(),
            config_options("claude-opus-4-7"),
        ]);
        assert!(
            s.config_option_switch_failed.is_some(),
            "an unrelated snapshot keeps it"
        );
        let s = applied([
            config_options("claude-opus-4-7"),
            failed(),
            config_options("claude-sonnet-4-6"),
        ]);
        assert!(s.config_option_switch_failed.is_none());
        assert_eq!(s.config_options[0].current_value, "claude-sonnet-4-6");
    }

    #[test]
    fn clear_keeps_adapter_capabilities_and_a_switch_drops_them() {
        let adapter_events = || {
            [
                config_options("claude-opus-4-7"),
                Event::AvailableCommandsUpdated {
                    commands: vec![AvailableCommand {
                        name: "review".into(),
                        description: "Review".into(),
                        accepts_input: true,
                        input_hint: None,
                    }],
                },
                Event::ModesAvailable {
                    current_mode_id: "default".into(),
                    modes: vec![ModeInfo {
                        id: "plan".into(),
                        name: "Plan".into(),
                        description: None,
                    }],
                },
                Event::CurrentModeChanged {
                    current_mode_id: "plan".into(),
                },
                Event::UsageUpdated {
                    usage: SessionUsage {
                        used: 5_000,
                        size: 200_000,
                        cost: Some(UsageCost {
                            amount: 0.12,
                            currency: "USD".into(),
                        }),
                    },
                },
            ]
        };
        let s = applied(adapter_events());
        assert_eq!(
            s.usage
                .as_ref()
                .and_then(|u| u.cost.as_ref())
                .map(|c| c.currency.as_str()),
            Some("USD")
        );

        let mut s = applied(adapter_events());
        s.apply_event(s.last_seq.saturating_add(1), Event::SessionCleared)
            .unwrap();
        assert_eq!(s.config_options.len(), 2);
        assert!(s.available_commands[0].accepts_input);
        assert_eq!(s.available_modes.len(), 1);
        assert_eq!(s.current_mode_id.as_deref(), Some("plan"));
        assert!(s.usage.is_none() && s.current_plan.is_none());

        s.apply_event(
            s.last_seq.saturating_add(1),
            Event::ConfigOptionSwitchFailed {
                config_id: "effort".into(),
                value: "high".into(),
                reason: "unsupported".into(),
            },
        )
        .unwrap();
        s.apply_event(
            s.last_seq.saturating_add(1),
            subagent(SubagentState::Running, None),
        )
        .unwrap();
        assert_eq!(s.subagents.len(), 1);
        s.apply_event(s.last_seq.saturating_add(1), switch_agent())
            .unwrap();
        assert!(s.config_options.is_empty() && s.config_option_switch_failed.is_none());
        assert!(s.available_commands.is_empty() && s.available_modes.is_empty());
        assert_eq!(s.current_mode_id, None);
        assert_eq!(s.agent.0, "codex");
        assert!(s.subagents.is_empty());
    }

    /// The turn that ends after an integration loss must not heal the Error
    /// phase; a new connection (`AcpSessionAssigned`) does.
    #[test]
    fn integration_loss_keeps_the_error_phase_until_a_new_session() {
        let mut state = AcpState::new(AcpSessionId("s".into()), AgentName("claude".into()), None);
        let lost = Event::IntegrationLost {
            reason: IntegrationLostReason::HoldOverflow,
        };
        let stopped = Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "s2".into(),
        };
        for (seq, event) in [lost, stopped].into_iter().enumerate() {
            state.apply_event(seq as u64 + 1, event).unwrap();
        }
        assert_eq!(state.sidebar_phase, SidebarPhase::Error);
        state.apply_event(3, assigned).unwrap();
        assert!(state.integration_lost.is_none());
        assert_ne!(state.sidebar_phase, SidebarPhase::Error);
    }

    /// Restoring a checkpoint taken at any seq and folding the rest of the log
    /// must give the fold the whole log gives.
    #[test]
    fn a_checkpoint_plus_its_tail_folds_like_the_whole_log() {
        let start = |id: &str| Event::ToolCallStarted {
            tool_call: tool_call(id),
        };
        let approval = || Event::ApprovalRequested {
            approval: crate::acp::permissions::build_approval(tool_call("t-a"), Vec::new()),
        };
        let monitor = || Event::MonitorArmed {
            description: Some("watch".into()),
            timeout_ms: None,
            tool_call_id: None,
        };
        let events = vec![
            // Steering is only ever reported in the handshake.
            caps(true),
            prompt("go"),
            turn_started(1),
            start("t-1"),
            approval(),
            Event::ElicitationRequested {
                elicitation: Elicitation {
                    nonce: Nonce("e-1".into()),
                    message: "Pick".into(),
                    title: None,
                    description: None,
                    tool_call_id: None,
                    kind: crate::acp::elicitations::ElicitationKind::Form {
                        questions: Vec::new(),
                    },
                    requested_at: Timestamp::now(),
                    resolved: None,
                },
            },
            launched(),
            Event::ConversationCompactionStarted,
            cancel(),
            stopped("cancelled"),
            prompt("again"),
            Event::ConversationCompacted,
            subagent(SubagentState::Running, None),
            stopped("end_turn"),
            // Ends mid-turn, with a monitor that has seen work and a question open.
            prompt("third"),
            monitor(),
            start("t-2"),
            approval(),
        ];
        let fold = |state: &mut AcpState, events: &[Event], first: u64| {
            for (i, event) in events.iter().enumerate() {
                let _ = state.apply_event(first + i as u64, event.clone());
            }
        };
        let mut full = fresh_state();
        fold(&mut full, &events, 1);
        assert_eq!(full.sidebar_status(), Status::Waiting);
        for cut in 0..=events.len() {
            let mut head = fresh_state();
            fold(&mut head, &events[..cut], 1);
            let mut resumed = AcpState::from_checkpoint(&head.to_checkpoint().unwrap()).unwrap();
            fold(&mut resumed, &events[cut..], cut as u64 + 1);
            assert_eq!(comparable(&resumed), comparable(&full), "cut at {cut}");
            assert_eq!(
                resumed.armed_monitor.as_ref().map(|m| m.worked),
                Some(true),
                "cut at {cut}"
            );
            assert!(resumed.steering, "cut at {cut}");
        }
    }
}
