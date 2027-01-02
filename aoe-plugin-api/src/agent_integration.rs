//! Provider-native agent session communication, independent of a specific agent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Agent communication protocol declared by a plugin.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIntegrationContribution {
    pub tool: String,
    /// Requires API 33: how the TUI tool cycler, push titles, the dashboard's
    /// agent names and `/api/agents` name the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Requires API 33: a lucide icon name, reported by `/api/agents`. No host
    /// surface renders it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Alternative semver requirements for provider-native status reporting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_versions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Enable provider-native prompt replies; status-only adapters leave this disabled.
    #[serde(default)]
    pub replies: bool,
    /// Requires API 21 and a host that implements agent declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<AgentLaunchDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detection: Option<AgentDetectionDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_fallback: Option<AgentReplyDeclaration>,
    /// Requires API 22 and a host that implements the capture protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<AgentSessionIdDeclaration>,
    /// Requires API 28: where and which agent hooks the host installs for the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<AgentHooksDeclaration>,
    /// Requires API 28: the folder-trust record the host writes before launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<AgentTrustDeclaration>,
    /// Requires API 35: how clients render and drive the agent's structured view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<AgentProfileDeclaration>,
    /// Requires API 37 and `acp.agent.provide`: the plugin supplies the agent's ACP adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<AcpDeclaration>,
    /// Requires API 46: the companion extension files AoE installs into the
    /// agent's own config directory, and only after the user asks for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<AgentExtensionDeclaration>,
    /// Requires API 55: the config directories the sandbox seeds into its store
    /// for this agent. Honoured only when a reserved-namespace plugin takes over
    /// a bundled tool, whose fallback rows it must match on `host_dir` and
    /// `container_dir`. Omitting it inherits the fallback; a non-empty array replaces it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandbox_mounts: Vec<AgentSandboxMount>,
    /// Requires API 68: where the agent keeps its conversations, so the host
    /// routes a launch to the store a conversation was recorded in. Honoured
    /// only for a reserved-namespace takeover whose store equals the fallback's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<AgentStoreDeclaration>,
}

/// The agent's native conversation store. A launch uses the store its
/// conversation recorded, else `session.agent_config_dir`, else the ambient
/// `config_dir_env`, else `<home>/<default_dir>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStoreDeclaration {
    /// Environment variable that relocates the store, such as `CLAUDE_CONFIG_DIR`.
    pub config_dir_env: String,
    /// The store under the home directory, such as `.claude`.
    pub default_dir: String,
    /// Export `config_dir_env` even for an implicit default store. Off for an
    /// agent that reads other files from the variable's directory once it is set.
    #[serde(default)]
    pub export_default: bool,
    /// A recorded conversation keeps its store when config later moves it.
    #[serde(default = "pin_per_conversation_default")]
    pub pin_per_conversation: bool,
    /// Requires API 75: where one conversation sits in the store, as
    /// `<dir>/{cwd}/{id}<suffix>`. `{cwd}` is the agent's working directory with
    /// every character other than ASCII alphanumerics and `-` replaced by `-`.
    /// A sandboxed Structured view fork copies this file into the new session's store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}

/// The parts of [`AgentStoreDeclaration::transcript`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptLayout<'a> {
    pub directory: &'a str,
    pub suffix: &'a str,
}

impl AgentStoreDeclaration {
    pub fn transcript_layout(&self) -> Option<TranscriptLayout<'_>> {
        let (directory, suffix) = self.transcript.as_deref()?.split_once("/{cwd}/{id}")?;
        Some(TranscriptLayout { directory, suffix })
    }
}

fn pin_per_conversation_default() -> bool {
    true
}

/// Proxy wire versions the host speaks; `AcpProxy` must declare exactly these.
pub const ACP_PROXY_PROTOCOL_VERSION: u32 = 2;

/// The oldest primitive schema version the host still accepts.
pub const ACP_PRIMITIVE_SCHEMA_MIN_VERSION: u32 = 3;

/// Character limits of a tool card header, shared by `_meta.aoe.tool_presentation` and
/// [`AgentToolPresentationDeclaration`].
pub const TOOL_PRESENTATION_ICON_MAX: usize = 32;
pub const TOOL_PRESENTATION_LABEL_MAX: usize = 64;
pub const TOOL_PRESENTATION_PRIMARY_MAX: usize = 256;
pub const TOOL_PRESENTATION_CHIPS_MAX: usize = 6;
pub const TOOL_PRESENTATION_CHIP_MAX: usize = 32;
/// Declaration bounds. The table travels in one `--execution` argv string (Linux caps it at
/// 128 KiB). Titles and `primary_args` are bounded in bytes, which JSON escaping can double;
/// labels and chips in characters. The template, fallback and omit fields are bounded in
/// bytes and may not hold `"` or `\`, so they never escape. The worst case is about 75 KiB.
pub const TOOL_PRESENTATION_TITLES_MAX: usize = 32;
pub const TOOL_PRESENTATION_TITLE_MAX: usize = 64;
pub const TOOL_PRESENTATION_PRIMARY_ARGS_MAX: usize = 4;
pub const TOOL_PRESENTATION_PRIMARY_ARG_MAX: usize = 64;
pub const TOOL_PRESENTATION_PRIMARY_TEMPLATES_MAX: usize = 2;
pub const TOOL_PRESENTATION_PRIMARY_TEMPLATE_MAX: usize = 96;
pub const TOOL_PRESENTATION_FALLBACK_PRIMARY_MAX: usize = 48;
pub const TOOL_PRESENTATION_CHIP_TEMPLATES_MAX: usize = 3;
pub const TOOL_PRESENTATION_CHIP_TEMPLATE_MAX: usize = 48;
pub const TOOL_PRESENTATION_OMIT_ARGS_MAX: usize = 2;
pub const TOOL_PRESENTATION_OMIT_ARG_MAX: usize = 48;

/// The only `compat.capability_min_versions` key the host enforces: it floors `_session/steering`.
pub const ACP_STEERING_CAPABILITY: &str = "steering";
pub const ACP_PRIMITIVE_SCHEMA_VERSION: u32 = 5;

/// How a plugin supplies an agent's ACP adapter and proxy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpDeclaration {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub display_name: String,
    pub proxy: AcpProxy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<AcpAdapter>,
    /// Requires API 42: the adapter command's arguments, passed verbatim with no shell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adapter_args: Vec<String>,
    /// Requires API 75: whether the adapter supports `session/fork`. Absent keeps the
    /// answer of the bundled agent this entry takes over, else no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_fork: Option<bool>,
    #[serde(default, skip_serializing_if = "AcpEnv::is_empty")]
    pub env: AcpEnv,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<AcpCompat>,
    #[serde(default, skip_serializing_if = "AcpProfile::is_empty")]
    pub profile: AcpProfile,
    pub failure_policy: AcpFailurePolicy,
    /// Requires API 75: the adapter's session id is the id the agent's CLI resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_shared_with_cli: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpProxy {
    /// Plugin-relative path of the proxy executable.
    pub command: String,
    pub protocol_version: u32,
    pub primitive_schema_version: u32,
}

