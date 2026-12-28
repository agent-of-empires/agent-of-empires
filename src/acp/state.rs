//! `AcpState`: the structured view session state, folded from `Event`s by a single writer.

use crate::daemon::PromptAttachmentRef;
use crate::session::Status;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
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
pub const ARGS_CUT_MARKER: &str = "\u{2026}[truncated]";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// ACP `ToolKind`, lowercased.
    #[serde(default)]
    pub kind: String,
    /// Capped at 16 KB at ingest; removed control characters mark it truncated.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_presentation: Option<ToolPresentation>,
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

/// A tool card header, from `_meta.aoe.tool_presentation` or the agent profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolPresentation {
    /// An icon name; clients fall back to a default icon for one they do not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::acp::aoe_meta::ToolRole>,
    /// Input arguments the card leaves out of its input block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omit_args: Vec<String>,
    /// Built by AoE rather than sent by the agent, so it never replaces the agent's own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synthesized: bool,
}

impl ToolPresentation {
    /// `incoming` over `prev`, except that a synthesized header never replaces an agent's own.
    pub fn merged(incoming: Option<&Self>, prev: Option<&Self>) -> Option<Self> {
        match (incoming, prev) {
            (Some(new), Some(old)) if new.synthesized && !old.synthesized => Some(old.clone()),
            (new, old) => new.or(old).cloned(),
        }
    }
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
pub fn rate_limit_from_agent_text(text: &str) -> Option<RateLimitInfo> {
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
    /// The Daemon's user can't open `path`, a folder of the sandbox's config.
    SandboxConfigUnreadable {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repair: Option<String>,
    },
    /// aoe could not install its pinned copy of the adapter. `repair` is the Daemon's
    /// `doctor --fix` line for it; a cause stored before it existed has none.
    AdapterSetupFailed {
        adapter: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repair: Option<String>,
    },
    /// The agent CLI the adapter drives, named by `agent`, isn't installed where the Daemon runs.
    AgentCliMissing { agent: String },
    /// aoe's copy of `adapter` can't start until the user acts on `reason`.
    AdapterUnavailable {
        adapter: String,
        reason: AdapterUnavailable,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repair: Option<String>,
    },
    /// The agent refused to start or to answer a prompt for want of a login.
    AuthRequired,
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

/// The Daemon's repair line, else the one for core's copy of `adapter`.
fn repair_command(adapter: &str, repair: Option<&str>) -> String {
    repair.map_or_else(
        || {
            format!(
                "aoe acp doctor --fix --adapter {}{adapter}",
                crate::acp::adapters::CORE_SELECTOR_PREFIX
            )
        },
        str::to_string,
    )
}

impl StartupCause {
    /// The cause a launch error carries to clients that act on it, if it has one.
    pub fn of_launch_error(error: &anyhow::Error) -> Option<Self> {
        if error.is::<crate::session::SandboxLoginUnsupported>() {
            return Some(Self::SandboxLoginUnsupported);
        }
        error
            .downcast_ref::<crate::session::SandboxConfigUnreadable>()
            .map(|unreadable| Self::SandboxConfigUnreadable {
                path: unreadable.path.to_string_lossy().into_owned(),
                repair: unreadable.repair.clone(),
            })
    }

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
            Self::AdapterSetupFailed { adapter, repair } => Some(format!(
                "Retry; if it fails again, run `{}`",
                repair_command(adapter, repair.as_deref())
            )),
            Self::AgentCliMissing { agent } => Some(format!("Install {agent}, then Retry")),
            Self::AdapterUnavailable {
                adapter,
                reason,
                repair,
            } => match reason {
                AdapterUnavailable::AutoInstallOff | AdapterUnavailable::NodeTooOld => {
                    Some(format!(
                        "Run `{}`, then Retry",
                        repair_command(adapter, repair.as_deref())
                    ))
                }
                AdapterUnavailable::NotInAdaptersDir => Some(format!(
                    "Add `{adapter}` to AOE_ACP_ADAPTERS_DIR, then Retry"
                )),
                AdapterUnavailable::NodeOverrideTooOld => {
                    Some("Point AOE_ACP_NODE at a newer Node or unset it, then Retry".into())
                }
                AdapterUnavailable::Unknown => None,
            },
            Self::SandboxConfigUnreadable {
                repair: Some(repair),
                ..
            } => Some(format!("Run `{repair}` where the Daemon runs, then Retry")),
            Self::SandboxConfigUnreadable { path, repair: None } => Some(format!(
                "Give the Daemon's user access to {path}, then Retry"
            )),
            Self::AuthRequired => Some("Sign in to the agent where it runs, then Retry".into()),
            Self::SandboxLoginRequired { tool: None, .. }
            | Self::ContainerMissing
            | Self::SandboxLoginUnsupported
            | Self::Unknown => None,
        }
    }
}