/// The upstream adapter package the host installs for the proxy to wrap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpAdapter {
    pub upstream_package: String,
    /// Exact upstream version, no range operators.
    pub upstream_pin: String,
    /// Plugin-relative directory holding the lockfile and install inputs.
    pub package_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<AcpAdapterBinary>,
    /// Requires API 75: the user-installed agent CLI the adapter drives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_cli: Option<AcpAgentCli>,
}

/// The agent CLI an adapter wraps, found on the user's PATH and handed to the adapter by `env`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpAgentCli {
    /// A bare command name, not a path.
    pub binary: String,
    /// Variable that carries the resolved CLI path to the adapter.
    pub env: String,
    /// Shown when the CLI is missing; defaults to the declaration's `display_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// A prebuilt standalone adapter the host prefers over the package install.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpAdapterBinary {
    /// Release asset name per Rust target triple, such as `aarch64-apple-darwin`.
    pub assets: BTreeMap<String, String>,
    pub digests: AcpDigestSource,
}

/// Where the host reads the expected digest of a release asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpDigestSource {
    /// A `<asset>.sha256` file in the same release.
    Sha256Asset,
    /// The digest the release API reports for the asset.
    ReleaseApi,
}

/// Environment the host passes to the adapter process.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpEnv {
    /// Exact variable names forwarded from the host environment.
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// Allowlisted variables kept out of sandboxed containers.
    #[serde(default)]
    pub host_only: Vec<String>,
    /// Values set when the host environment does not provide the variable.
    #[serde(default)]
    pub defaults: BTreeMap<String, String>,
}

impl AcpEnv {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpCompat {
    /// `agentInfo.name` the adapter must report in `initialize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_agent_name: Option<String>,
    /// Lowest adapter version the host accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
    /// Lowest adapter version that offers each named capability; only `steering` is accepted.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub capability_min_versions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpProfile {
    #[serde(default)]
    pub modes: Vec<AcpMode>,
    /// The declared mode a plugin session is created in when its request sets no `mode_id`.
    /// Requires API 60.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_mode: Option<String>,
}

impl AcpProfile {
    fn is_empty(&self) -> bool {
        self.modes.is_empty() && self.initial_mode.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpMode {
    pub id: String,
    pub approval_class: crate::acp::ApprovalClass,
}

/// What the host does when the plugin's adapter cannot start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpFailurePolicy {
    /// Start the session on the neutral bundled boot.
    NeutralBoot,
    /// Fail the session.
    Refuse,
}

/// Hook events the host knows how to install into a JSON settings file.
pub const AGENT_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "PreToolUse",
    "PostToolUse",
    "UserPromptSubmit",
    "Stop",
    "StopFailure",
    "Notification",
    "ElicitationResult",
    "PermissionRequest",
    "BeforeTool",
    "BeforeAgent",
    "AfterAgent",
    "PreInvocation",
    "PostInvocation",
];

pub const AGENT_HOOK_EVENTS_MAX: usize = 32;
pub const AGENT_HOOK_PATH_MAX: usize = 256;
pub const AGENT_HOOK_STRING_MAX: usize = 256;
pub const AGENT_TRUST_POINTER_SEGMENTS_MAX: usize = 8;
pub const AGENT_DISPLAY_NAME_MAX: usize = 40;
pub const AGENT_PROFILE_LIST_MAX: usize = 32;
pub const AGENT_PROFILE_STRING_MAX: usize = 128;
pub const AGENT_PROFILE_REGEX_MAX: usize = 256;
/// Bytes a profile regex may compile to.
pub const AGENT_PROFILE_REGEX_SIZE_MAX: usize = 1 << 20;
pub const AGENT_FREE_TEXT_LABELS_MAX: usize = 8;
pub const AGENT_FREE_TEXT_SELECTED_MAX: usize = 4;
pub const AGENT_MCP_TITLE_SEPARATOR_MAX: usize = 4;
pub const AGENT_PROFILE_ALIASES_MAX: usize = 8;
/// Bytes in a reset or compact alias, its leading `/` included.
pub const AGENT_PROFILE_ALIAS_MAX: usize = 32;
pub const AGENT_PROFILE_MODE_ID_MAX: usize = 64;
pub const AGENT_STARTUP_ERROR_HINTS_MAX: usize = 8;
/// Bytes in a startup error hint's `match`, at least, so a hint cannot fire on a stray fragment.
pub const AGENT_STARTUP_ERROR_HINT_MATCH_MIN: usize = 4;
/// Bytes in a startup error hint's body.
pub const AGENT_STARTUP_ERROR_HINT_BODY_MAX: usize = 1024;
/// Bytes in a sign-in command or a hint's `docs_url`.
pub const AGENT_PROFILE_COMMAND_MAX: usize = 256;

/// Structured-view behavior of an agent; field names mirror the host's agent profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentProfileDeclaration {
    pub parent_meta_namespaces: Vec<String>,
    pub supports_exit_plan_mode: bool,
    pub supports_wakeup_tools: bool,
    pub emits_heartbeat_keepalives: bool,
    pub supports_subagents: bool,
    pub todos: bool,
    pub skills: bool,
    pub subagent_tool_names: Vec<String>,
    pub mcp_prefixes: Vec<String>,
    /// Joins the server and the tool in an MCP call's title, such as `": "` in `aoe: send`.
    pub mcp_title_separator: Option<String>,
    pub card_aliases: AgentCardAliasesDeclaration,
    pub special_titles: AgentSpecialTitlesDeclaration,
    /// Card headers keyed by exact tool title, used when a tool call carries no
    /// `_meta.aoe.tool_presentation`. Requires API 74.
    pub tool_presentations: BTreeMap<String, AgentToolPresentationDeclaration>,
    /// Matched in the browser, so it must also avoid nested quantifiers.
    pub memory_path_regex: Option<String>,
    pub mobile_monitor_only: bool,
    pub free_text_options: Option<AgentFreeTextOptionsDeclaration>,
    /// Slash commands that reset the conversation. This field and the four after it require
    /// API 57 and `acp`, and apply only while a core or featured plugin's ACP agent runs the
    /// session; an empty list or `None` keeps the core value.
    pub clear_aliases: Vec<String>,
    /// Slash commands that compact the conversation.
    pub compact_aliases: Vec<String>,
    /// A clear alias opens a fresh ACP session instead of reaching the agent as a prompt.
    pub clear_requires_driven_reset: Option<bool>,
    /// The ACP mode id that bypasses every permission prompt; always classed `Unattended`.
    pub yolo_mode_id: Option<String>,
    /// Clients may offer Claude's mode taxonomy when the agent advertises no modes.
    pub legacy_mode_fallback: Option<bool>,
    /// Requires API 74, as do the two fields after it: without a reset time, the usage-limit
    /// banner quotes the agent's own status. Omitted means on.
    pub use_agent_wording: Option<bool>,
    /// How a user signs the agent in, shown when it reports a missing login.
    pub sign_in: Option<AgentSignInDeclaration>,
    /// Hints shown for a startup error whose message contains `match`, ignoring case.
    pub startup_error_hints: Vec<AgentStartupErrorHint>,
    /// The banner dropped from a terminal capture before auto-naming. Requires API 75. Left out
    /// when unset, since an older Client refuses a preview with a field it does not know.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_banner: Option<AgentStartupBannerDeclaration>,
}

/// An agent's startup banner, as regexes matched ignoring case.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStartupBannerDeclaration {
    /// Nothing is dropped unless the captured text matches this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// Leading lines that match any of these are dropped.
    pub lines: Vec<String>,
}

/// The compiled patterns of a startup banner.
pub struct StartupBannerMatcher {
    pub gate: Option<regex::Regex>,
    pub lines: regex::RegexSet,
}

impl AgentStartupBannerDeclaration {
    /// The compiled patterns, or the name of the field that does not compile.
    pub fn matcher(&self) -> Result<StartupBannerMatcher, &'static str> {
        let gate = self
            .gate
            .as_deref()
            .map(|gate| {
                regex::RegexBuilder::new(gate)
                    .case_insensitive(true)
                    .size_limit(AGENT_PROFILE_REGEX_SIZE_MAX)
                    .build()
            })
            .transpose()
            .map_err(|_| "gate")?;
        let lines = regex::RegexSetBuilder::new(&self.lines)
            .case_insensitive(true)
            .size_limit(AGENT_PROFILE_REGEX_SIZE_MAX)
            .build()
            .map_err(|_| "lines")?;
        Ok(StartupBannerMatcher { gate, lines })
    }
}

/// How a user signs an agent in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSignInDeclaration {
    /// Run in a terminal where the agent runs, such as `claude auth login`.
    pub command: String,
    /// The API key alternative, read from the environment that runs `aoe serve`.
    pub api_key_env: String,
    /// Replaces `command` in a sandboxed session, whose container cannot take a browser
    /// callback on localhost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_command: Option<String>,
}

/// A hint for a startup error.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStartupErrorHint {
    /// A literal substring of the error message, matched ignoring case.
    #[serde(rename = "match")]
    pub pattern: String,
    pub title: String,
    /// Plain text.
    pub body: String,
    /// An `https://` link to more help.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_url: Option<String>,
}

impl AgentProfileDeclaration {
    /// Whether any field the host executes with is declared.
    pub fn declares_execution(&self) -> bool {
        !self.clear_aliases.is_empty()
            || !self.compact_aliases.is_empty()
            || self.clear_requires_driven_reset.is_some()
            || self.yolo_mode_id.is_some()
            || self.legacy_mode_fallback.is_some()
    }
}

/// Options that ask for typed text, sent to Clients so they can recognise one on screen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentFreeTextOptionsDeclaration {
    /// The marker drawn before the highlighted option, such as `❯`.
    pub selected: String,
    /// The options' labels, taken literally.
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentCardAliasesDeclaration {
    pub execute: Vec<String>,
    pub read: Vec<String>,
    pub edit: Vec<String>,
    pub delete: Vec<String>,
    pub search: Vec<String>,
    pub fetch: Vec<String>,
    pub think: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSpecialTitlesDeclaration {
    pub skill_names: Vec<String>,
    pub workflow_names: Vec<String>,
    /// Deprecated: accepted so older manifests still parse, and ignored by the host.
    #[serde(skip_serializing)]
    pub schedule_names: Vec<String>,
    /// Deprecated: accepted so older manifests still parse, and ignored by the host.
    #[serde(skip_serializing)]
    pub harness_names: Vec<String>,
}

/// One tool's card header. Each field obeys the `TOOL_PRESENTATION_*` limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentToolPresentationDeclaration {
    /// A lucide icon name such as `calendar-plus`.
    pub icon: Option<String>,
    pub label: Option<String>,
    /// Templates tried in order; the first whose placeholders all resolve is the primary text.
    /// See [`parse_tool_template`].
    pub primary_templates: Vec<String>,
    /// Input arguments tried after the templates; the first one holding a string is the primary.
    pub primary_args: Vec<String>,
    /// The primary text when no template or argument resolves.
    pub fallback_primary: Option<String>,
    pub chips: Vec<String>,
    /// Chips appended after `chips`, each only when all its placeholders resolve.
    pub chip_templates: Vec<String>,
    /// Input arguments the card leaves out of its input block.
    pub omit_args: Vec<String>,
    pub role: Option<AgentToolRole>,
}

/// One piece of a tool presentation template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTemplatePart<'a> {
    Text(&'a str),
    Arg {
        name: &'a str,
        format: ToolTemplateFormat,
    },
}

/// How a `{name:format}` placeholder renders its argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTemplateFormat {
    /// `{name}`: a nonempty string.
    Text,
    /// `{name:duration}`: a number of seconds, such as `3m 14s`.
    Duration,
    /// `{name:duration_ms}`: a number of milliseconds.
    DurationMs,
    /// `{name:flag}`: the argument's name when it is `true`. Chip templates only.
    Flag,
}

/// Splits a template into text and placeholders, or `None` for a stray brace, an empty
/// argument name or an unknown format.
pub fn parse_tool_template(template: &str) -> Option<Vec<ToolTemplatePart<'_>>> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find(['{', '}']) {
        if rest[open..].starts_with('}') {
            return None;
        }
        if open > 0 {
            parts.push(ToolTemplatePart::Text(&rest[..open]));
        }
        let after = &rest[open + 1..];
        let close = after
            .find(['{', '}'])
            .filter(|&i| after[i..].starts_with('}'))?;
        let (name, format) = match after[..close].split_once(':') {
            None => (&after[..close], ToolTemplateFormat::Text),
            Some((name, "duration")) => (name, ToolTemplateFormat::Duration),
            Some((name, "duration_ms")) => (name, ToolTemplateFormat::DurationMs),
            Some((name, "flag")) => (name, ToolTemplateFormat::Flag),
            Some(_) => return None,
        };
        if name.is_empty() {
            return None;
        }
        parts.push(ToolTemplatePart::Arg { name, format });
        rest = &after[close + 1..];
    }
    if !rest.is_empty() {
        parts.push(ToolTemplatePart::Text(rest));
    }
    Some(parts)
}

/// The card a tool asks for where a header is not enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentToolRole {
    TodoList,
    Workflow,
}