impl Event {
    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::AgentStartupError {
            message: format!("Authentication required: {}", message.into()),
            cause: Some(StartupCause::AuthRequired),
            scheduled_wake: false,
            native_subject: None,
        }
    }

    /// An [`Event::AgentStartupError`] with no diagnosed cause.
    pub fn startup_error(message: impl Into<String>) -> Self {
        Self::AgentStartupError {
            message: message.into(),
            cause: None,
            scheduled_wake: false,
            native_subject: None,
        }
    }

    /// Whether a client that asked for raw `frames`, failed `handoffs` or both gets this event
    /// raw. Failed handoffs need `handoffs=1`: older clients of the same protocol version
    /// can't decode them.
    pub fn in_raw_stream(&self, frames: bool, handoffs: bool) -> bool {
        match self {
            Self::PromptHandoffFailed { .. } => handoffs,
            _ => frames,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required: Option<String>,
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

/// This daemon's local setup/initialize, assignment, and established-command phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpConnectionPhase {
    Initializing,
    Establishing,
    Established,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpConnectionSource {
    Sdk,
    Control,
    Native,
    RunnerRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpConnectionCause {
    IncomingEnded,
    ReadFailed,
    WriteFailed,
    ProtocolEnded,
    DispatchFailed,
    ForwardPumpEnded,
    StdoutEof,
    ControlProtocolUnknown,
    ControlProtocolIncompatible,
    OwnershipUnconfirmed,
}

/// Why this daemon cannot use the connection; no process-death or recovery authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpConnectionUnavailability {
    pub source: AcpConnectionSource,
    pub cause: AcpConnectionCause,
    pub phase: AcpConnectionPhase,
}

impl AcpConnectionSource {
    /// Semantics of an already-qualified observation, not proof of process
    /// death: refused management attachment does not end retained native work.
    pub fn is_channel_loss(self) -> bool {
        matches!(self, Self::Sdk | Self::Control | Self::Native)
    }
}

/// Optional receipt metadata: missing and null both mean no affirmative receipt.
fn deserialize_optional_receipt<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

/// Opaque incarnation equality, not permission to recover or create a conversation.
/// A restored profile can carry a context from a different physical directory.
/// That context cannot authorize effects in the restored profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeEventContext([u8; 32]);

impl NativeEventContext {
    pub fn capture(
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Self> {
        Self::capture_identity(&row.id, row.created_at, row.lifecycle_generation, storage)
    }

    pub fn capture_identity(
        id: &str,
        created_at: Timestamp,
        lifecycle_generation: u64,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Self> {
        use sha2::{Digest, Sha256};
        let (device, inode) = storage.bound_profile_identity()?;
        let mut digest = Sha256::new();
        digest.update(b"aoe-acp-native-context-v1\0");
        for text in [storage.profile(), id] {
            digest.update((text.len() as u64).to_le_bytes());
            digest.update(text.as_bytes());
        }
        digest.update(device.to_le_bytes());
        digest.update(inode.to_le_bytes());
        digest.update(created_at.as_unix_secs().to_le_bytes());
        digest.update(created_at.subsec_nanos().to_le_bytes());
        digest.update(lifecycle_generation.to_le_bytes());
        Ok(Self(digest.finalize().into()))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum AcpSessionChange {
    Assigned(String),
}

impl AcpSessionChange {
    pub fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::AcpSessionAssigned { acp_session_id, .. } => {
                Some(Self::Assigned(acp_session_id.clone()))
            }
            _ => None,
        }
    }
}

/// Frozen host establishment identity, not permission or message authorship.
/// Actual RPC correlation remains separate from transport-row provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEventOrigin {
    pub context: NativeEventContext,
    pub generation: u64,
    pub attempt_id: crate::acp::establishment::AttemptId,
    pub producer: uuid::Uuid,
    pub owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
}

impl NativeEventOrigin {
    pub fn owned_attempt(
        attempt: &crate::acp::establishment::EstablishmentAttempt,
        owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    ) -> Option<Self> {
        Some(Self {
            context: attempt.context,
            generation: attempt.generation,
            attempt_id: attempt.id,
            producer: attempt.producer?,
            owner,
        })
    }

    pub fn same_physical_row(
        &self,
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<bool> {
        Ok(self.context
            == NativeEventContext::capture_identity(
                &row.id,
                row.created_at,
                self.generation,
                storage,
            )?)
    }
}

/// Authenticated Native transport and physical row witness only.
/// The witnessed attempt does not identify who authored a content message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePhysicalSource {
    pub witness: NativeEventOrigin,
}

impl NativePhysicalSource {
    pub fn from_receipt(
        receipt: &crate::acp::establishment::NativeEstablishmentReceipt,
    ) -> Option<Self> {
        receipt.owner.birth_fingerprint?;
        Some(Self {
            witness: NativeEventOrigin::owned_attempt(&receipt.attempt, Some(receipt.owner))?,
        })
    }
}

/// Exact metadata selection at a controller checkpoint. The general
/// conversation equality intentionally omits ACP identity and route provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeBindingState {
    pub choice: crate::session::ConversationState,
    pub acp_session_id: Option<String>,
    pub fork_pending: Option<String>,
    pub import_pending: Option<bool>,
    pub project_path: String,
    pub agent_name: Option<String>,
    pub agent_provider: Option<String>,
    pub authority: Option<crate::acp::establishment::AuthorityKey>,
    pub sandboxed: bool,
}

impl NativeBindingState {
    pub fn capture(row: &crate::session::Instance) -> Self {
        Self {
            choice: row.conversation_state(),
            acp_session_id: row.acp_session_id.clone(),
            fork_pending: row.fork_pending.clone(),
            import_pending: row.import_pending,
            project_path: row.project_path.clone(),
            agent_name: row.agent_name.clone(),
            agent_provider: row.agent_provider.clone(),
            authority: row.acp_establishment.as_ref().map(|state| state.key()),
            sandboxed: row.is_sandboxed(),
        }
    }

    pub fn matches(&self, row: &crate::session::Instance) -> bool {
        self.selection_matches(row)
            && self.authority == row.acp_establishment.as_ref().map(|state| state.key())
    }

    pub fn selection_matches(&self, row: &crate::session::Instance) -> bool {
        self.choice.matches_checkpoint(row)
            && self.acp_session_id == row.acp_session_id
            && self.fork_pending == row.fork_pending
            && self.import_pending == row.import_pending
            && self.project_path == row.project_path
            && self.agent_name == row.agent_name
            && self.agent_provider == row.agent_provider
            && self.sandboxed == row.is_sandboxed()
    }

    pub fn same_selection(&self, other: &Self) -> bool {
        self.choice.same_checkpoint(&other.choice)
            && self.acp_session_id == other.acp_session_id
            && self.fork_pending == other.fork_pending
            && self.import_pending == other.import_pending
            && self.project_path == other.project_path
            && self.agent_name == other.agent_name
            && self.agent_provider == other.agent_provider
            && self.sandboxed == other.sandboxed
    }
}

impl PartialEq for NativeBindingState {
    fn eq(&self, other: &Self) -> bool {
        self.same_selection(other) && self.authority == other.authority
    }
}

impl Eq for NativeBindingState {}

#[derive(Debug, Clone)]
pub struct NativeObservationScope {
    pub context: NativeEventContext,
    pub choice: Option<std::sync::Arc<NativeBindingState>>,
    pub fence: std::sync::Arc<crate::session::NativeInputFence>,
}

impl NativeObservationScope {
    pub fn capture(
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Self> {
        Self::capture_choice(
            row,
            storage,
            std::sync::Arc::new(NativeBindingState::capture(row)),
        )
    }

    pub fn retarget(
        &self,
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Self> {
        let choice = self
            .choice
            .as_ref()
            .filter(|choice| choice.matches(row))
            .cloned()
            .unwrap_or_else(|| std::sync::Arc::new(NativeBindingState::capture(row)));
        Self::capture_choice(row, storage, choice)
    }

    fn capture_choice(
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
        choice: std::sync::Arc<NativeBindingState>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            context: NativeEventContext::capture(row, storage)?,
            choice: Some(choice),
            fence: crate::session::NativeInputFence::capture_route(
                storage.profile(),
                &row.id,
                row.created_at,
                row.lifecycle_generation,
                false,
                Some(storage.bound_profile_identity()?),
            )?,
        })
    }
}

/// Kept only in the private journal and runtime fold, never public JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeEventSubject {
    pub context: NativeEventContext,
    pub owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    pub kind: NativeSubjectEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeSubjectEvent {
    ChannelReady,
    BindingObserved,
    RuntimeObservation,
    StartupDiagnostic,
    ChannelUnavailable(AcpConnectionUnavailability),
    PromptDiagnostic,
    TurnEnded,
    AdmissionRefusal(crate::process::worker_registry::ControlAdmissionRefusal),
}

impl NativeEventSubject {
    pub fn channel(
        context: NativeEventContext,
        owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
        event: &Event,
    ) -> Self {
        let kind = match event {
            Event::AcpSessionAssigned {
                connection_ready, ..
            } => {
                if *connection_ready {
                    NativeSubjectEvent::ChannelReady
                } else {
                    NativeSubjectEvent::BindingObserved
                }
            }
            Event::AcpConnectionUnavailable {
                source,
                cause,
                phase,
                ..
            } => NativeSubjectEvent::ChannelUnavailable(AcpConnectionUnavailability {
                source: *source,
                cause: *cause,
                phase: *phase,
            }),
            Event::PromptRuntimeError { .. } => NativeSubjectEvent::PromptDiagnostic,
            Event::Stopped { .. } => NativeSubjectEvent::TurnEnded,
            Event::AgentStartupError { .. } => NativeSubjectEvent::StartupDiagnostic,
            _ => NativeSubjectEvent::RuntimeObservation,
        };
        Self {
            context,
            owner,
            kind,
        }
    }

    pub fn owner_is_current(&self, session_id: &str) -> bool {
        if let NativeSubjectEvent::AdmissionRefusal(refusal) = self.kind {
            return crate::process::worker_registry::refusal_still_applies(session_id, &refusal);
        }
        self.owner.is_some_and(|owner| {
            crate::process::worker_registry::load_strict(session_id)
                .ok()
                .flatten()
                .is_some_and(|record| owner.owns_record(&record))
                && crate::process::process_birth_identity(owner.pid)
                    .ok()
                    .flatten()
                    .is_some_and(|birth| {
                        Some(crate::process::process_birth_fingerprint(&birth))
                            == owner.birth_fingerprint
                    })
        })
    }

    pub fn owner_not_replaced(&self, session_id: &str) -> bool {
        let Some(owner) = self.owner.filter(|owner| owner.birth_fingerprint.is_some()) else {
            return false;
        };
        match crate::process::worker_registry::load_strict(session_id) {
            Ok(Some(record)) => owner.owns_record(&record),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    pub fn unavailability_still_applies(&self, session_id: &str) -> bool {
        match self.kind {
            NativeSubjectEvent::AdmissionRefusal(refusal) => {
                crate::process::worker_registry::refusal_still_applies(session_id, &refusal)
            }
            NativeSubjectEvent::ChannelUnavailable(_) => self.owner_not_replaced(session_id),
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct CurrentNativeAvailability {
    pub scope: NativeObservationScope,
    pub owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    pub unavailable: Option<AcpConnectionUnavailability>,
    pub ready: bool,
    pub client: std::sync::Arc<crate::acp::acp_client::AcpClient>,
    pub lifecycle: std::sync::Arc<std::sync::Mutex<crate::acp::runner_lifecycle::LifecycleTable>>,
    pub lease: crate::acp::runner_lifecycle::Lease,
}

impl CurrentNativeAvailability {
    pub fn same_actor(&self, other: &Self) -> bool {
        self.scope.context == other.scope.context
            && self.scope.choice == other.scope.choice
            && self.owner == other.owner
            && self.lease == other.lease
            && std::sync::Arc::ptr_eq(&self.client, &other.client)
    }

    /// Refresh lifecycle/client facts under the Native fence; owner proof is separate.
    /// `selected` compares this frozen choice with the fenced row.
    pub fn refresh(
        &mut self,
        session_id: &str,
        selected: bool,
    ) -> Result<bool, NativeObservationWait> {
        let lifecycle = match self.lifecycle.try_lock() {
            Ok(lifecycle) => lifecycle,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(NativeObservationWait {
                    context: self.scope.context,
                    lock: NativeObservationLock::Lifecycle(self.lifecycle.clone()),
                });
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Ok(false),
        };
        if lifecycle.phase(session_id) != crate::acp::runner_lifecycle::WorkerPhase::Running
            || lifecycle.current_lease(session_id).as_ref() != Some(&self.lease)
            || self.owner != self.client.connected_runner()
        {
            return Ok(false);
        }
        self.ready = selected && self.client.connection_ready();
        self.unavailable = self.client.connection_unavailable();
        self.ready &= self.unavailable.is_none();
        Ok(self.ready
            || self.unavailable.is_some()
            || self.client.initial_prompt_intent_available())
    }

    /// After refresh, qualify ownership under the Native fence without a registry guard.
    pub fn qualify_owner(&self, session_id: &str) -> Result<bool, NativeObservationWait> {
        let Some(owner) = self.owner.filter(|owner| owner.birth_fingerprint.is_some()) else {
            return Ok(false);
        };
        let record = match crate::process::worker_registry::load_strict(session_id) {
            Ok(record) => record,
            Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => {
                return Err(NativeObservationWait {
                    context: self.scope.context,
                    lock: NativeObservationLock::Registry(session_id.to_owned()),
                });
            }
            Err(_) => return Ok(false),
        };
        if self.unavailable.is_some() {
            return Ok(record.is_none_or(|record| owner.owns_record(&record)));
        }
        Ok(record.is_some_and(|record| owner.owns_record(&record))
            && crate::process::process_birth_identity(owner.pid)
                .ok()
                .flatten()
                .is_some_and(|birth| {
                    Some(crate::process::process_birth_fingerprint(&birth))
                        == owner.birth_fingerprint
                }))
    }
    pub fn initial_prompt_attempt(
        &mut self,
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Option<Arc<crate::acp::establishment::EstablishmentAttempt>>> {
        use crate::acp::establishment::{
            AcpEstablishment, CreationStage, EstablishmentAttempt, EstablishmentOrigin,
            EstablishmentRefusal,
        };
        if !row.is_structured()
            || !row.launch_is_finalized()
            || row.archived_at.is_some()
            || row.trashed_at.is_some()
            || row.terminal_handoff.is_some()
            || row.status == crate::session::Status::Stopped
            || row.is_idle_dormant()
            || self.lease.cancellation().is_cancelled()
        {
            return Ok(None);
        }
        let Some(admission) = self.lease.admission() else {
            return Ok(None);
        };
        let Some(expected) = admission.establishment else {
            return Ok(None);
        };
        if !matches!(
            expected.origin,
            EstablishmentOrigin::Creation {
                stage: CreationStage::Admitted
            }
        ) || expected.producer != Some(self.lease.producer_id())
            || admission.generation != expected.generation
        {
            return Ok(None);
        }
        let Some(scope) = admission.native_scope else {
            return Ok(None);
        };
        self.scope = scope;
        let matches = match row.acp_establishment.as_ref() {
            Some(AcpEstablishment::Pending { .. }) => {
                self.scope.context == expected.context
                    && self.scope.choice.as_deref() == Some(&expected.destination)
                    && expected
                        .matches_pending(row, storage)
                        .map_err(|_| EstablishmentRefusal::Unconfirmed)?
            }
            Some(AcpEstablishment::Applied { attempt_id }) if *attempt_id == expected.id => {
                expected.profile == row.source_profile
                    && expected.profile == storage.profile()
                    && expected.session_id == row.id
                    && expected.created_at == row.created_at
                    && expected.generation == row.lifecycle_generation
                    && self
                        .scope
                        .choice
                        .as_ref()
                        .is_some_and(|choice| choice.matches(row))
                    && NativeEventContext::capture(row, storage)
                        .map_err(|_| EstablishmentRefusal::Unconfirmed)?
                        == self.scope.context
                    && self
                        .client
                        .establishment_projection()
                        .is_some_and(|projection| {
                            projection
                                .applied()
                                .is_some_and(|applied| applied.attempt_id == expected.id)
                                && projection.receipt_snapshot().is_some_and(|receipt| {
                                    EstablishmentAttempt::eq(&receipt.attempt, &expected)
                                })
                        })
            }
            _ => false,
        };
        if !matches
            || !self.refresh(&row.id, matches)?
            || self.unavailable.is_some()
            || !self.qualify_owner(&row.id)?
        {
            return Ok(None);
        }
        Ok(Some(expected))
    }
}

#[derive(thiserror::Error)]
#[error("native observation is contended")]
pub struct NativeObservationWait {
    pub context: NativeEventContext,
    lock: NativeObservationLock,
}

impl std::fmt::Debug for NativeObservationWait {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeObservationWait")
            .finish_non_exhaustive()
    }
}

enum NativeObservationLock {
    Native(std::sync::Arc<crate::session::NativeInputFence>),
    Lifecycle(std::sync::Arc<std::sync::Mutex<crate::acp::runner_lifecycle::LifecycleTable>>),
    Registry(String),
}

impl NativeObservationWait {
    pub fn native(scope: &NativeObservationScope) -> Self {
        Self {
            context: scope.context,
            lock: NativeObservationLock::Native(scope.fence.clone()),
        }
    }

    /// Only the contended lock survives into this wait, never a publication guard.
    pub async fn settle(self) -> bool {
        tokio::task::spawn_blocking(move || match self.lock {
            NativeObservationLock::Native(fence) => fence.lock_observation().is_ok(),
            NativeObservationLock::Lifecycle(lifecycle) => lifecycle.lock().is_ok(),
            NativeObservationLock::Registry(session_id) => {
                crate::process::worker_registry::acquire_registry_lock(&session_id).is_ok()
            }
        })
        .await
        .unwrap_or(false)
    }

    pub async fn settle_before(self, deadline: tokio::time::Instant) -> bool {
        tokio::time::Instant::now() < deadline
            && tokio::time::timeout_at(deadline, self.settle())
                .await
                .unwrap_or(false)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NativeAvailabilityProjection {
    pub ready: bool,
    pub unavailable: Option<AcpConnectionUnavailability>,
    pub control_failure: Option<(u64, NativeControlFailure)>,
    pub prompt_wake_eligible: bool,
    pub prepared_retry: bool,
    pub retry_same: bool,
    pub host_prompt_intent: Option<uuid::Uuid>,
    context: Option<NativeEventContext>,
    owner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeControlFailure {
    Prompt,
    Startup,
}

impl NativeAvailabilityProjection {
    pub fn resolve(
        historical: Option<(u64, NativeEventSubject)>,
        context: Option<NativeEventContext>,
        current: Option<&CurrentNativeAvailability>,
        historical_owner_current: bool,
        current_refusal: Option<crate::process::worker_registry::ControlAdmissionRefusal>,
    ) -> Self {
        let Some(context) = context else {
            return Self::default();
        };
        if let Some(current) = current.filter(|current| current.scope.context == context) {
            return Self {
                ready: current.ready && current.unavailable.is_none(),
                unavailable: current.unavailable,
                control_failure: None,
                prompt_wake_eligible: !current.ready
                    && current.unavailable.is_none()
                    && current.client.initial_prompt_intent_available(),
                prepared_retry: false,
                retry_same: false,
                host_prompt_intent: current.client.initial_prompt_identity(),
                context: Some(context),
                owner: current.owner,
            };
        }
        let unavailable = if let Some(refusal) = current_refusal {
            Some(refusal.observation())
        } else {
            historical
                .filter(|(_, subject)| subject.context == context && historical_owner_current)
                .and_then(|(_, subject)| match subject.kind {
                    NativeSubjectEvent::ChannelUnavailable(unavailable)
                        if unavailable.source == AcpConnectionSource::Native =>
                    {
                        Some(unavailable)
                    }
                    NativeSubjectEvent::AdmissionRefusal(refusal) => Some(refusal.observation()),
                    _ => None,
                })
        };
        Self {
            ready: false,
            unavailable,
            control_failure: None,
            context: Some(context),
            prompt_wake_eligible: false,
            prepared_retry: false,
            retry_same: false,
            host_prompt_intent: None,
            owner: current_refusal
                .and_then(|refusal| refusal.owner)
                .or_else(|| historical.and_then(|(_, subject)| subject.owner)),
        }
    }

    pub fn with_prompt_wake_eligibility(mut self, eligible: bool) -> Self {
        self.prompt_wake_eligible =
            eligible && self.context.is_some() && !self.ready && self.unavailable.is_none();
        self
    }

    pub fn context(&self) -> Option<NativeEventContext> {
        self.context
    }
}

impl Event {
    /// Admission refusal describes management, not terminal native work.
    pub fn is_channel_loss(&self) -> bool {
        matches!(self, Self::AcpConnectionUnavailable { source, native_subject, .. }
            if source.is_channel_loss()
                && !native_subject.is_some_and(|subject| matches!(subject.kind, NativeSubjectEvent::AdmissionRefusal(_))))
    }

    pub fn native_subject(&self) -> Option<NativeEventSubject> {
        match self {
            Self::PromptRuntimeError { native_subject, .. }
            | Self::AcpConnectionUnavailable { native_subject, .. }
            | Self::AgentStartupError { native_subject, .. }
            | Self::AcpSessionAssigned { native_subject, .. } => *native_subject,
            _ => None,
        }
    }

    pub fn set_native_subject(&mut self, subject: NativeEventSubject) {
        match self {
            Self::PromptRuntimeError { native_subject, .. }
            | Self::AcpConnectionUnavailable { native_subject, .. }
            | Self::AgentStartupError { native_subject, .. }
            | Self::AcpSessionAssigned { native_subject, .. } => *native_subject = Some(subject),
            _ => {}
        }
    }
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
    /// Set for a `Monitor`, which holds an idle worker but no turn.
    pub monitor: Option<MonitorTask>,
    pub witness: Option<Arc<crate::acp::establishment::NativeResourceWitness>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorTask {
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowAgents {
    pub launched: std::collections::HashSet<String>,
    pub completed: std::collections::HashSet<String>,
    pub resources: HashMap<String, Arc<crate::acp::establishment::NativeResourceWitness>>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<uuid::Uuid>,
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

    pub fn wire_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::RequiresAction => "requires_action",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

/// One subagent session announced by its parent. The event carries the whole
/// merged snapshot, so replay is last-write-wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub session_id: String,
    pub parent_session_id: String,
    #[serde(skip)]
    pub provenance: Option<Arc<crate::acp::event_sender::NativeChildProvenance>>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<uuid::Uuid>,
    #[serde(skip)]
    pub resource_witness: Option<Arc<crate::acp::establishment::NativeResourceWitness>>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_plan_seq: Option<u64>,
    pub todos: Vec<Todo>,
    pub in_flight_tool: Option<ToolCall>,
    pub pending_approvals: Vec<Approval>,
    #[serde(default)]
    pub pending_elicitations: Vec<Elicitation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_decision_nonces: Vec<Nonce>,
    #[serde(default)]
    pub recent_diffs: Vec<DiffPreview>,
    pub thinking: Option<ThinkingSignal>,
    pub rate_limit: Option<RateLimitInfo>,
    #[serde(default)]
    pub usage: Option<SessionUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical_usage: Option<SessionUsage>,
    #[serde(skip)]
    pub operation_effects: crate::acp::operation_effect::OperationEffects,
    /// Separately owned Native root activity; never a main input/callback grant.
    #[serde(default)]
    pub native_autonomous_active: bool,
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
    /// Missing means no recorded unavailability, not affirmative native-channel health.
    #[serde(default)]
    pub connection_unavailable: Option<AcpConnectionUnavailability>,
    /// Only a current, source-qualified channel observation makes this true.
    #[serde(default, deserialize_with = "deserialize_optional_receipt")]
    pub connection_ready: bool,
    /// Live reduced-state envelope metadata for clients only. The server derives
    /// its governor from NativeAvailabilityProjection, never this deserialized
    /// field. Missing/null is unknown; history/cache serialization omits it.
    #[serde(default, skip_serializing)]
    pub prompt_wake_eligible: Option<bool>,
    /// Exact host cancellation identity from the live envelope only; never Native authority.
    #[serde(default, skip_serializing)]
    pub host_prompt_intent: Option<uuid::Uuid>,
    #[serde(skip)]
    pub native_availability: Option<(u64, NativeEventSubject)>,
    #[serde(skip)]
    pub native_control_seq: u64,
    #[serde(default)]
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
    /// Derived lifecycle/resource observation; zero means the default phase is not evidence.
    #[serde(skip)]
    pub sidebar_observation_seq: u64,
    #[serde(skip)]
    pub sidebar_observation_origin: Option<NativeEventOrigin>,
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

/// Version of a persisted fold checkpoint. Bump it whenever `apply_scoped_event`
/// semantics or `AcpState`'s fields change: a checkpoint from another version
/// is discarded and the log replayed from the start. Bump it too when
/// `AcpState::sidebar_status` changes, since boot trusts the stored status.
pub const FOLD_VERSION: u32 = 7;

/// A fold as persisted: `AcpState`'s wire form omits fields the fold needs.
#[derive(Serialize)]
struct CheckpointRef<'a> {
    state: &'a AcpState,
    sidebar_phase: SidebarPhase,
    armed_monitor_worked: bool,
    operation_effects: crate::acp::operation_effect::OperationEffects,
    native_availability: Option<(u64, NativeEventSubject)>,
    native_control_seq: u64,
    sidebar_observation_origin: Option<NativeEventOrigin>,
    sidebar_observation_seq: u64,
    resources: Vec<Option<Arc<crate::acp::establishment::NativeResourceWitness>>>,
    children: Vec<Option<Arc<crate::acp::event_sender::NativeChildProvenance>>>,
}

#[derive(Deserialize)]
struct Checkpoint {
    state: AcpState,
    sidebar_phase: SidebarPhase,
    armed_monitor_worked: bool,
    operation_effects: crate::acp::operation_effect::OperationEffects,
    native_availability: Option<(u64, NativeEventSubject)>,
    native_control_seq: u64,
    sidebar_observation_origin: Option<NativeEventOrigin>,
    sidebar_observation_seq: u64,
    resources: Vec<Option<Arc<crate::acp::establishment::NativeResourceWitness>>>,
    children: Vec<Option<Arc<crate::acp::event_sender::NativeChildProvenance>>>,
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
            operation_effects: _,
            native_availability: _,
            native_control_seq: _,
            sidebar_observation_origin: _,
            sidebar_observation_seq: _,
            current_plan_seq: _,
            original_decision_nonces: _,
            historical_usage: _,
            native_autonomous_active: _,
            connection_unavailable: _,
            connection_ready: _,
            prompt_wake_eligible: _,
            host_prompt_intent: _,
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
            operation_effects: self.operation_effects,
            native_availability: self.native_availability,
            native_control_seq: self.native_control_seq,
            sidebar_observation_origin: self.sidebar_observation_origin,
            sidebar_observation_seq: self.sidebar_observation_seq,
            resources: self
                .background_agents
                .iter()
                .map(|a| a.resource_witness.clone())
                .collect(),
            children: self
                .subagents
                .iter()
                .map(|s| s.provenance.clone())
                .collect(),
            sidebar_phase: *sidebar_phase,
            armed_monitor_worked: armed_monitor.as_ref().is_some_and(|m| m.worked),
        })
    }

    pub fn from_checkpoint(json: &str) -> serde_json::Result<Self> {
        let Checkpoint {
            mut state,
            operation_effects,
            native_availability,
            native_control_seq,
            sidebar_observation_origin,
            sidebar_observation_seq,
            resources,
            children,
            sidebar_phase,
            armed_monitor_worked,
        } = serde_json::from_str(json)?;
        state.sidebar_phase = sidebar_phase;
        state.operation_effects = operation_effects;
        state.native_availability = native_availability;
        state.native_control_seq = native_control_seq;
        state.sidebar_observation_origin = sidebar_observation_origin;
        state.sidebar_observation_seq = sidebar_observation_seq;
        for (agent, witness) in state.background_agents.iter_mut().zip(resources) {
            agent.resource_witness = witness;
        }
        for (child, provenance) in state.subagents.iter_mut().zip(children) {
            child.provenance = provenance;
        }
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
pub const RATE_LIMIT_EXHAUSTED_RETRIES_REASON: &str = "rate_limit_exhausted_retries";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptHandoffOutcome {
    /// The agent never got the prompt.
    Refused,
    /// The agent may have acted on it.
    Unknown,
}

/// Why a stored prompt has no confirmed handoff to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptHandoffFailure {
    pub outcome: PromptHandoffOutcome,
    pub reason: String,
    /// The seq the prompt was stored at. A retry under the same id has its own.
    pub attempt: u64,
}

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
        /// Adopted only while the call has no parent yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
        /// A header the agent profile builds once the call's input arrives.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_presentation: Option<ToolPresentation>,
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
        #[serde(default, skip_serializing)]
        native_subject: Option<NativeEventSubject>,
    },
    /// The local owner can no longer use this ACP connection.
    AcpConnectionUnavailable {
        source: AcpConnectionSource,
        cause: AcpConnectionCause,
        phase: AcpConnectionPhase,
        #[serde(default, skip_serializing)]
        native_subject: Option<NativeEventSubject>,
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
        #[serde(default, skip_serializing)]
        native_subject: Option<NativeEventSubject>,
        /// Set when aoe knows why, so clients never match `message` text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<StartupCause>,
        /// The launch ran only to deliver a due scheduled prompt; the wake budget counts it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        scheduled_wake: bool,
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
    /// The Daemon stored a prompt but its handoff to the agent failed. `row_id` is the
    /// prompt's transcript row; a retry under the same id replaces the row.
    PromptHandoffFailed {
        row_id: String,
        failure: PromptHandoffFailure,
    },
    /// Native ACP session id admitted by a successful new, load, fork, or
    /// resume. The server listener persists it on `Instance.acp_session_id` so
    /// the next spawn can `session/load`.
    AcpSessionAssigned {
        acp_session_id: String,
        /// Qualified local admission, not registry identity or historical backfill.
        #[serde(
            default,
            deserialize_with = "deserialize_optional_receipt",
            skip_serializing_if = "std::ops::Not::not"
        )]
        connection_ready: bool,
        #[serde(default, skip_serializing)]
        native_subject: Option<NativeEventSubject>,
    },
    /// A new native context boundary, without erasing transcript history.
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
    /// The task an armed monitor runs as, which is what ends it.
    MonitorTaskStarted {
        tool_call_id: String,
        task_id: String,
        /// `None` keeps the limit the arm had.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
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

    /// Historical notices never grant current channel health or recovery authority.
    pub fn apply_native_availability(&mut self, projection: NativeAvailabilityProjection) {
        if projection.ready
            && projection.unavailable.is_none()
            && projection.owner.is_some()
            && self.sidebar_phase == SidebarPhase::Error
            && self.operation_error.is_none()
            && self.native_availability.is_some_and(|(_, subject)| {
                Some(subject.context) == projection.context
                    && subject.owner == projection.owner
                    && matches!(
                        subject.kind,
                        NativeSubjectEvent::ChannelUnavailable(unavailable)
                            if unavailable.source.is_channel_loss()
                    )
            })
        {
            // Only qualified current readiness can heal this same owner's loss.
            self.heal_sidebar_phase();
        }
        self.connection_ready = projection.ready;
        self.connection_unavailable = projection.unavailable;
        if let Some((seq, failure)) = projection
            .control_failure
            .filter(|(seq, _)| *seq > self.native_control_seq)
        {
            self.native_control_seq = seq;
            self.sidebar_observation_seq = seq;
            self.sidebar_observation_origin = None;
            self.end_turn("aborted");
            if failure == NativeControlFailure::Startup {
                self.sidebar_phase = SidebarPhase::Error;
            }
        }
        if self
            .connection_unavailable
            .is_some_and(|unavailable| unavailable.source.is_channel_loss())
        {
            self.retire_unavailable_controls();
        }
    }
    /// Queue delivery ignores background work, but never overlaps a foreground turn.
    pub fn accepts_queue_drain(&self) -> bool {
        !self.turn_active
            && !self.native_autonomous_active
            && self.connection_unavailable.is_none()
            && (self.sidebar_phase == SidebarPhase::Idle
                || (matches!(
                    self.sidebar_phase,
                    SidebarPhase::Error | SidebarPhase::PromptFailed
                ) && self.connection_ready))
            && !self.cancelling
            && !self.has_pending_request()
            && !self.compacting
    }

    /// Main-turn status plus background and child display state, without granting input authority.
    pub fn sidebar_status(&self) -> Status {
        if self.connection_unavailable.is_some() {
            return Status::Error;
        }
        match self.sidebar_phase {
            SidebarPhase::Error
            | SidebarPhase::PromptFailed
            | SidebarPhase::PromptFailedDisconnected => Status::Error,
            SidebarPhase::Waiting => Status::Waiting,
            // Subagent and late parent events re-arm `Active` while a question is open.
            SidebarPhase::Active if self.has_pending_request() => Status::Waiting,
            SidebarPhase::Active => Status::Running,
            SidebarPhase::Idle
                if self.has_qualified_background_work()
                    || self.native_autonomous_active
                    || self.subagents.iter().any(|child| child.state.is_active()) =>
            {
                Status::Running
            }
            SidebarPhase::Idle => Status::Idle,
        }
    }

    pub fn prompt_failed(&self) -> bool {
        matches!(
            self.sidebar_phase,
            SidebarPhase::PromptFailed | SidebarPhase::PromptFailedDisconnected
        )
    }

    fn has_pending_request(&self) -> bool {
        !self.pending_approvals.is_empty() || !self.pending_elicitations.is_empty()
    }

    fn has_qualified_background_work(&self) -> bool {
        self.background_tasks
            .iter()
            .any(|task| task.resource_ref.is_some() && task.status == BackgroundTaskStatus::Running)
            || self
                .background_agents
                .iter()
                .any(|agent| agent.resource_ref.is_some() && agent.ended_at.is_none())
    }

    pub fn restore_autonomous(
        &mut self,
        identity: &crate::acp::event_sender::NativeAutonomousIdentity,
        active: bool,
    ) {
        self.operation_effects.restore_autonomous(identity, active);
        self.native_autonomous_active = active;
    }

    pub fn apply_scoped_event(
        &mut self,
        seq: u64,
        event: &Event,
        metadata: &crate::acp::event_sender::EventMetadata,
    ) -> Result<u64, StateError> {
        use crate::acp::operation_effect::ControlKind;
        if let Event::SubagentUpdated { subagent, at } = event {
            let mut record = subagent.clone();
            record.provenance = metadata.child_provenance.clone();
            self.apply_subagent(record, *at);
            self.cap_finished_background_agents();
            self.last_seq = seq;
            self.updated_at = Timestamp::now();
            return Ok(seq);
        }
        let previous = self.operation_effects.active();
        let kind = ControlKind::from_event(event);
        let effect = self.operation_effects.apply(kind, metadata);
        self.native_autonomous_active = self.operation_effects.autonomous_open();
        if metadata.native_autonomous.is_some() {
            self.last_seq = seq;
            self.updated_at = Timestamp::now();
            return Ok(seq);
        }
        if effect.applies_state() {
            if kind == ControlKind::TurnStart && metadata.observes_native_idle_boundary() {
                // Publish busy state without admitting a prompt or clearing a park.
                self.turn_active = true;
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
                self.sidebar_observation_seq = seq;
                self.sidebar_observation_origin = metadata.native_origin;
            }
            if matches!(kind, ControlKind::Admission)
                && self.operation_effects.active().is_some()
                && self.operation_effects.active() != previous
            {
                self.open_turn();
                self.native_control_seq = self.native_control_seq.max(seq);
            }
            return self.apply_current_event(
                seq,
                event,
                kind,
                metadata.native_origin,
                metadata.clear_after_seq,
            );
        } else {
            match event {
                Event::PlanUpdated { .. }
                | Event::PlanRemoved { .. }
                | Event::TodoListUpdated { .. }
                | Event::DiffEmitted { .. }
                | Event::SessionNotice { .. }
                | Event::WorkflowRunStarted { .. }
                | Event::WorkflowRunProgress { .. }
                | Event::WorkflowRunFinished { .. }
                | Event::WakeupScheduled { .. }
                | Event::MonitorArmed { .. } => {
                    return self.apply_current_event(
                        seq,
                        event,
                        kind,
                        metadata.native_origin,
                        metadata.clear_after_seq,
                    );
                }
                Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }
                    if metadata.host_action =>
                {
                    self.armed_monitor = None;
                }
                Event::UsageUpdated { usage } => self.historical_usage = Some(usage.clone()),
                // Pre-scope conversation boundaries still delimit display history.
                // They cannot settle a turn, callback, park, or channel observation.
                Event::SessionCleared
                    if metadata.scope
                        == crate::acp::event_sender::EventScope::LegacyUnqualified =>
                {
                    self.clear_automation_display();
                    self.clear_conversation_display(None);
                }
                Event::AgentSwitched { from, to, reason }
                    if metadata.scope
                        == crate::acp::event_sender::EventScope::LegacyUnqualified =>
                {
                    self.clear_conversation_display(None);
                    self.session_notices.clear();
                    self.record_agent_switch(from.clone(), to.clone(), reason.clone());
                }
                Event::ApprovalResolved { nonce, .. } => self
                    .pending_approvals
                    .retain(|approval| approval.nonce != *nonce),
                Event::ElicitationResolved { nonce, .. } => self
                    .pending_elicitations
                    .retain(|elicitation| elicitation.nonce != *nonce),
                Event::BackgroundAgentLaunched { agent_id, .. } => {
                    let existing = self
                        .background_agents
                        .iter()
                        .find(|agent| agent.agent_id == *agent_id);
                    if metadata.resource_ref.is_some()
                        || existing.is_none_or(|agent| agent.resource_ref.is_none())
                    {
                        self.apply_current_event(
                            seq,
                            event,
                            kind,
                            metadata.native_origin,
                            metadata.clear_after_seq,
                        )?;
                        if let Some(agent) = self
                            .background_agents
                            .iter_mut()
                            .find(|agent| agent.agent_id == *agent_id)
                        {
                            agent.resource_ref = metadata.resource_ref;
                            agent.resource_witness = metadata.resource_witness.clone();
                            if let Some(child) = self
                                .subagents
                                .iter()
                                .find(|child| agent.accepts_child(child))
                            {
                                agent.reconcile(child, agent.started_at);
                            }
                        }
                        if metadata.resource_ref.is_some() {
                            self.sidebar_observation_seq = seq;
                            self.sidebar_observation_origin = metadata.native_origin;
                        }
                    }
                }
                Event::BackgroundAgentProgress { agent_id, .. }
                | Event::BackgroundAgentCompleted { agent_id, .. } => {
                    if self.background_agents.iter().any(|agent| {
                        agent.agent_id == *agent_id && agent.resource_ref == metadata.resource_ref
                    }) {
                        self.apply_current_event(
                            seq,
                            event,
                            kind,
                            metadata.native_origin,
                            metadata.clear_after_seq,
                        )?;
                        if metadata.resource_ref.is_some() {
                            self.sidebar_observation_seq = seq;
                            self.sidebar_observation_origin = metadata.native_origin;
                        }
                    }
                }
                Event::BackgroundTaskStarted { task_id, .. } => {
                    let existing = self
                        .background_tasks
                        .iter()
                        .find(|task| task.task_id == *task_id);
                    if metadata.resource_ref.is_some()
                        || existing.is_none_or(|task| task.resource_ref.is_none())
                    {
                        self.apply_current_event(
                            seq,
                            event,
                            kind,
                            metadata.native_origin,
                            metadata.clear_after_seq,
                        )?;
                        if let Some(task) = self
                            .background_tasks
                            .iter_mut()
                            .find(|task| task.task_id == *task_id)
                        {
                            task.resource_ref = metadata.resource_ref;
                        }
                        if metadata.resource_ref.is_some() {
                            self.sidebar_observation_seq = seq;
                            self.sidebar_observation_origin = metadata.native_origin;
                        }
                    }
                }
                Event::BackgroundTaskFinished { task_id, .. }
                    if self.background_tasks.iter().any(|task| {
                        task.task_id == *task_id && task.resource_ref == metadata.resource_ref
                    }) =>
                {
                    self.apply_current_event(
                        seq,
                        event,
                        kind,
                        metadata.native_origin,
                        metadata.clear_after_seq,
                    )?;
                    if metadata.resource_ref.is_some() {
                        self.sidebar_observation_seq = seq;
                        self.sidebar_observation_origin = metadata.native_origin;
                    }
                }
                _ => {}
            }
        }
        self.last_seq = seq;
        self.updated_at = Timestamp::now();
        Ok(seq)
    }

    fn apply_current_event(
        &mut self,
        seq: u64,
        event: &Event,
        kind: crate::acp::operation_effect::ControlKind<'_>,
        origin: Option<NativeEventOrigin>,
        clear_after_seq: Option<u64>,
    ) -> Result<u64, StateError> {
        let previous_sidebar_phase = self.sidebar_phase;
        let closes_native = match &event {
            Event::AcpConnectionUnavailable { .. } => event.is_channel_loss(),
            Event::AgentStartupError {
                native_subject: Some(subject),
                ..
            } => matches!(subject.kind, NativeSubjectEvent::ChannelUnavailable(_)),
            _ => false,
        };
        if matches!(
            &event,
            Event::UserPromptSent { .. }
                | Event::UserDiffCommentsPrompt { .. }
                | Event::Stopped { .. }
                | Event::PromptRuntimeError { .. }
                | Event::SessionContextReset { .. }
                | Event::SessionCleared
                | Event::AgentSwitched { .. }
        ) {
            self.native_control_seq = seq;
        }
        match event {
            Event::PlanUpdated { plan } => {
                self.current_plan = Some(plan.clone());
                self.current_plan_seq = Some(seq);
            }
            Event::PlanRemoved { plan_id } => {
                if self
                    .current_plan
                    .as_ref()
                    .is_some_and(|plan| &plan.plan_id == plan_id)
                {
                    self.current_plan = None;
                }
            }
            Event::TodoListUpdated { todos } => self.todos = todos.clone(),
            Event::ToolCallStarted { tool_call } => {
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
                self.start_tool_call(tool_call.clone())
            }
            Event::ToolCallCompleted { tool_call_id, .. } => {
                if self
                    .in_flight_tool
                    .as_ref()
                    .is_some_and(|t| t.id == *tool_call_id)
                {
                    self.in_flight_tool = None;
                }
                if self.compaction_tool_id.as_ref() == Some(tool_call_id) {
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
                parent_tool_call_id,
                tool_presentation,
            } => {
                if let Some(tool) = self
                    .in_flight_tool
                    .as_mut()
                    .filter(|t| t.id == *tool_call_id)
                {
                    if let Some(title) = title {
                        tool.name = title.clone();
                    }
                    if let Some(args_preview) = args_preview {
                        // An uncut preview means the prompt is no longer oversized; a cut
                        // one with no prompt is a deduplicated repeat of the stored prompt.
                        if prompt.is_some() || !args_preview.ends_with(ARGS_CUT_MARKER) {
                            tool.prompt.clone_from(prompt);
                        }
                        tool.args_preview = args_preview.clone();
                    }
                    if let Some(started_at) = started_at {
                        tool.started_at = *started_at;
                    }
                    if let Some(diffs) = diffs {
                        tool.diffs = diffs.clone();
                    }
                    if tool.parent_tool_call_id.is_none() {
                        tool.parent_tool_call_id.clone_from(parent_tool_call_id);
                    }
                    tool.tool_presentation = ToolPresentation::merged(
                        tool_presentation.as_ref(),
                        tool.tool_presentation.as_ref(),
                    );
                }
            }
            Event::ApprovalRequested { approval } => {
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Waiting;
                }
                self.pending_approvals.push(approval.clone())
            }
            Event::ApprovalResolved { nonce, .. } => {
                let pos = self
                    .pending_approvals
                    .iter()
                    .position(|a| a.nonce == *nonce)
                    .ok_or_else(|| StateError::UnknownApprovalNonce(nonce.clone()))?;
                if self.pending_approvals.remove(pos).resolved.is_some() {
                    return Err(StateError::ApprovalAlreadyResolved(nonce.clone()));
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
                self.pending_elicitations.push(elicitation.clone())
            }
            Event::ElicitationResolved { nonce, .. } => {
                self.pending_elicitations.retain(|e| e.nonce != *nonce);
                if !self.sidebar_phase.is_error() {
                    self.sidebar_phase = SidebarPhase::Active;
                }
            }
            Event::DiffEmitted { diff } => {
                self.recent_diffs.push(diff.clone());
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
            Event::RateLimit { info } => self.rate_limit = Some(info.clone()),
            Event::SessionNotice {
                severity,
                title,
                description,
                key,
            } => {
                let notice = SessionNotice {
                    id: notice_id(key.as_deref(), seq),
                    severity: severity.clone(),
                    title: title.clone(),
                    description: description.clone(),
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
            Event::UsageUpdated { usage } => self.usage = Some(usage.clone()),
            Event::ModeChanged { mode } => self.mode = *mode,
            Event::ModesAvailable {
                current_mode_id,
                modes,
            } => {
                self.available_modes = modes.clone();
                self.current_mode_id = Some(current_mode_id.clone());
            }
            Event::CurrentModeChanged { current_mode_id } => {
                self.current_mode_id = Some(current_mode_id.clone())
            }
            Event::AuthStatusUpdated { status } => self.auth_status = status.clone(),
            Event::AvailableCommandsUpdated { commands } => {
                self.available_commands = commands.clone()
            }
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
                self.config_options = options.clone();
            }
            Event::ConfigOptionSwitchFailed {
                config_id,
                value,
                reason,
            } => {
                self.config_option_switch_failed = Some(ConfigOptionSwitchFailure {
                    config_id: config_id.clone(),
                    value: value.clone(),
                    reason: reason.clone(),
                });
            }
            Event::PromptRuntimeError { evidence, .. } => {
                self.operation_error = *evidence;
                self.end_turn("prompt_failed");
            }
            Event::AcpConnectionUnavailable {
                source,
                cause,
                phase,
                native_subject,
            } => {
                let unavailable = AcpConnectionUnavailability {
                    source: *source,
                    cause: *cause,
                    phase: *phase,
                };
                self.native_availability = native_subject.map(|subject| (seq, subject));
                self.connection_unavailable = Some(unavailable);
                self.connection_ready = false;
            }
            Event::AgentStartupError {
                native_subject: Some(subject),
                ..
            } => {
                match subject.kind {
                    NativeSubjectEvent::ChannelUnavailable(unavailable) => {
                        self.connection_unavailable = Some(unavailable);
                        self.native_availability = Some((seq, *subject));
                    }
                    NativeSubjectEvent::AdmissionRefusal(refusal) => {
                        let unavailable = refusal.observation();
                        self.connection_unavailable = Some(unavailable);
                        self.native_availability = Some((seq, *subject));
                    }
                    NativeSubjectEvent::ChannelReady => {
                        self.native_availability = Some((seq, *subject));
                    }
                    NativeSubjectEvent::PromptDiagnostic => {
                        self.turn_active = false;
                        self.cancelling = false;
                        self.sidebar_phase = SidebarPhase::PromptFailed;
                    }
                    NativeSubjectEvent::TurnEnded => {
                        self.end_turn("aborted");
                        self.native_control_seq = seq;
                    }
                    NativeSubjectEvent::StartupDiagnostic => {
                        self.turn_active = false;
                        self.cancelling = false;
                        self.sidebar_phase = SidebarPhase::Error;
                    }
                    NativeSubjectEvent::BindingObserved
                    | NativeSubjectEvent::RuntimeObservation => {}
                }
                self.connection_ready = false;
            }
            Event::AgentStartupError { .. } => {
                self.turn_active = false;
                self.clear_turn_token();
                self.cancelling = false;
                self.mark_connection_error();
            }
            Event::CancelRequested { .. } => self.cancelling = true,
            Event::Stopped { reason, .. } => self.end_turn(reason),
            Event::IncompatibleAgent { detail } => {
                self.startup_error = Some(detail.clone());
                self.mark_connection_error();
            }
            Event::IntegrationLost { reason } => {
                self.integration_lost = Some(reason.clone());
                self.turn_active = false;
                self.clear_turn_token();
                self.cancelling = false;
                self.mark_connection_error();
            }
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. } => self.open_turn(),
            Event::PromptCapabilities { steering, .. } => self.steering = *steering,
            Event::AcpSessionAssigned {
                connection_ready,
                native_subject,
                ..
            } => {
                if *connection_ready
                    && native_subject
                        .is_some_and(|subject| subject.kind == NativeSubjectEvent::ChannelReady)
                {
                    self.connection_unavailable = None;
                    self.native_availability = native_subject.map(|subject| (seq, subject));
                    self.startup_error = None;
                    self.integration_lost = None;
                    self.rate_limit = None;
                    // A degraded worker re-asserts the notice after assignment.
                    let degraded = notice_id(Some(PROXY_DEGRADED_NOTICE_KEY), 0);
                    let setup = notice_id(Some(ADAPTER_SETUP_NOTICE_KEY), 0);
                    self.session_notices
                        .retain(|n| n.id != degraded && !(n.id == setup && n.severity == "error"));
                    if self.sidebar_phase == SidebarPhase::PromptFailedDisconnected {
                        self.sidebar_phase = SidebarPhase::PromptFailed;
                    } else {
                        self.heal_sidebar_phase();
                    }
                }
            }
            Event::RateLimitAutoResumed { .. } => self.heal_sidebar_phase(),
            Event::SessionContextReset { .. } => {
                self.clear_automation_display();
                self.usage = None;
            }
            // Clears the conversation; adapter-scoped commands, modes and
            // selectors are never re-announced, so they stay.
            Event::SessionCleared => {
                self.clear_automation_display();
                self.operation_error = None;
                self.clear_failed_prompt();
                self.clear_conversation_display(clear_after_seq);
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
            Event::AgentSwitched { from, to, reason } => {
                self.switch_agent(from.clone(), to.clone(), reason.clone())
            }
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
                let record = BackgroundAgentRecord {
                    agent_id: agent_id.clone(),
                    resource_ref: None,
                    resource_witness: None,
                    tool_call_id: tool_call_id.clone(),
                    description: description.clone(),
                    prompt: prompt.clone(),
                    model: model.clone(),
                    workflow: workflow.clone(),
                    status: BackgroundAgentStatus::Running,
                    started_at: *started_at,
                    ended_at: None,
                    tool_count: 0,
                    tools: Vec::new(),
                    last_tool: None,
                    last_text: None,
                    result: None,
                    warning: None,
                };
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
                // Stalled is non-terminal, but ended records must never reopen.
                if let Some(a) = self
                    .background_agent(agent_id)
                    .filter(|a| a.ended_at.is_none() && !a.status.is_terminal())
                {
                    a.status = *status;
                    a.tool_count = *tool_count;
                    replace_if_some(&mut a.last_tool, last_tool.clone());
                    replace_if_some(&mut a.last_text, last_text.clone());
                    if !tools.is_empty() {
                        a.tools = tools.clone();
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
                if let Some(a) = self.background_agent(agent_id) {
                    a.status = *status;
                    a.ended_at = Some(*ended_at);
                    replace_if_some(&mut a.result, result.clone());
                    replace_if_some(&mut a.warning, warning.clone());
                    if !tools.is_empty() {
                        a.tools = tools.clone();
                    }
                }
                self.cap_finished_background_agents();
            }
            Event::SubagentUpdated { subagent, at } => self.apply_subagent(subagent.clone(), *at),
            Event::BackgroundTaskStarted {
                task_id,
                tool_call_id,
                description,
                workflow,
                started_at,
            } => {
                // A reused task id replaces whatever run held it.
                self.close_workflow_run(task_id, None);
                self.background_tasks.retain(|t| t.task_id != *task_id);
                self.background_tasks.push(BackgroundTaskRecord {
                    resource_ref: None,
                    task_id: task_id.clone(),
                    command: workflow
                        .as_ref()
                        .map_or(description.clone().unwrap_or_default(), |workflow| {
                            workflow.name.clone()
                        }),
                    status: BackgroundTaskStatus::Running,
                    exit_code: None,
                    started_at: *started_at,
                    ended_at: None,
                    workflow: workflow.is_some(),
                });
                if let (Some(workflow), Some(tool_call_id)) = (workflow, tool_call_id) {
                    self.workflow_runs.push(WorkflowRunRecord {
                        task_id: task_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        name: workflow.name.clone(),
                        summary: workflow.summary.clone(),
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
                self.close_workflow_run(task_id, *ended_at);
                if let Some(task) = self
                    .background_tasks
                    .iter_mut()
                    .find(|t| t.task_id == *task_id && t.status == BackgroundTaskStatus::Running)
                {
                    task.status = status
                        .filter(|s| *s != BackgroundTaskStatus::Running)
                        .unwrap_or(BackgroundTaskStatus::Completed);
                    task.exit_code = *exit_code;
                    task.ended_at = *ended_at;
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
                if !self.lifecycle_runs.iter().any(|r| r.run_id == *run_id) {
                    self.lifecycle_runs.push(LifecycleRunRecord {
                        run_id: run_id.clone(),
                        progress: None,
                        started_at: *started_at,
                    });
                }
            }
            Event::WorkflowRunProgress { run_id, progress } => {
                match self.lifecycle_runs.iter_mut().find(|r| r.run_id == *run_id) {
                    Some(run) => run.progress = Some(progress.clone()),
                    None => self.lifecycle_runs.push(LifecycleRunRecord {
                        run_id: run_id.clone(),
                        progress: Some(progress.clone()),
                        started_at: None,
                    }),
                }
            }
            Event::WorkflowRunFinished { run_id } => {
                self.lifecycle_runs.retain(|r| r.run_id != *run_id);
            }
            Event::WakeupScheduled { at, reason, .. } => {
                self.pending_wakeup = Some(PendingWakeup {
                    at: *at,
                    reason: reason.clone(),
                });
            }
            Event::MonitorArmed { description, .. } => {
                self.armed_monitor = Some(ArmedMonitor {
                    description: description.clone(),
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
            | Event::MonitorTaskStarted { .. }
            | Event::ConversationSummary { .. }
            | Event::ConversationCompactionSummary { .. }
            | Event::PromptHandoffFailed { .. } => {}
            Event::TurnStarted {
                generation,
                ordinal,
            } => {
                self.turn_seq = Some(seq);
                self.turn_identity = Some(TurnIdentity {
                    generation: *generation,
                    ordinal: *ordinal,
                });
            }
        }
        if closes_native {
            self.retire_unavailable_controls();
            self.sidebar_phase = SidebarPhase::Error;
        }
        use crate::acp::operation_effect::ControlKind;
        let passive_heal = matches!(
            event,
            Event::AcpSessionAssigned { .. } | Event::RateLimitAutoResumed { .. }
        );
        if matches!(
            kind,
            ControlKind::Cleared | ControlKind::ContextReset | ControlKind::Switched
        ) || (passive_heal && self.sidebar_phase != previous_sidebar_phase)
        {
            if self.sidebar_phase == SidebarPhase::Idle && !self.has_qualified_background_work() {
                self.sidebar_observation_seq = 0;
                self.sidebar_observation_origin = None;
            }
        } else if matches!(
            kind,
            ControlKind::Admission
                | ControlKind::Diagnostic
                | ControlKind::Stopped(_)
                | ControlKind::AgentWork
                | ControlKind::Unavailable { .. }
        ) || (self.sidebar_phase != previous_sidebar_phase && !passive_heal)
        {
            self.sidebar_observation_seq = seq;
            self.sidebar_observation_origin = origin;
        }
        self.last_seq = seq;
        self.updated_at = Timestamp::now();
        Ok(self.last_seq)
    }

    /// These are actionable callback metadata, not transcript/history or a
    /// fabricated permission decision. Ordinary request failure never calls this.
    fn retire_unavailable_controls(&mut self) {
        self.turn_active = false;
        self.cancelling = false;
        self.compacting = false;
        self.compaction_tool_id = None;
        self.in_flight_tool = None;
        self.thinking = None;
        self.pending_approvals.clear();
        self.pending_elicitations.clear();
        self.original_decision_nonces.clear();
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
            // A repeated start frame for the same call keeps the diffs, parent and memory
            // recall an earlier frame attached.
            Some(existing) if existing.id == tool_call.id => {
                let diffs = std::mem::take(&mut existing.diffs);
                let parent = existing.parent_tool_call_id.take();
                let recall = existing.memory_recall.take();
                *existing = tool_call;
                if existing.diffs.is_empty() {
                    existing.diffs = diffs;
                }
                existing.parent_tool_call_id = existing.parent_tool_call_id.take().or(parent);
                existing.memory_recall = existing.memory_recall.take().or(recall);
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

    pub fn clear_turn_token(&mut self) {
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
        if self.sidebar_phase == SidebarPhase::Error && self.operation_error.is_none() {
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
        if matches!(reason, "prompt_failed" | "prompt_rejected" | "aborted") {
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

    fn clear_automation_display(&mut self) {
        self.lifecycle_runs.clear();
        self.pending_wakeup = None;
        self.armed_monitor = None;
    }

    fn clear_conversation_display(&mut self, clear_after_seq: Option<u64>) {
        self.usage = None;
        self.historical_usage = None;
        if clear_after_seq.is_none_or(|cut| self.current_plan_seq.is_none_or(|seq| seq <= cut)) {
            self.current_plan = None;
            self.current_plan_seq = None;
        }
        self.mode = SessionMode::Default;
    }

    /// The new backend knows nothing of the prior agent's session or capabilities.
    fn switch_agent(&mut self, from: String, to: String, reason: String) {
        self.clear_conversation_display(None);
        self.rate_limit = None;
        self.operation_error = None;
        self.clear_failed_prompt();
        // The prior agent's advisories say nothing about the new one.
        self.session_notices.clear();
        self.integration_lost = None;
        self.in_flight_tool = None;
        self.thinking = None;
        self.pending_approvals = Vec::new();
        self.pending_elicitations = Vec::new();
        self.available_commands = Vec::new();
        self.available_modes = Vec::new();
        self.current_mode_id = None;
        self.original_decision_nonces.clear();
        self.config_options = Vec::new();
        self.config_option_switch_failed = None;
        self.subagents = Vec::new();
        self.pending_wakeup = None;
        self.armed_monitor = None;
        self.record_agent_switch(from, to, reason);
    }

    fn record_agent_switch(&mut self, from: String, to: String, reason: String) {
        self.agent = AgentName(to.clone());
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
                .find(|a| a.tool_call_id == tool_call_id && a.accepts_child(&subagent))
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

/// Whether applying a scoped event can change a field a client reads from the control snapshot.
pub fn projects_control_state(event: &Event) -> bool {
    match event {
        Event::AcpConnectionUnavailable { .. } => event.is_channel_loss(),
        Event::AgentMessageChunk { .. }
        | Event::SessionTitleSuggested { .. }
        | Event::ToolCallContent { .. }
        | Event::ModeSwitchFailed { .. }
        | Event::RawAgentUpdate { .. }
        | Event::MonitorTaskStarted { .. }
        | Event::ConversationSummary { .. }
        | Event::ConversationCompactionSummary { .. }
        | Event::PromptHandoffFailed { .. } => false,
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
    fn accepts_child(&self, child: &SubagentRecord) -> bool {
        let (Some(resource), Some(provenance)) = (
            self.resource_witness.as_deref(),
            child.provenance.as_deref(),
        ) else {
            return false;
        };
        self.resource_ref == Some(resource.allocation)
            && resource.origin == provenance.origin
            && &resource.native_session_id == provenance.root()
            && &resource.native_session_id == provenance.parent()
            && child.session_id == provenance.child().0.as_ref()
            && child.parent_session_id == provenance.parent().0.as_ref()
            && child.parent_tool_call_id.as_deref() == Some(self.tool_call_id.as_str())
    }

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
#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use super::Event;

    pub fn prompt(text: &str) -> Event {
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

    /// The failed handoff of the prompt stored at `attempt` without an id.
    pub fn handoff_failed(attempt: u64) -> Event {
        Event::PromptHandoffFailed {
            row_id: format!("user-seq-{attempt}"),
            failure: super::PromptHandoffFailure {
                outcome: super::PromptHandoffOutcome::Refused,
                reason: "worker gone".into(),
                attempt,
            },
        }
    }

    pub fn chunk(text: &str) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: None,
        }
    }

    pub fn stopped(reason: &str) -> Event {
        Event::Stopped {
            reason: reason.into(),
            initiator: None,
        }
    }

    #[cfg(test)]
    pub fn tool_started(id: &str) -> Event {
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
                tool_presentation: None,
                diffs: Vec::new(),
            },
        }
    }

    #[cfg(test)]
    pub fn form_elicitation(tool_call_id: &str) -> Event {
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
    #[cfg(test)]
    pub fn comparable(state: &super::AcpState) -> String {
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
            AgentName("pi".into()),
            Some("claude-opus-4-7".into()),
        )
    }

    fn applied(events: impl IntoIterator<Item = Event>) -> AcpState {
        let mut s = fresh_state();
        for event in events {
            s.apply_scoped_event(
                s.last_seq.saturating_add(1),
                &event,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        }
        s
    }

    fn current_session_metadata() -> crate::acp::event_sender::EventMetadata {
        crate::acp::event_sender::EventMetadata {
            scope: crate::acp::event_sender::EventScope::SessionCurrent,
            ..crate::acp::event_sender::EventMetadata::history()
        }
    }

    // Model qualified current session events; background resources remain historical.
    fn applied_current_session(events: impl IntoIterator<Item = Event>) -> AcpState {
        let mut state = fresh_state();
        for event in events {
            let metadata = match &event {
                Event::BackgroundAgentLaunched { .. }
                | Event::BackgroundAgentProgress { .. }
                | Event::BackgroundAgentCompleted { .. }
                | Event::BackgroundTaskStarted { .. }
                | Event::BackgroundTaskFinished { .. } => {
                    crate::acp::event_sender::EventMetadata::history()
                }
                _ => current_session_metadata(),
            };
            state
                .apply_scoped_event(state.last_seq + 1, &event, &metadata)
                .unwrap();
        }
        state
    }

    #[test]
    fn historical_session_reports_do_not_grant_current_control_state() {
        let state = applied([
            Event::AuthStatusUpdated {
                status: Some(auth(AuthStatusKind::Account, "historical account")),
            },
            config_options("claude-sonnet-4-6"),
            caps(true),
            prompt("historical request"),
            Event::ThinkingStarted,
            Event::ToolCallStarted {
                tool_call: tool_call("historical-tool"),
            },
            rate_limit(),
            observed_channel_ready("historical-channel"),
        ]);
        assert!(state.auth_status.is_none());
        assert!(state.config_options.is_empty());
        assert!(!state.steering && !state.turn_active);
        assert!(state.thinking.is_none() && state.in_flight_tool.is_none());
        assert!(state.rate_limit.is_none());
        assert!(!state.connection_ready && state.native_availability.is_none());
        assert_eq!(state.sidebar_status(), Status::Idle);
    }

    fn observed_channel_ready(acp_session_id: &str) -> Event {
        Event::AcpSessionAssigned {
            acp_session_id: acp_session_id.into(),
            connection_ready: true,
            native_subject: Some(NativeEventSubject {
                context: NativeEventContext([0xa5; 32]),
                owner: None,
                kind: NativeSubjectEvent::ChannelReady,
            }),
        }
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
        let correlation = crate::acp::establishment::NativeOperationCorrelation::new(None);
        let mut qualification = crate::acp::event_sender::EventMetadata::history();
        qualification.operation = Some(crate::acp::protocol::AcpOperationMetadata {
            correlation,
            outcome: None,
        });
        let mut admission = qualification.clone();
        admission.scope = crate::acp::event_sender::EventScope::OperationCurrent;
        state
            .apply_scoped_event(state.last_seq + 1, &Event::ThinkingStarted, &admission)
            .unwrap();
        state.cancelling = true;
        state.compacting = true;
        state.compaction_tool_id = Some("partial-tool".into());
        state.in_flight_tool = Some(tool_call("partial-tool"));
        let mut unrelated = qualification.clone();
        unrelated.operation.as_mut().unwrap().correlation =
            crate::acp::establishment::NativeOperationCorrelation::new(None);
        state
            .apply_scoped_event(
                state.last_seq + 1,
                &Event::PromptRuntimeError {
                    message: "older request failed".into(),
                    evidence: None,
                    native_subject: None,
                },
                &unrelated,
            )
            .unwrap();
        assert!(state.turn_active && state.thinking.is_some() && state.compacting);
        assert_eq!(state.operation_effects.active(), Some(correlation));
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
                started_at: Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                tool_presentation: None,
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
            requested_at: Timestamp::now(),
            resolved: None,
        });
        for metadata in [Some(evidence), None] {
            let mut replay = state.clone();
            let event = Event::PromptRuntimeError {
                message: "request failed".into(),
                evidence: metadata,
                native_subject: None,
            };
            let decoded: Event =
                serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
            replay
                .apply_scoped_event(replay.last_seq + 1, &decoded, &qualification)
                .unwrap();
            assert!(replay.thinking.is_none() && replay.in_flight_tool.is_none());
            assert!(!replay.cancelling && !replay.compacting);
            assert!(
                replay.compaction_tool_id.is_none() && replay.operation_effects.active().is_none()
            );
            replay
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &stopped("prompt_failed"),
                    &qualification,
                )
                .unwrap();
            replay
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &Event::ThinkingStarted,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            replay
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &super::test_support::chunk("late native output"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            replay
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &Event::BackgroundTaskStarted {
                        task_id: "owned-background-work".into(),
                        tool_call_id: Some("background-tool".into()),
                        description: Some("background activity remains observed".into()),
                        workflow: None,
                        started_at: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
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
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &Event::AcpSessionAssigned {
                        acp_session_id: "same-native-history".into(),
                        connection_ready: false,
                        native_subject: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            assert_eq!(
                replay.sidebar_status(),
                Status::Error,
                "reattach is not a new successful operation"
            );
            assert_eq!(replay.operation_error, metadata);
            replay
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &prompt("next explicit request"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            assert!(
                !replay.turn_active,
                "host history is not another admitted operation"
            );
            let stale_failure_seq = replay.last_seq;
            let mut history_only = replay.clone();
            history_only.apply_native_availability(NativeAvailabilityProjection {
                control_failure: Some((stale_failure_seq, NativeControlFailure::Prompt)),
                ..NativeAvailabilityProjection::default()
            });
            assert!(
                !history_only.turn_active && !history_only.connection_ready,
                "host history cannot retire the failure or establish channel readiness"
            );
            let mut next = admission.clone();
            let next_correlation = crate::acp::establishment::NativeOperationCorrelation::new(None);
            next.operation.as_mut().unwrap().correlation = next_correlation;
            replay
                .apply_scoped_event(replay.last_seq + 1, &Event::ThinkingStarted, &next)
                .unwrap();
            replay.apply_native_availability(NativeAvailabilityProjection {
                control_failure: Some((stale_failure_seq, NativeControlFailure::Prompt)),
                ..NativeAvailabilityProjection::default()
            });
            assert!(
                replay.turn_active && replay.thinking.is_some(),
                "a newer admitted operation supersedes an older failed-append hint"
            );
            replay
                .apply_scoped_event(replay.last_seq + 1, &decoded, &qualification)
                .unwrap();
            replay
                .apply_scoped_event(
                    replay.last_seq + 1,
                    &stopped("prompt_failed"),
                    &qualification,
                )
                .unwrap();
            assert!(
                replay.turn_active && replay.thinking.is_some() && replay.operation_error.is_none()
            );
            assert_eq!(replay.operation_effects.active(), Some(next_correlation));
        }
        let mut refused = state.clone();
        let management = AcpConnectionUnavailability {
            source: AcpConnectionSource::RunnerRecord,
            cause: AcpConnectionCause::ControlProtocolUnknown,
            phase: AcpConnectionPhase::Establishing,
        };
        refused
            .apply_scoped_event(
                refused.last_seq + 1,
                &Event::AcpConnectionUnavailable {
                    source: management.source,
                    cause: management.cause,
                    phase: management.phase,
                    native_subject: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        refused.apply_native_availability(NativeAvailabilityProjection {
            unavailable: Some(management),
            ..NativeAvailabilityProjection::default()
        });
        assert!(
            refused.turn_active,
            "management refusal does not finish retained native work"
        );
        assert!(!refused.connection_ready);
        assert_eq!(refused.sidebar_status(), Status::Error);
        assert_eq!(refused.pending_approvals.len(), 1);
        assert_eq!(refused.pending_elicitations.len(), 1);
        let mut unavailable = crate::acp::event_sender::EventMetadata::history();
        unavailable.scope = crate::acp::event_sender::EventScope::SessionCurrent;
        unavailable.availability_denial = true;
        refused
            .apply_scoped_event(
                refused.last_seq + 1,
                &Event::AcpConnectionUnavailable {
                    source: AcpConnectionSource::Native,
                    cause: AcpConnectionCause::StdoutEof,
                    phase: AcpConnectionPhase::Established,
                    native_subject: None,
                },
                &unavailable,
            )
            .unwrap();
        assert!(!refused.turn_active);
        assert!(refused.pending_approvals.is_empty());
        assert!(refused.pending_elicitations.is_empty());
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

        let s = applied_current_session([prompt("hi"), turn_started(1)]);
        assert_eq!((s.turn_seq, s.turn_identity), (Some(2), Some(identity(1))));

        // A steered prompt joins the running turn, so the token stays.
        let s = applied_current_session([caps(true), turn_started(1), prompt("steered")]);
        assert_eq!((s.turn_seq, s.turn_identity), (Some(2), Some(identity(1))));

        let s = applied_current_session([turn_started(1), prompt("hi"), turn_started(2)]);
        assert_eq!((s.turn_seq, s.turn_identity), (Some(3), Some(identity(2))));

        for end in [
            stopped("end_turn"),
            Event::startup_error("boom"),
            Event::IntegrationLost {
                reason: IntegrationLostReason::HoldOverflow,
            },
        ] {
            let mut s = applied_current_session([turn_started(1)]);
            assert_eq!(s.turn_seq, Some(1));
            s.apply_scoped_event(2, &end, &current_session_metadata())
                .unwrap();
            assert_eq!((s.turn_seq, s.turn_identity), (None, None), "{end:?}");
        }
    }

    #[test]
    fn projects_control_state_matches_scoped_event_changes() {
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
            s.apply_scoped_event(1, &event, &current_session_metadata())
                .unwrap();
            if !projects {
                assert_eq!(snapshot(&s), before, "{event:?} changed the snapshot");
            }
        }
    }

    #[test]
    fn optional_native_receipts_and_private_subjects_do_not_create_replay_authority() {
        for json in [
            r#"{"AcpSessionAssigned":{"acp_session_id":"legacy"}}"#,
            r#"{"AcpSessionAssigned":{"acp_session_id":"legacy","connection_ready":null}}"#,
        ] {
            assert!(matches!(
                serde_json::from_str::<Event>(json).unwrap(),
                Event::AcpSessionAssigned {
                    connection_ready: false,
                    native_subject: None,
                    ..
                }
            ));
        }
        for absent in [true, false] {
            let mut json = serde_json::to_value(fresh_state()).unwrap();
            if absent {
                json.as_object_mut().unwrap().remove("connection_ready");
            } else {
                json["connection_ready"] = serde_json::Value::Null;
            }
            let decoded: AcpState = serde_json::from_value(json).unwrap();
            assert!(!decoded.connection_ready);
            assert!(decoded.native_availability.is_none());
        }
        let context = NativeEventContext([0xa5; 32]);
        let subject = NativeEventSubject {
            context,
            owner: None,
            kind: NativeSubjectEvent::ChannelReady,
        };
        let event = Event::AcpSessionAssigned {
            acp_session_id: "retained-conversation".into(),
            connection_ready: true,
            native_subject: Some(subject),
        };
        let mut folded = fresh_state();
        folded
            .apply_scoped_event(
                7,
                &event.clone(),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
            "s-1".into(),
            7,
            std::sync::Arc::new(event.clone()),
            &crate::acp::event_sender::EventMetadata::history(),
            Some(99),
            Some(subject),
            Some(Status::Idle),
        );
        let public = serde_json::to_string(&serde_json::json!({
            "frames": [frame], "state": folded, "event": event,
        }))
        .unwrap();
        for private in [
            "native_subject",
            "native_availability",
            "native_control_seq",
            "sidebar_observation_seq",
            "sidebar_observation_origin",
            "birth_fingerprint",
            "worker_generation",
        ] {
            assert!(
                !public.contains(private),
                "{private} escaped into public JSON"
            );
        }
        let replayed: Event =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert!(replayed.native_subject().is_none());
        let historical = NativeAvailabilityProjection::resolve(
            Some((7, subject)),
            Some(context),
            None,
            true,
            None,
        );
        assert!(
            !historical.ready,
            "a recorded assignment is not a current usable channel"
        );
    }

    #[test]
    fn native_loss_and_explicit_wake_eligibility_need_current_qualified_context() {
        let context = NativeEventContext([1; 32]);
        let unavailable = AcpConnectionUnavailability {
            source: AcpConnectionSource::Native,
            cause: AcpConnectionCause::StdoutEof,
            phase: AcpConnectionPhase::Established,
        };
        let subject = NativeEventSubject {
            context,
            owner: None,
            kind: NativeSubjectEvent::ChannelUnavailable(unavailable),
        };
        let current_loss = NativeAvailabilityProjection::resolve(
            Some((9, subject)),
            Some(context),
            None,
            true,
            None,
        )
        .with_prompt_wake_eligibility(true);
        assert_eq!(current_loss.unavailable, Some(unavailable));
        assert!(!current_loss.ready && !current_loss.prompt_wake_eligible);
        for (qualified, owner_current) in [
            (None, true),
            (Some(NativeEventContext([2; 32])), true),
            (Some(context), false),
        ] {
            let unknown = NativeAvailabilityProjection::resolve(
                Some((9, subject)),
                qualified,
                None,
                owner_current,
                None,
            );
            assert!(!unknown.ready && unknown.unavailable.is_none());
        }
        let mut sdk_subject = subject;
        if let NativeSubjectEvent::ChannelUnavailable(loss) = &mut sdk_subject.kind {
            loss.source = AcpConnectionSource::Sdk;
        }
        let old_sdk = NativeAvailabilityProjection::resolve(
            Some((9, sdk_subject)),
            Some(context),
            None,
            true,
            None,
        );
        assert!(
            old_sdk.unavailable.is_none(),
            "a previous SDK socket is not current native loss"
        );
        assert!(
            !NativeAvailabilityProjection::default()
                .with_prompt_wake_eligibility(true)
                .prompt_wake_eligible
        );
        let known_dormant =
            NativeAvailabilityProjection::resolve(None, Some(context), None, false, None)
                .with_prompt_wake_eligibility(true);
        assert!(known_dormant.prompt_wake_eligible && !known_dormant.ready);
        assert!(
            !NativeAvailabilityProjection::resolve(None, Some(context), None, false, None)
                .prompt_wake_eligible,
            "a coherent context alone does not admit a prompt intent"
        );
    }

    #[test]
    fn carried_native_receipts_recheck_loss_and_the_original_lifecycle_after_await() {
        use crate::acp::runner_lifecycle::{LifecycleTable, ResumeKind};
        use std::sync::{Arc, Mutex};
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut row = crate::session::Instance::new("receipt", "/tmp");
        row.id = "receipt".into();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let scope = NativeObservationScope::capture(&row, &storage).unwrap();
        let (client, _events) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId("receipt".into()));
        client.test_observe_native_ready();
        let client = Arc::new(client);
        let mut table = LifecycleTable::new(1);
        let lease = table.admit("receipt", ResumeKind::Spawn).unwrap();
        table.install(&lease, None).unwrap();
        let lifecycle = Arc::new(Mutex::new(table));
        let mut carried = CurrentNativeAvailability {
            scope,
            owner: None,
            ready: true,
            unavailable: None,
            client: Arc::clone(&client),
            lifecycle: Arc::clone(&lifecycle),
            lease: lease.clone(),
        };
        assert!(!carried.refresh("receipt", false).unwrap() && !carried.ready);
        assert!(carried.refresh("receipt", true).unwrap() && carried.ready);
        let held = lifecycle.lock().unwrap();
        assert!(
            carried.refresh("receipt", true).is_err(),
            "identified lifecycle contention is distinguishable from stable Unknown"
        );
        drop(held);
        client.test_observe_native_loss();
        assert!(carried.refresh("receipt", true).unwrap());
        assert!(!carried.ready);
        assert_eq!(
            carried.unavailable.unwrap().cause,
            AcpConnectionCause::StdoutEof
        );
        let mut table = lifecycle.lock().unwrap();
        assert!(table.release_running(&lease));
        let replacement = table.admit("receipt", ResumeKind::Spawn).unwrap();
        table.install(&replacement, None).unwrap();
        drop(table);
        assert!(
            !carried.refresh("receipt", true).unwrap(),
            "a replacement cannot reuse the captured client's receipt"
        );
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
                    native_subject: None,
                },
                stopped("prompt_failed"),
            ]
            .into_iter()
            .chain(recovery)
            .chain([observed_channel_ready("native-id")]);
            for (index, event) in events.enumerate() {
                state
                    .apply_scoped_event(index as u64 + 1, &event, &current_session_metadata())
                    .unwrap();
                if index >= 2 {
                    state.apply_native_availability(NativeAvailabilityProjection {
                        ready: index == 2 || index == assignment_index,
                        ..Default::default()
                    });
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
                .apply_scoped_event(
                    state.last_seq + 1,
                    &prompt("explicit retry"),
                    &current_session_metadata(),
                )
                .unwrap();
            assert_eq!(state.sidebar_status(), Status::Running);
        }
    }

    /// The sidebar projection over event sequences, including the ones the old
    /// per-event table got right only by reading outside activity flags.
    #[test]
    fn sidebar_status_projects_the_folded_events() {
        use self::applied_current_session as applied;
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
            tool_presentation: None,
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
        let assigned = || observed_channel_ready("a-1");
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
                "historical backgrounds cannot reopen a completed main turn",
                vec![
                    prompt("go"),
                    launched(),
                    Event::BackgroundTaskStarted {
                        task_id: "task-1".into(),
                        tool_call_id: None,
                        description: Some("sleep".into()),
                        workflow: None,
                        started_at: None,
                    },
                    stopped("end_turn"),
                    launched(),
                ],
                Status::Idle,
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
                "binding-only observation does not heal a startup error",
                vec![
                    startup_error(),
                    Event::AcpSessionAssigned {
                        acp_session_id: "binding-only".into(),
                        connection_ready: false,
                        native_subject: None,
                    },
                ],
                Status::Error,
            ),
            (
                "bare ready flag does not heal a startup error",
                vec![
                    startup_error(),
                    Event::AcpSessionAssigned {
                        acp_session_id: "unqualified".into(),
                        connection_ready: true,
                        native_subject: None,
                    },
                ],
                Status::Error,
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
                        required: Some("1.0.0".into()),
                        install_command: "install".into(),
                        auto_install: false,
                    },
                }],
                Status::Error,
            ),
        ];
        for (name, events, want) in cases {
            let state = applied(events);
            assert_eq!(state.sidebar_status(), want, "{name}");
            if name == "historical backgrounds cannot reopen a completed main turn" {
                assert!(!state.turn_active);
                assert!(state.has_active_background_agent());
                assert_eq!(state.background_agents.len(), 1);
                assert_eq!(state.background_tasks.len(), 1);
                assert!(state.operation_effects.active().is_none());
            }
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

    /// #4242: notices are live advisories, so they are capped and retired on
    /// the next turn rather than accumulating for the life of the session.
    #[test]
    fn session_notices_are_capped_and_retired_by_the_next_turn() {
        use self::applied_current_session as applied;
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
        let assigned = observed_channel_ready("acp-2");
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
        use self::applied_current_session as applied;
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
            tool_presentation: None,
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
            parent_tool_call_id: None,
            tool_presentation: None,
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
                    scheduled_wake: false,
                    native_subject: None,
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
                    scheduled_wake: false,
                    native_subject: None,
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
                    scheduled_wake: false,
                    native_subject: None,
                },
                serde_json::json!({ "AgentStartupError": {
                    "message": "x", "cause": { "kind": "sandbox_login_required" }
                } }),
            ),
            (
                Event::AgentStartupError {
                    message: "x".into(),
                    cause: Some(StartupCause::SandboxLoginUnsupported),
                    scheduled_wake: false,
                    native_subject: None,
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
        use self::applied_current_session as applied;
        let mut s = fresh_state();
        assert!(!s.turn_active);
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &prompt("hi"),
            &current_session_metadata(),
        )
        .unwrap();
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &Event::ThinkingStarted,
            &current_session_metadata(),
        )
        .unwrap();
        assert!(s.turn_active && s.thinking.is_some());
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &stopped("end_turn"),
            &current_session_metadata(),
        )
        .unwrap();
        assert!(!s.turn_active && s.thinking.is_none());

        for terminal in [
            Event::startup_error("boom"),
            Event::PromptRuntimeError {
                message: "boom".into(),
                evidence: None,
                native_subject: None,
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
            parent_tool_call_id: None,
            tool_presentation: None,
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
            .apply_scoped_event(
                s.last_seq.saturating_add(1),
                &Event::ModeSwitchFailed {
                    mode_id: "bypassPermissions".into(),
                    reason: "Mode bypassPermissions is not available.".into(),
                },
                &current_session_metadata(),
            )
            .unwrap();
        assert_eq!(seq, 1);
        assert_eq!(
            s.mode,
            SessionMode::Default,
            "a failed switch changes nothing"
        );
        assert!(s.updated_at >= before);
        let result = s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &Event::ApprovalResolved {
                nonce: Nonce::new(),
                decision: ApprovalDecision::Allow,
            },
            &current_session_metadata(),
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
        assert!(
            applied([
                rate_limit(),
                Event::AcpSessionAssigned {
                    acp_session_id: "binding-only".into(),
                    connection_ready: false,
                    native_subject: None,
                }
            ])
            .rate_limit
            .is_some(),
            "an identity hint is not a live-channel declaration"
        );
        assert!(
            applied([
                rate_limit(),
                Event::AcpSessionAssigned {
                    acp_session_id: "unqualified".into(),
                    connection_ready: true,
                    native_subject: None,
                }
            ])
            .rate_limit
            .is_some(),
            "a bare ready flag does not end a native park"
        );
        let assigned = observed_channel_ready("acp-2");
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
        use self::applied_current_session as applied;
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
            .apply_scoped_event(
                restated.last_seq.saturating_add(1),
                &Event::ToolCallUpdated {
                    prompt: None,
                    tool_call_id: "tc-1".into(),
                    title: None,
                    args_preview: Some("{\"prompt\":\"cut\u{2026}[truncated]".into()),
                    started_at: None,
                    diffs: None,
                    parent_tool_call_id: None,
                    tool_presentation: None,
                },
                &current_session_metadata(),
            )
            .unwrap();
        assert_eq!(
            restated.in_flight_tool.as_ref().unwrap().prompt.as_deref(),
            Some("full prompt"),
            "a cut preview without its own prompt keeps the stored one"
        );
        restated
            .apply_scoped_event(
                restated.last_seq.saturating_add(1),
                &Event::ToolCallUpdated {
                    prompt: None,
                    tool_call_id: "tc-1".into(),
                    title: None,
                    args_preview: Some("{\"prompt\":\"B\"}".into()),
                    started_at: None,
                    diffs: None,
                    parent_tool_call_id: None,
                    tool_presentation: None,
                },
                &current_session_metadata(),
            )
            .unwrap();
        assert_eq!(
            restated.in_flight_tool.unwrap().prompt,
            None,
            "an uncut preview means the prompt was replaced by a short one"
        );

        let mut richer = tool_call("tc-1");
        richer.name = "Write src/foo.rs".into();
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &Event::ToolCallStarted { tool_call: richer },
            &current_session_metadata(),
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

        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &Event::BackgroundAgentCompleted {
                agent_id: "a1".into(),
                status: BackgroundAgentStatus::Completed,
                tools: vec![],
                result: Some("done".into()),
                warning: None,
                ended_at: Timestamp::now(),
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &progress(9, vec![]),
            &crate::acp::event_sender::EventMetadata::history(),
        )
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

    fn subagent(state: SubagentState, stop_reason: Option<&str>, parent: &str) -> Event {
        Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: "child".into(),
                parent_session_id: parent.into(),
                provenance: None,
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
        let idle = || subagent(Idle, Some("end_turn"), "parent");
        assert_eq!(run(vec![subagent(Running, None, "parent")]), 1);
        assert_eq!(run(vec![idle()]), 1);
        let twice = vec![
            subagent(Running, None, "parent"),
            idle(),
            subagent(Running, None, "parent"),
            idle(),
        ];
        assert_eq!(run(twice.clone()), 2);
        assert_eq!(applied(twice.clone()).subagents, applied(twice).subagents);
        assert_eq!(
            run(vec![
                subagent(Unknown, None, "parent"),
                subagent(Running, None, "parent")
            ]),
            1
        );
        assert_eq!(run(vec![idle(), idle()]), 1);
    }

    /// A child keeps the sidebar busy without reopening the root turn.
    #[test]
    fn a_working_child_holds_the_sidebar_past_the_root_terminal() {
        for (state, reason, busy) in [
            (SubagentState::Running, None, true),
            (SubagentState::RequiresAction, None, true),
            (SubagentState::Unknown, None, false),
            (SubagentState::Idle, Some("end_turn"), false),
        ] {
            let mut s = applied_current_session([prompt("go"), stopped("end_turn")]);
            s.apply_scoped_event(
                s.last_seq + 1,
                &subagent(SubagentState::Running, None, "root"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
            assert!(!s.turn_active);
            assert_eq!(s.sidebar_status(), Status::Running);
            s.apply_scoped_event(
                s.last_seq + 1,
                &subagent(state, reason, "root"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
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

            s.apply_scoped_event(
                s.last_seq.saturating_add(1),
                &bg_completed(status),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
            s.apply_scoped_event(
                s.last_seq.saturating_add(1),
                &bg_progress(BackgroundAgentStatus::Running, 9),
                &crate::acp::event_sender::EventMetadata::history(),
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

        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &finished("t-1"),
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
        assert!(s.has_active_background_agent(), "t-2 still runs");
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &finished("t-2"),
            &crate::acp::event_sender::EventMetadata::history(),
        )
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
        assert!(s.workflow_runs.is_empty());
        assert!(s.has_active_background_agent());
        s.apply_scoped_event(
            s.last_seq + 1,
            &Event::BackgroundTaskFinished {
                task_id: "g".into(),
                status: None,
                exit_code: None,
                ended_at: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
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
        let s = applied_current_session([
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
            applied_current_session([
                armed(),
                Event::ToolCallStarted {
                    tool_call: tool_call("t"),
                },
                tail,
            ])
        };
        assert!(worked(stopped("end")).armed_monitor.is_none());
        assert!(worked(prompt("hi")).armed_monitor.is_none());
        let mut taken_over = applied([armed()]);
        let takeover = prompt("hi");
        taken_over
            .apply_scoped_event(
                2,
                &takeover,
                &crate::acp::event_sender::EventMetadata::host(&takeover),
            )
            .unwrap();
        assert!(taken_over.armed_monitor.is_none());
        assert!(
            !taken_over.turn_active,
            "a host prompt does not grant turn ownership"
        );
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
            s.apply_scoped_event(s.last_seq + 1, &end, &current_session_metadata())
                .unwrap();
            assert!(s.pending_wakeup.is_none() && s.armed_monitor.is_none());
        }
        let bare = applied_current_session([Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "user".into(),
        }]);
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
        let apply = |state: &mut AcpState, event: Event| {
            let metadata = match event {
                Event::SessionContextReset { .. } | Event::SessionCleared => {
                    current_session_metadata()
                }
                _ => crate::acp::event_sender::EventMetadata::history(),
            };
            state
                .apply_scoped_event(state.last_seq + 1, &event, &metadata)
                .unwrap();
        };
        let mut s = applied([prompt("go"), started("a"), progress("a", 1), stopped("end")]);
        assert!(s.has_active_background_agent(), "an open run keeps it busy");

        apply(&mut s, started("a"));
        apply(&mut s, started("b"));
        assert_eq!(s.lifecycle_runs.len(), 2, "a repeated start adds no run");
        assert_eq!(
            s.lifecycle_runs[0]
                .progress
                .as_ref()
                .and_then(|p| p.completed),
            Some(1),
            "a renewal keeps the latest progress"
        );
        apply(&mut s, progress("a", 2));
        assert_eq!(
            s.lifecycle_runs[0]
                .progress
                .as_ref()
                .and_then(|p| p.completed),
            Some(2)
        );

        apply(&mut s, finished("a"));
        assert_eq!(s.lifecycle_runs.len(), 1);
        assert!(s.has_active_background_agent());
        apply(
            &mut s,
            Event::SessionContextReset {
                reason: "reset".into(),
            },
        );
        assert!(s.lifecycle_runs.is_empty());
        assert!(!s.has_active_background_agent());

        apply(&mut s, started("c"));
        apply(&mut s, Event::SessionCleared);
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
            s.apply_scoped_event(
                s.last_seq + 1,
                &started("wf", None),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
            assert_eq!(
                flags(&s),
                [false, false],
                "{label}: a reused id sheds the flag"
            );
            s.apply_scoped_event(
                s.last_seq + 1,
                &started("wf", Some(wf.clone())),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
            s.apply_scoped_event(
                s.last_seq + 1,
                &finished("a", status, code),
                &crate::acp::event_sender::EventMetadata::history(),
            )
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
            s.apply_scoped_event(
                s.last_seq + 1,
                &finished("a", Some(Killed), Some(1)),
                &crate::acp::event_sender::EventMetadata::history(),
            )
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
            s.apply_scoped_event(
                s.last_seq + 1,
                &started(&id, None),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
            s.apply_scoped_event(
                s.last_seq + 1,
                &finished(&id, None, None),
                &crate::acp::event_sender::EventMetadata::history(),
            )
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
            s.apply_scoped_event(
                s.last_seq.saturating_add(1),
                &event,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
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
        use self::applied_current_session as applied;
        let mut s = applied([prompt("go"), launched()]);
        assert!(s.turn_active && s.has_active_background_agent());

        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &bg_completed(BackgroundAgentStatus::Completed),
            &crate::acp::event_sender::EventMetadata::history(),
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

        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &bg_completed(BackgroundAgentStatus::Completed),
            &crate::acp::event_sender::EventMetadata::history(),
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
        use self::applied_current_session as applied;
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

    /// Restoring a checkpoint taken at any seq and folding the rest of the log
    /// must give the fold the whole log gives.
    #[test]
    fn clear_keeps_adapter_capabilities_and_a_switch_drops_them() {
        use self::applied_current_session as applied;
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
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &Event::SessionCleared,
            &current_session_metadata(),
        )
        .unwrap();
        assert_eq!(s.config_options.len(), 2);
        assert!(s.available_commands[0].accepts_input);
        assert_eq!(s.available_modes.len(), 1);
        assert_eq!(s.current_mode_id.as_deref(), Some("plan"));
        assert!(s.usage.is_none() && s.current_plan.is_none());

        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &Event::ConfigOptionSwitchFailed {
                config_id: "effort".into(),
                value: "high".into(),
                reason: "unsupported".into(),
            },
            &current_session_metadata(),
        )
        .unwrap();
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &subagent(SubagentState::Running, None, "root"),
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
        assert_eq!(s.subagents.len(), 1);
        s.apply_scoped_event(
            s.last_seq.saturating_add(1),
            &switch_agent(),
            &current_session_metadata(),
        )
        .unwrap();
        assert!(s.config_options.is_empty() && s.config_option_switch_failed.is_none());
        assert!(s.available_commands.is_empty() && s.available_modes.is_empty());
        assert_eq!(s.current_mode_id, None);
        assert_eq!(s.agent.0, "codex");
        assert!(s.subagents.is_empty());
    }

    #[test]
    fn legacy_conversation_boundaries_reset_display_without_settling_live_control() {
        use crate::acp::event_sender::{EventMetadata, EventScope};

        for event in [Event::SessionCleared, switch_agent()] {
            let mut state = applied([
                Event::PlanUpdated {
                    plan: Plan {
                        plan_id: "old".into(),
                        version: 1,
                        steps: Vec::new(),
                    },
                },
                Event::UsageUpdated {
                    usage: SessionUsage {
                        used: 1,
                        size: 2,
                        cost: None,
                    },
                },
            ]);
            state.turn_active = true;
            state.connection_ready = true;
            state.native_control_seq = 2;
            state.rate_limit = Some(RateLimitInfo::undated());
            state.sidebar_phase = SidebarPhase::PromptFailed;
            state
                .apply_scoped_event(
                    3,
                    &event,
                    &EventMetadata {
                        scope: EventScope::LegacyUnqualified,
                        ..EventMetadata::history()
                    },
                )
                .unwrap();

            assert!(state.current_plan.is_none() && state.historical_usage.is_none());
            assert!(state.turn_active && state.connection_ready && state.rate_limit.is_some());
            assert_eq!(state.native_control_seq, 2);
            assert!(state.prompt_failed());
            if let Event::AgentSwitched { to, .. } = event {
                assert_eq!(state.agent.0, to);
                assert_eq!(state.last_agent_switch.unwrap().to, to);
            }
        }
    }

    #[test]
    fn legacy_clear_drops_automation_badges_but_history_only_clear_does_not() {
        use crate::acp::event_sender::{EventMetadata, EventScope};

        for scope in [EventScope::LegacyUnqualified, EventScope::HistoryOnly] {
            let mut state = applied([
                Event::MonitorArmed {
                    description: Some("watch CI".into()),
                    timeout_ms: None,
                    tool_call_id: None,
                },
                Event::WakeupScheduled {
                    at: Timestamp::now(),
                    reason: Some("check CI".into()),
                    tool_call_id: None,
                },
                Event::WorkflowRunStarted {
                    run_id: "ci".into(),
                    started_at: None,
                },
            ]);
            assert!(state.armed_monitor.is_some());
            assert!(state.pending_wakeup.is_some());
            assert_eq!(state.lifecycle_runs.len(), 1);
            state
                .apply_scoped_event(
                    state.last_seq + 1,
                    &Event::SessionCleared,
                    &EventMetadata {
                        scope,
                        ..EventMetadata::history()
                    },
                )
                .unwrap();

            let retains_badges = scope == EventScope::HistoryOnly;
            assert_eq!(state.armed_monitor.is_some(), retains_badges);
            assert_eq!(state.pending_wakeup.is_some(), retains_badges);
            assert_eq!(!state.lifecycle_runs.is_empty(), retains_badges);
        }
    }

    #[test]
    fn certified_clear_retains_only_new_plan_across_cold_state() {
        let plan = |title: &str| Event::PlanUpdated {
            plan: Plan {
                plan_id: title.into(),
                version: 1,
                steps: vec![PlanStep {
                    id: title.into(),
                    title: title.into(),
                    detail: None,
                    status: PlanStepStatus::Pending,
                }],
            },
        };
        for (case, cut, new_seq, retained) in [
            ("old plan", Some(5), None, false),
            ("new prefix plan", Some(5), Some(7), true),
            ("plan on old boundary", Some(7), Some(7), false),
            ("legacy clear", None, Some(7), false),
        ] {
            let mut state = fresh_state();
            state
                .apply_current_event(
                    1,
                    &plan("old"),
                    crate::acp::operation_effect::ControlKind::Other,
                    None,
                    None,
                )
                .unwrap();
            if let Some(seq) = new_seq {
                state
                    .apply_current_event(
                        seq,
                        &plan("new"),
                        crate::acp::operation_effect::ControlKind::Other,
                        None,
                        None,
                    )
                    .unwrap();
            }
            let mut state: AcpState =
                serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
            state
                .apply_current_event(
                    9,
                    &Event::SessionCleared,
                    crate::acp::operation_effect::ControlKind::Cleared,
                    None,
                    cut,
                )
                .unwrap();
            assert_eq!(
                state.sidebar_observation_seq, 0,
                "a display clear is not a terminal observation"
            );
            assert_eq!(
                state
                    .current_plan
                    .as_ref()
                    .map(|plan| plan.steps[0].title.as_str()),
                retained.then_some("new"),
                "{case}"
            );
            state
                .apply_current_event(
                    10,
                    &Event::SessionCleared,
                    crate::acp::operation_effect::ControlKind::Cleared,
                    None,
                    Some(9),
                )
                .unwrap();
            assert!(
                state.current_plan.is_none(),
                "{case}: later clear removes prior plan"
            );
        }
    }
    /// The turn that ends after an integration loss must not heal the Error
    /// phase; a new connection (`AcpSessionAssigned`) does.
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
            subagent(SubagentState::Running, None, "parent"),
            stopped("end_turn"),
            // Ends mid-turn, with a monitor that has seen work and a question open.
            prompt("third"),
            monitor(),
            start("t-2"),
            approval(),
        ];
        let fold = |state: &mut AcpState, events: &[Event], first: u64| {
            for (i, event) in events.iter().enumerate() {
                let _ =
                    state.apply_scoped_event(first + i as u64, event, &current_session_metadata());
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
        let unqualified = Event::AcpSessionAssigned {
            acp_session_id: "s2".into(),
            connection_ready: true,
            native_subject: None,
        };
        for (seq, event) in [lost, stopped].into_iter().enumerate() {
            state
                .apply_scoped_event(seq as u64 + 1, &event, &current_session_metadata())
                .unwrap();
        }
        assert_eq!(state.sidebar_phase, SidebarPhase::Error);
        assert_eq!(
            serde_json::to_value(&state)
                .unwrap()
                .get("integration_lost"),
            Some(&serde_json::json!({"kind": "hold_overflow"}))
        );
        state
            .apply_scoped_event(3, &unqualified, &current_session_metadata())
            .unwrap();
        assert!(state.integration_lost.is_some());
        assert_eq!(state.sidebar_phase, SidebarPhase::Error);
        state
            .apply_scoped_event(
                4,
                &observed_channel_ready("s2"),
                &current_session_metadata(),
            )
            .unwrap();
        assert!(state.integration_lost.is_none());
        assert_ne!(state.sidebar_phase, SidebarPhase::Error);
        assert_eq!(
            serde_json::to_value(&state)
                .unwrap()
                .get("integration_lost"),
            Some(&serde_json::Value::Null)
        );
    }
}