/// Agent hooks installed into the agent's JSON settings file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentHooksDeclaration {
    /// Settings file relative to the home directory, such as `.claude/settings.json`.
    pub settings_rel_path: String,
    /// Environment variable that relocates the settings directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir_env_var: Option<String>,
    pub format: AgentHookFormat,
    pub events: Vec<AgentHookEventDeclaration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHookFormat {
    JsonSettings,
    /// AoE's own top-level `aoe` group of `<event>` lists. An event with a `matcher` holds
    /// `{ matcher, hooks: [...] }` entries, one without holds the commands directly. Every command
    /// prints `{}`, for an agent that reads hook stdout as JSON.
    JsonNamedGroups,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHookStatus {
    Running,
    Waiting,
    Idle,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHookIdentityField {
    SessionId,
    ConversationIdOrSessionId,
    /// `rootConversationId` only, which a subagent's hook sets to its top-level conversation.
    RootConversationId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentHookEventDeclaration {
    /// One of [`AGENT_HOOK_EVENTS`].
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentHookStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_field: Option<AgentHookIdentityField>,
    /// Tools that block on the user for their whole run; the hook writes `waiting` for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_tools: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTrustLocation {
    /// The agent's config directory, else the home directory.
    ConfigDirOrHome,
    /// The home directory, where `file` may name folders.
    Home,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTrustSandbox {
    Always,
    YoloOnly,
}

/// A literal leaf written at the pointer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentTrustValue {
    Bool(bool),
    String(String),
}

/// One leaf written into a JSON file, such as `/projects/{path}/hasTrustDialogAccepted`, or the
/// project path appended to a list, such as `/trustedWorkspaces/-`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTrustDeclaration {
    /// A single file name inside the location; with [`AgentTrustLocation::Home`], a relative path.
    pub file: String,
    pub location: AgentTrustLocation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir_env_var: Option<String>,
    /// See [`TrustPointer`].
    pub pointer: String,
    pub value: AgentTrustValue,
    pub sandbox: AgentTrustSandbox,
}

/// A container directory a declared config-dir variable may name: absolute and
/// normalized, away from the home directory itself and the host-provided mounts.
pub fn container_dir_ok(dir: &str) -> bool {
    const RESERVED: [&str; 6] = [
        "/workspace",
        "/aoe",
        "/proc",
        "/sys",
        "/dev",
        "/tmp/aoe-hooks",
    ];
    let Some(rest) = dir.strip_prefix('/') else {
        return false;
    };
    dir.len() <= AGENT_HOOK_PATH_MAX
        && dir != "/root"
        && !rest.is_empty()
        && rest.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.contains([':', ',', '\\'])
                && part.chars().all(|c| !c.is_control())
        })
        && !RESERVED
            .iter()
            .any(|reserved| dir == *reserved || dir.starts_with(&format!("{reserved}/")))
}

impl AgentIntegrationContribution {
    /// The directory a declared config-dir variable names in the container, else `default`.
    fn container_config_dir(&self, var: Option<&str>, default: String) -> String {
        var.and_then(|var| self.launch.as_ref()?.container_env.get(var))
            .map_or(default, |dir| dir.trim_end_matches('/').to_string())
    }

    /// Where a sandbox sees the declared hooks file, else `None`.
    pub fn container_hooks_file(&self) -> Option<String> {
        let hooks = self.hooks.as_ref()?;
        let (dir, leaf) = hooks.settings_rel_path.rsplit_once('/')?;
        let dir =
            self.container_config_dir(hooks.config_dir_env_var.as_deref(), format!("/root/{dir}"));
        Some(format!("{dir}/{leaf}"))
    }

    /// Where a sandbox sees the declared trust file, else `None`.
    pub fn container_trust_file(&self) -> Option<String> {
        let trust = self.trust.as_ref()?;
        let dir =
            self.container_config_dir(trust.config_dir_env_var.as_deref(), "/root".to_string());
        Some(format!("{dir}/{}", trust.file))
    }

    /// Whether the declared hooks and trust files are one path, or one lies below the
    /// other: in a sandbox, or on the host for a [`AgentTrustLocation::Home`] trust file,
    /// which no variable moves away from the default hooks path. Neither can be a directory.
    pub fn hooks_and_trust_overlap(&self) -> bool {
        let overlap = |a: &str, b: &str| {
            let (a, b) = (std::path::Path::new(a), std::path::Path::new(b));
            a.starts_with(b) || b.starts_with(a)
        };
        let (Some(hooks), Some(trust)) = (&self.hooks, &self.trust) else {
            return false;
        };
        (trust.location == AgentTrustLocation::Home
            && overlap(&hooks.settings_rel_path, &trust.file))
            || self
                .container_hooks_file()
                .zip(self.container_trust_file())
                .is_some_and(|(hooks, trust)| overlap(&hooks, &trust))
    }
}

/// Where a trust pointer puts the project path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustPointer<'a> {
    /// The segments down to the leaf. The one `{path}` segment receives the project path as a key.
    Leaf(Vec<&'a str>),
    /// The segments of a list the project path is appended to, from a pointer ending in `/-`,
    /// JSON Pointer's end of a list.
    Append(Vec<&'a str>),
}

/// The pointer's shape, or `None` unless it is a valid trust pointer.
pub fn parse_trust_pointer(pointer: &str) -> Option<TrustPointer<'_>> {
    let rest = pointer.strip_prefix('/')?;
    let segments: Vec<&str> = rest.split('/').collect();
    let well_formed = segments.len() <= AGENT_TRUST_POINTER_SEGMENTS_MAX
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment.len() <= AGENT_HOOK_STRING_MAX
                && (*segment == "{path}"
                    || (!segment.contains(['{', '}', '~'])
                        && segment.chars().all(|c| !c.is_control())))
        })
        && segments
            .iter()
            .all(|segment| segment.parse::<usize>().is_err());
    if !well_formed {
        return None;
    }
    let paths = segments
        .iter()
        .filter(|segment| **segment == "{path}")
        .count();
    match (paths, segments.split_last()) {
        (1, _) => Some(TrustPointer::Leaf(segments)),
        (0, Some((&"-", list))) if !list.is_empty() => Some(TrustPointer::Append(list.to_vec())),
        _ => None,
    }
}

/// Session-id capture owned by the plugin worker.
///
/// The host owns the write only: it accepts a shape-checked report through the
/// guarded capture path, so the provider's stores and wire formats stay in the
/// plugin instead of in the host. The fields below describe the host-driven
/// polling that a later host version will add; this one validates them without
/// calling them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSessionIdDeclaration {
    /// Worker RPC that will return `{ session_id, generation }` per poll.
    pub method: String,
    /// Reserved: accepted and validated, never called by a launch (ADR 0008).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_method: Option<String>,
    /// Deadline for one future call. A timeout means no capture for that poll.
    #[serde(default = "default_session_id_timeout_ms")]
    pub timeout_ms: u64,
}

pub const SESSION_ID_TIMEOUT_MS_MIN: u64 = 250;
pub const SESSION_ID_TIMEOUT_MS_MAX: u64 = 30_000;

fn default_session_id_timeout_ms() -> u64 {
    5_000
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentLaunchDeclaration {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oneshot_flag: Option<String>,
    /// Requires API 48: `oneshot_flag` takes the prompt as its value, so the host
    /// puts the prompt right after it and a model after the prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub oneshot_flag_takes_prompt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yolo: Option<AgentYoloDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    /// Requires API 52: flag naming the agent's own session at launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name_flag: Option<String>,
    /// Requires API 52: model alias for cheap one-shot calls such as titles.
    /// Needs `model_flag` and `oneshot_flag`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oneshot_cheap_model: Option<String>,
    /// Requires API 72: the agent's in-session command that reopens a prior
    /// conversation, with one `{id}` placeholder, such as `/resume {id}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
    /// Requires API 72: the arguments a managed conversation may carry. Absent
    /// means a bundled or the host's generic table, not "accept anything".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_argv: Option<ManagedArgvDeclaration>,
    /// Requires API 75: the agent reads bare positional words as startup turns.
    /// Present makes positional words turns; absent means the agent has none.
    /// A takeover without this table keeps its bundled fallback's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_turns: Option<AgentStartupTurnsDeclaration>,
    /// Requires API 75: how the agent forks a conversation. Absent means a
    /// bundled agent's own fork, else no fork.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<AgentForkDeclaration>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub container_env: BTreeMap<String, String>,
    /// Environment this provider's launch adds on the host and in a container.
    /// Values are templates over [`LAUNCH_ENV_VARIABLES`]: another name fails
    /// validation at install, and one whose value no launch can resolve refuses
    /// that launch. `container_env` is applied after this one, so in a sandbox
    /// it wins a shared key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
    #[serde(default)]
    pub host_only: bool,
    /// Pause between typing a message into the agent's pane and sending Enter,
    /// for an agent whose composer reads a fast burst as a paste and drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_keys_enter_delay_ms: Option<u64>,
    /// Case-insensitive screen substrings that show the agent's input box is
    /// up; any one match means a prompt can be typed. Empty means readiness
    /// cannot be told from a dialog, so a prompt is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ready_markers: Vec<String>,
    /// Case-insensitive screen substrings that show the agent is blocking input
    /// on something of its own even though its input box is drawn: a question
    /// modal, an account limit, a first-run dialog. Any one match refuses the
    /// prompt, whatever the ready markers say, because a marker can only say
    /// the box exists, never that the box is the thing accepting input.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_markers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<AgentResumeDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<AgentCaptureDeclaration>,
}

/// The native argv a managed conversation may carry. The host's per-backend
/// rules (value shapes, config keys, session directories) still apply on top.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedArgvDeclaration {
    /// Options that take one value, as `--opt value` or `--opt=value`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub value_options: Vec<String>,
    /// Options that take no value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<String>,
    /// Native subcommands refused as the final word where the backend reads a
    /// final word as the startup prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden_subcommands: Vec<String>,
    /// Flags that pick a native conversation, so AoE does not inject its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selector_flags: Vec<String>,
    /// Flags whose presence disables the agent's user hooks, and so AoE's
    /// session-id hook.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_disabling: Vec<String>,
    /// Options that disable user hooks unless their comma-separated value
    /// lists `contains`; a missing value disables them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_disabling_unless: Vec<ManagedArgvHookException>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedArgvHookException {
    pub option: String,
    pub contains: String,
}

/// Entries per `managed_argv` list.
pub const MANAGED_ARGV_LIST_MAX: usize = 64;
/// Bytes per `managed_argv` token.
pub const MANAGED_ARGV_TOKEN_MAX: usize = 64;

/// How an agent's command-line options consume words, so the host can find
/// the bare positional startup turns among them. Unknown long options fail
/// open and consume a following non-flag word.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStartupTurnsDeclaration {
    /// Options whose value is the next word, even a flag-shaped one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub value_options: Vec<String>,
    /// Options whose value is optional: the next word is theirs unless it
    /// starts with `-`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_value_options: Vec<String>,
    /// Options that take no value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentYoloDeclaration {
    Flag {
        flag: String,
    },
    Always,
    Env {
        key: String,
        value: String,
    },
    /// Requires API 76: two generations of the agent's launch interface, picked
    /// against the installed binary's `--help` (`legacy` when help lists
    /// `legacy_help_flag`, `--fork` by default, and `current` for any other
    /// nonempty answer). The arms must not nest.
    EitherGeneration {
        /// A flag the legacy generation's help lists and the current one does
        /// not; when absent the host uses `--fork`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        legacy_help_flag: Option<String>,
        legacy: Box<AgentYoloDeclaration>,
        current: Box<AgentYoloDeclaration>,
    },
}

impl AgentYoloDeclaration {
    /// The help flag that distinguishes the legacy generation, when declared.
    pub fn legacy_help_flag(&self) -> Option<&str> {
        match self {
            Self::EitherGeneration {
                legacy_help_flag, ..
            } => legacy_help_flag.as_deref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentResumeDeclaration {
    Flag {
        flag: String,
    },
    FlagPair {
        existing: String,
        new_session: String,
    },
    Subcommand {
        command: String,
    },
}

/// How an agent forks a conversation into a new session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentForkDeclaration {
    /// Launch arguments: flags, one `{parent}` and at most one `{child}`, each
    /// as a flag's value. The host mints `{child}` under `capture.preassign`;
    /// without `{child}` the agent mints the child id.
    pub args: String,
}

pub const AGENT_FORK_ARGS_MAX: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCaptureBackend {
    Claude,
    OpenCode,
    Codex,
    /// The plugin's agent-side extension writes the conversation id into the
    /// session's hook sidecar, so the host parses no provider format.
    ExtensionSidecar,
    Gemini,
    Hermes,
    Kimi,
    Pi,
    PrimeAgent,
    /// Deprecated: kept for manifests that still ask for it; the bundled OMP
    /// fallback still launches through it. New declarations use
    /// `extension_sidecar`, a store declaration and `startup_turns`.
    Omp,
}

impl AgentCaptureBackend {
    /// Whether this backend captures one pane's conversation, which a resume
    /// needs published in a pane-scoped context.
    pub fn captures_pane(self) -> bool {
        matches!(self, Self::Omp | Self::ExtensionSidecar)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCaptureContext {
    PaneScoped,
    Preassigned,
    ManagedExclusiveStore,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCaptureDeclaration {
    pub backend: AgentCaptureBackend,
    pub host: AgentCaptureContext,
    pub sandbox: AgentCaptureContext,
    /// The host mints the conversation id and passes it through `resume.new_session`.
    /// Requires API 62, `resume = flag_pair` and `backend = "extension_sidecar"`. The host
    /// mints only where the context in use (`sandbox` in a sandboxed session, else `host`)
    /// is `pane_scoped`; `unsupported` mints nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preassign: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDetectionDeclaration {
    pub mode: AgentDetectionMode,
    /// Pane rules the host applies when no report describes the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<Vec<AgentPaneRuleDeclaration>>,
    /// Requires API 76: the agent's input box, read only to cut the regions around it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_box: Option<AgentPaneInputBox>,
    /// Requires API 76: landmark lines the `after(name)` and `above(name, n)` regions cut at.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub markers: BTreeMap<String, AgentPaneMarker>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPaneInputBox {
    /// Regex for the prompt glyph, anchored at the start of a line.
    pub prompt: String,
    /// Regexes matched against trimmed lines for input-box chrome.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chrome: Vec<String>,
    /// Trailing status regex matched with ASCII whitespace removed. A nonempty match can
    /// recover an adjacent status at a live prompt when the suffix wraps onto later rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_suffix: Option<String>,
    /// Regex for the complete footer below a bordered prompt during suffix recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_footer: Option<String>,
}

/// The last line that holds every `contains` and matches any `line_regex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPaneMarker {
    #[serde(default, skip_serializing_if = "PanePatterns::is_empty")]
    pub contains: PanePatterns,
    #[serde(default, skip_serializing_if = "PanePatterns::is_empty")]
    pub line_regex: PanePatterns,
    /// Join up to this many lines, for a line a narrow pane wraps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentDetectionMode {
    /// The integration owns status: no report means `Unknown`.
    NativeOnly,
    /// A report decides status when it describes the session, otherwise the
    /// declared pane rules do.
    NativeOrPane,
}

impl AgentDetectionMode {
    pub fn reads_pane(self) -> bool {
        matches!(self, Self::NativeOrPane)
    }
}

/// An agent-side extension the plugin ships and AoE installs on request.
///
/// The files run inside the agent process, so AoE treats them as the plugin's
/// own: it writes them only into the agent's config directory, records what it
/// wrote, replaces and removes only those files, and leaves any file it did not
/// install untouched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentExtensionDeclaration {
    /// The agent's config directory under the home directory, such as `.omp/agent`.
    pub config_dir: String,
    /// Environment variable that relocates `config_dir` on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir_env_var: Option<String>,
    pub files: Vec<AgentExtensionFileDeclaration>,
}

/// One file, shipped in the plugin tree and written under the agent's config directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentExtensionFileDeclaration {
    /// Plugin-relative path of the file AoE copies.
    pub source: String,
    /// Path under the agent's config directory the file is written to.
    pub target: String,
}

/// One agent config directory the sandbox mounts from a seeded store.
/// Credentials are not declarable: files and directories are plain relative names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSandboxMount {
    /// Directory under the host home, such as `.claude`.
    pub host_dir: String,
    /// Directory under `/root` in the container; the row's unique key.
    pub container_dir: String,
    /// A `launch.container_env` key whose value must be `/root/<container_dir>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir_env_var: Option<String>,
    /// Files refreshed from the host on each launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copy_files: Vec<String>,
    /// Directories seeded only while individually absent in the store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copy_dirs: Vec<String>,
    /// Subset of `copy_files` that is not overwritten once present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserve_files: Vec<String>,
    /// Guarded native-state globs relative to the mount; `*` is the only wildcard.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_state: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_process_markers: Vec<String>,
    /// Files whose imports are followed, such as `CLAUDE.md`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_imports_in: Vec<String>,
    /// The agent retains native resume when any of its rows sets this.
    #[serde(default)]
    pub retains_native_resume: bool,
    /// Files written into the container home from a named host seed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub home_seed_files: Vec<AgentHomeSeedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentHomeSeedFile {
    /// A plain file name in the container home; it must be the seed's own name.
    pub name: String,
    pub seed: HomeSeed,
}

/// Seeds the host owns. A plugin names one; it never supplies the content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeSeed {
    ClaudeOnboarding,
    GithubCredentialGitconfig,
}

impl HomeSeed {
    /// The only file name the seed may be written to.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::ClaudeOnboarding => ".claude.json",
            Self::GithubCredentialGitconfig => ".sandbox-gitconfig",
        }
    }
}

pub const AGENT_SANDBOX_MOUNTS_MAX: usize = 4;
pub const AGENT_SANDBOX_LIST_MAX: usize = 32;

pub const AGENT_EXTENSION_FILES_MAX: usize = 16;
pub const AGENT_EXTENSION_PATH_MAX: usize = 256;

/// One declared pane rule. Rules are read in declaration order and the first match wins; no
/// match reads the hook, then `idle`. Every condition a rule sets must hold.
///
/// Below API 76 only [`Self::single_pattern`]'s form is valid.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPaneRuleDeclaration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentIntegrationStatus>,
    /// Instead of `status`: the last known status stands.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_status: bool,
    /// The slice of the ANSI-stripped capture to match; the whole capture when absent, or for
    /// a clause, its parent's slice. A rule never matches an empty slice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The match is the agent's live chrome, so the status publishes without a second poll and
    /// a `waiting` skips the check for a shell left behind by an agent that exited. Needs `region`.
    /// Ignored on a rule that reads the title, and on a match the visible rows alone don't give.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub visible: bool,
    /// Case-insensitive substrings, all of which must appear.
    #[serde(default, skip_serializing_if = "PanePatterns::is_empty")]
    pub contains: PanePatterns,
    /// Case-insensitive substrings, at least one of which must appear.
    #[serde(default, skip_serializing_if = "PanePatterns::is_empty")]
    pub contains_any: PanePatterns,
    /// Rust regexes over the slice as written, all of which must match.
    #[serde(default, skip_serializing_if = "PanePatterns::is_empty")]
    pub regex: PanePatterns,
    /// Rust regexes that must each match some line.
    #[serde(default, skip_serializing_if = "PanePatterns::is_empty")]
    pub line_regex: PanePatterns,
    /// How many lines each `line_regex` must match; 1 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_lines: Option<usize>,
    /// Clauses take the matcher keys and `region`. At least one must match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub any: Vec<AgentPaneRuleDeclaration>,
    /// Every clause must match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<AgentPaneRuleDeclaration>,
    /// No clause may match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not: Vec<AgentPaneRuleDeclaration>,
    /// The hook write that must stand too, or the only condition of a rule with no region
    /// and no matcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<AgentPaneHook>,
}

impl AgentPaneRuleDeclaration {
    pub fn has_matcher(&self) -> bool {
        [
            &self.contains,
            &self.contains_any,
            &self.regex,
            &self.line_regex,
        ]
        .iter()
        .any(|patterns| !patterns.is_empty())
            || [&self.any, &self.all, &self.not]
                .iter()
                .any(|clauses| !clauses.is_empty())
    }

    /// The key and pattern of a rule in the one form valid below API 76: a `status` and a
    /// single `contains` or `regex` string.
    pub fn single_pattern(&self) -> Option<(&'static str, &str)> {
        let form = Self {
            status: self.status,
            contains: self.contains.clone(),
            regex: self.regex.clone(),
            ..Self::default()
        };
        if *self != form {
            return None;
        }
        match (&self.contains, &self.regex) {
            (PanePatterns::One(text), regex) if regex.is_empty() => Some(("contains", text)),
            (contains, PanePatterns::One(text)) if contains.is_empty() => Some(("regex", text)),
            _ => None,
        }
    }

    /// Whether the rule or a clause in it reads the terminal title.
    pub fn reads_title(&self) -> bool {
        self.region.as_deref() == Some("osc_title")
            || [&self.any, &self.all, &self.not]
                .into_iter()
                .flatten()
                .any(Self::reads_title)
    }

    /// The hook decides alone, whatever is on screen.
    pub fn is_hook_only(&self) -> bool {
        self.hook.is_some() && self.region.is_none() && !self.has_matcher()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPaneHook {
    pub status: AgentIntegrationStatus,
    /// Past this age the rule no longer matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_secs: Option<u64>,
}

/// One pattern or a list of them, kept as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PanePatterns {
    One(String),
    Many(Vec<String>),
}

impl Default for PanePatterns {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl From<PanePatterns> for Vec<String> {
    fn from(patterns: PanePatterns) -> Self {
        match patterns {
            PanePatterns::One(pattern) => vec![pattern],
            PanePatterns::Many(patterns) => patterns,
        }
    }
}

impl PanePatterns {
    pub fn as_slice(&self) -> &[String] {
        match self {
            Self::One(pattern) => std::slice::from_ref(pattern),
            Self::Many(patterns) => patterns,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentReplyDeclaration {
    pub allow: Vec<AgentKeyDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_always: Option<Vec<AgentKeyDeclaration>>,
    pub deny: Vec<AgentKeyDeclaration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentKeyDeclaration {
    Literal { value: String },
    Named { value: String },
}

impl AgentIntegrationContribution {
    pub fn provider_compat(&self, version: &str) -> Result<(), String> {
        if self.provider_versions.is_empty() {
            return Ok(());
        }
        let parsed = semver::Version::parse(version)
            .map_err(|e| format!("invalid {} runtime version {version:?}: {e}", self.tool))?;
        for range in &self.provider_versions {
            let requirement = semver::VersionReq::parse(range)
                .map_err(|e| format!("invalid provider_versions range {range:?}: {e}"))?;
            if requirement.matches(&parsed) {
                return Ok(());
            }
        }
        Err(format!(
            "{} runtime {version} is unsupported; supported provider_versions: {}; install a supported runtime or update the integration plugin",
            self.tool,
            self.provider_versions.join(" or ")
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentIntegrationStatus {
    Running,
    Waiting,
    Idle,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIntegrationSnapshot {
    pub schema_version: u32,
    pub instance_id: String,
    pub provider_version: String,
    pub provider_session_id: String,
    pub writer_pid: u32,
    /// The launch that wrote a sandboxed report, copied from `AOE_SESSION_SOURCE`.
    /// The host ignores a sandboxed report whose value is not the active launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    pub revision: u64,
    pub status: AgentIntegrationStatus,
    /// Function-key names sent only to wake the provider extension after a user reply.
    #[serde(default)]
    pub reply_keys: Vec<String>,
    pub prompt: Option<AgentIntegrationPrompt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum AgentIntegrationPrompt {
    Approval {
        id: String,
        title: String,
        allow_always: bool,
    },
    Question {
        id: String,
        title: String,
        questions: Vec<AgentIntegrationQuestion>,
    },
}

impl AgentIntegrationPrompt {
    pub fn id(&self) -> &str {
        match self {
            Self::Approval { id, .. } | Self::Question { id, .. } => id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIntegrationQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<AgentIntegrationOption>,
    #[serde(default)]
    pub multi: bool,
    pub recommended: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIntegrationOption {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIntegrationAnswer {
    pub id: String,
    pub selected_options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_input: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationApprovalChoice {
    Allow,
    AllowAlways,
    Deny,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum AgentIntegrationResponse {
    Approval {
        choice: IntegrationApprovalChoice,
    },
    Question {
        answers: Vec<AgentIntegrationAnswer>,
    },
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIntegrationReply<'a> {
    pub schema_version: u32,
    pub instance_id: &'a str,
    pub provider_session_id: &'a str,
    pub writer_pid: u32,
    pub revision: u64,
    pub prompt_id: &'a str,
    /// The full prompt identity the reply answers, so recovery cannot bind an
    /// older decision to a replacement prompt that reuses `prompt_id`.
    pub nonce: &'a str,
    pub response_id: String,
    pub response: AgentIntegrationResponse,
}

/// The leading `NAME=value` assignments and the executable word of a launch
/// command, plus how many of the words are assignments.
///
/// Discovery checks that executable without running anything, and the launch
/// passes these words to `exec env` unchanged. Only spaces and tabs separate
/// them, and no word may contain anything the launch shell would act on, so a
/// probed word is the word `env` receives. Quoting, expansion, field splitting
/// and command separators therefore cannot make discovery disagree with the
/// launch. Only the prefix is inspected: arguments after the executable are
/// never parsed.
pub fn launch_prefix(command: &str) -> Option<(Vec<&str>, usize)> {
    let mut words: Vec<&str> = Vec::new();
    for word in command.split([' ', '\t']) {
        // Repeated separators produce no word in the shell either.
        if word.is_empty() {
            continue;
        }
        if !literal_word(word) {
            return None;
        }
        if let Some((key, _)) = word.split_once('=') {
            // `env` reads every `NAME=value` word as an assignment, valid name
            // or not, so one it cannot set is not a launchable program either.
            if !valid_env_key(key) {
                return None;
            }
            words.push(word);
            continue;
        }
        // `env` reads a leading `-` word as its own option, never a program.
        if word.starts_with('-') {
            return None;
        }
        let assignments = words.len();
        words.push(word);
        return Some((words, assignments));
    }
    None
}

/// Every word of a direct launch command and how many leading ones are
/// assignments, or `None` when the whole command is not one.
///
/// A direct launch is [`launch_prefix`]'s executable plus only literal words
/// after it, so arguments appended to the command reach that executable instead
/// of a pipe, redirection or separate command. [`launch_prefix`] itself stops at
/// the executable and never inspects the tail.
pub fn direct_launch_words(command: &str) -> Option<(Vec<&str>, usize)> {
    let (_, assignments) = launch_prefix(command)?;
    let words: Vec<&str> = command
        .split([' ', '\t'])
        .filter(|word| !word.is_empty())
        .collect();
    words
        .iter()
        .all(|word| literal_word(word))
        .then_some((words, assignments))
}

/// Whether the launch shell leaves a word intact: no separators, redirections,
/// globs, braces, expansions, quoting or whitespace other than what
/// `launch_prefix` already split on. A newline is a command separator to the
/// shell and a non-breaking space is one to `split_whitespace`, so both would
/// make the probed words differ from the launched ones.
fn literal_word(word: &str) -> bool {
    word.chars().all(|c| {
        !c.is_whitespace()
            && !c.is_control()
            && !matches!(
                c,
                '\'' | '"'
                    | '\\'
                    | '$'
                    | '`'
                    | '~'
                    | '#'
                    | ';'
                    | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '*'
                    | '?'
                    | '['
                    | ']'
            )
    })
}

/// Whether a plugin's ACP `env` may not name `key`: aoe's own variables, infrastructure and
/// dynamic-linker keys, and interpreter hooks that run code in the adapter. The host drops
/// these at resolve time, so a manifest declaring one is refused.
pub fn acp_env_denied(key: &str) -> bool {
    const DENIED: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "TERM",
        "NODE_OPTIONS",
        "BASH_ENV",
        "ENV",
        "PYTHONPATH",
        "PYTHONSTARTUP",
        "GIT_SSH_COMMAND",
        "SHELL",
        "TMPDIR",
    ];
    key.starts_with("AOE_")
        || key.starts_with("LD_")
        || key.starts_with("DYLD_")
        || DENIED.contains(&key)
}

pub(crate) fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The closed set of variables a launch declaration interpolates into
/// [`AgentLaunchDeclaration::env`].
///
/// Values a provider needs at launch that a literal declaration cannot state
/// come from here instead of from a worker call, so a launch has no plugin
/// round trip to time out. Install rejects any other name, and a name in this
/// set whose value cannot be resolved refuses that launch rather than starting
/// the agent unwrapped.
pub const LAUNCH_ENV_VARIABLES: [&str; 5] =
    ["cwd", "home", "instance_dir", "instance_id", "launch_id"];

/// The diagnostic names the rejected placeholder as well as the template, both
/// escaped: the name comes from the manifest unchecked, and this text reaches
/// install errors and the consent preview, so a control or format character in
/// it must not be printed raw.
fn unknown_launch_variable(name: &str, template: &str) -> String {
    format!(
        "unknown launch template variable {name:?} in {template:?}; expected one of {}",
        LAUNCH_ENV_VARIABLES.join(", ")
    )
}

/// Calls `visit` with each literal run and each `{name}` of `template`, in order.
/// A name outside [`LAUNCH_ENV_VARIABLES`] or an unclosed `{` is an error.
fn walk_launch_template(
    template: &str,
    mut visit: impl FnMut(Result<&str, &str>) -> Result<(), String>,
) -> Result<(), String> {
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        visit(Ok(&rest[..open]))?;
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            return Err(format!("unclosed `{{` in launch template {template:?}"));
        };
        let name = &after_open[..close];
        if !LAUNCH_ENV_VARIABLES.contains(&name) {
            return Err(unknown_launch_variable(name, template));
        }
        visit(Err(name))?;
        rest = &after_open[close + 1..];
    }
    visit(Ok(rest))
}

/// Whether `template` names only [`LAUNCH_ENV_VARIABLES`], for manifest
/// validation. A manifest carrying any other name is rejected at install rather
/// than left for a launch to resolve.
pub fn validate_launch_template(template: &str) -> Result<(), String> {
    walk_launch_template(template, |_| Ok(()))
}

/// Expands `template` with the value `resolve` returns for each name. A name
/// `resolve` has no value for fails the render, so a launch is refused rather
/// than started with the placeholder text.
pub fn render_launch_template(
    template: &str,
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let mut out = String::new();
    walk_launch_template(template, |piece| {
        match piece {
            Ok(text) => out.push_str(text),
            Err(name) => out.push_str(&resolve(name).ok_or_else(|| {
                format!("launch template variable {name:?} cannot be resolved for this launch")
            })?),
        }
        Ok(())
    })?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{direct_launch_words, launch_prefix, render_launch_template};

    #[test]
    fn launch_prefix_stops_at_the_executable() {
        assert_eq!(
            launch_prefix("PATH=/opt/agents/bin acmebot --filter='a b'"),
            Some((vec!["PATH=/opt/agents/bin", "acmebot"], 1))
        );
        assert_eq!(
            launch_prefix("acmebot \"$(printf x)\" `unrun`"),
            Some((vec!["acmebot"], 0))
        );
        assert_eq!(launch_prefix("TOKEN=local"), None);
        // Not assignments `env` can set, and `env` options, not programs.
        assert_eq!(launch_prefix("9INVALID=1 acmebot"), None);
        assert_eq!(launch_prefix("=x acmebot"), None);
        assert_eq!(launch_prefix("-i acmebot"), None);
        assert_eq!(launch_prefix("  "), None);
    }

    #[test]
    fn launch_prefix_refuses_shell_syntax_before_the_executable() {
        for command in [
            "PATH=$HOME/bin acmebot",
            "PATH=\"$HOME/bin\" acmebot",
            "PATH=${HOME}/bin acmebot",
            "PATH=${HOME/bin acmebot",
            "PATH=~/bin acmebot",
            "~/bin/acmebot",
            "PATH=/opt/agents\\\n/bin acmebot",
            "\"acmebot",
            "'acmebot",
            "\"\" acmebot",
            "PATH=$(printf /tmp) acmebot",
            "PATH=`echo /tmp` acmebot",
            "PATH=/tmp # comment",
            // A newline ends the shell command, so `env` would run without an
            // executable instead of running the probed one.
            "TOKEN=local\nacmebot",
            "TOKEN=local\r\nacmebot",
            // Command separators and redirections split or redirect the launch.
            "TOKEN=local; acmebot",
            "TOKEN=local; acmebot",
            "TOKEN=local&acmebot",
            "TOKEN=local|acmebot",
            "TOKEN=local&&acmebot",
            "PATH=/opt/a>b acmebot",
            "PATH=/opt/a<b acmebot",
            "PATH=(x) acmebot",
            // Globs and braces expand to words discovery never sees.
            "PATH=/opt/*/bin acmebot",
            "PATH=/opt/[ab]/bin acmebot",
            "PATH=/opt/?/bin acmebot",
            "PATH={/opt/a,/opt/b} acmebot",
            // Non-ASCII whitespace is not a shell word separator.
            "TOKEN=local\u{a0}acmebot",
        ] {
            assert_eq!(launch_prefix(command), None, "{command:?}");
        }
    }

    #[test]
    fn direct_launch_words_keep_the_literal_tail() {
        assert_eq!(
            direct_launch_words("TOKEN=local acmebot --flag"),
            Some((vec!["TOKEN=local", "acmebot", "--flag"], 1))
        );
        assert_eq!(direct_launch_words("acmebot"), Some((vec!["acmebot"], 0)));
        for command in [
            // Appended arguments would land on the pipe or the next command.
            "acmebot | tee /tmp/acmebot.log",
            "acmebot; echo done",
            "acmebot && echo done",
            "acmebot > /tmp/acmebot.log",
            "acmebot # trailing comment",
            // A quoted argument cannot be re-formed from words `env` receives.
            "acmebot --flag='a b'",
            "",
        ] {
            assert_eq!(direct_launch_words(command), None, "{command}");
        }
    }

    #[test]
    fn launch_template_renders_known_names_and_refuses_the_rest() {
        let resolve = |name: &str| (name != "instance_dir").then(|| format!("<{name}>"));
        assert_eq!(
            render_launch_template("{cwd}:{home}/{instance_id}-{launch_id}{{", resolve),
            Err(
                "unclosed `{` in launch template \"{cwd}:{home}/{instance_id}-{launch_id}{{\""
                    .into()
            )
        );
        assert_eq!(
            render_launch_template("{cwd}:{home}/{instance_id}-{launch_id} x", resolve).as_deref(),
            Ok("<cwd>:<home>/<instance_id>-<launch_id> x")
        );
        assert!(render_launch_template("{instance_dir}", resolve)
            .unwrap_err()
            .contains("cannot be resolved"));
        assert!(render_launch_template("{other}", resolve)
            .unwrap_err()
            .contains("unknown launch template variable"));
    }
}
