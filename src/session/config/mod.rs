//! User configuration management: the app `Config` plus the profile, repo,
//! container, and settings-schema layers that derive from it.

pub mod container_config;
#[cfg(test)]
pub(crate) mod persisted_sample;
pub mod profile_config;
pub mod repo_config;
pub mod settings_schema;
pub(crate) mod stamp;

use self::repo_config::{HooksConfig, HostHooksConfig};
use super::get_app_dir;
use anyhow::Result;
use aoe_settings_derive::SettingsSection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
thread_local! {
    pub(crate) static LOAD_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_profile")]
    pub default_profile: String,

    #[serde(default)]
    pub theme: ThemeConfig,

    #[serde(default)]
    pub updates: UpdatesConfig,

    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub speech: SpeechConfig,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub worktree: WorktreeConfig,

    #[serde(default)]
    pub sandbox: SandboxConfig,

    #[serde(default)]
    pub tmux: TmuxConfig,

    #[serde(default)]
    pub systemd: SystemdSettings,

    #[serde(default)]
    pub session: SessionConfig,

    #[serde(default)]
    pub diff: DiffConfig,

    #[serde(default)]
    pub hooks: HooksConfig,

    /// Host-side lifecycle hooks. Profile/global only; never honored from a
    /// repo's `.agent-of-empires/config.toml` (these run commands on the host).
    #[serde(default)]
    pub host_hooks: HostHooksConfig,

    #[serde(default)]
    pub sound: crate::sound::SoundConfig,

    #[serde(default)]
    pub status_hooks: crate::status_hooks::StatusHookConfig,

    #[serde(default)]
    pub app_state: AppStateConfig,

    #[serde(default)]
    pub web: WebConfig,

    #[serde(default)]
    pub mcp: McpConfig,

    #[serde(default)]
    pub serve: ServeConfig,

    #[serde(default)]
    pub auth: AuthConfig,

    #[serde(default)]
    pub acp: AcpConfig,

    #[serde(default)]
    pub logging: LoggingConfig,

    /// Trusted global/profile agent runtime overrides. Repo config does not
    /// merge this section, because hook installation writes durable agent files.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentRuntimeConfig>,

    /// Environment variables injected into the host command line for every
    /// session spawned at global scope. Entries are `KEY=value`, `KEY=$VAR`
    /// (read VAR from the host env), `KEY=$$literal` (escape a `$`), or
    /// bare `KEY` (passthrough from the host env). Values are passed through
    /// verbatim; `~` is not expanded, use an absolute path. Profiles can
    /// replace this list via their own `environment` field. Sandboxed
    /// sessions ignore this list; configure `sandbox.environment` instead.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    pub environment: Vec<String>,

    /// User-defined tool sessions: name -> config.
    /// Tools are launched in the selected session's working directory and
    /// persist as independent tmux sessions until the parent agent session
    /// is deleted. Access via hotkey, the tool picker (`;`), or command
    /// palette (Ctrl+K).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tools: HashMap<String, ToolSessionConfig>,

    /// TUI home-view key overrides: action name to chords in the
    /// `live_send_leader` grammar, replacing that action's keys in both
    /// hotkey modes. `[]` unbinds. Global only; outside the settings schema
    /// because the TUI page that lists it is read-only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keybinds: BTreeMap<String, Vec<String>>,

    /// Per-plugin configuration keyed by plugin id (`[plugins."aoe.web"]`).
    /// An explicit typed map rather than a root-level flatten, so plugin
    /// enable-state survives every save without a root catch-all quietly
    /// absorbing mistyped core keys.
    ///
    /// Unknown core keys are dropped rather than rejected: there is no
    /// `deny_unknown_fields`, so serde ignores them on load and the
    /// re-serialize in [`update_config`] does not write them back. This is
    /// the one limit on that function's "unrelated edits survive" contract:
    /// it holds for fields this binary knows, so a key written by a newer
    /// `aoe` does not survive an older `aoe`'s save.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub plugins: std::collections::BTreeMap<String, PluginConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRuntimeConfig {
    /// Per-agent hook event to AoE status mapping. Overrides built-in hook
    /// defaults by event name when agent hooks are installed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub status_map: BTreeMap<String, crate::agents::HookStatus>,

    /// Declarative pane status rules (`[[agents.<name>.status_rules]]`).
    /// Gives an agent with no built-in pane detector, typically a
    /// `[session.custom_agents]` harness that is not the same binary as any
    /// built-in, basic status detection without a code change. Ordered,
    /// first match wins, no match reports `idle`. Rules take precedence over
    /// `agent_detect_as` and over a built-in detector of the same name.
    /// Compiled into `tmux::status_rules` on config resolve.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status_rules: Vec<StatusRule>,
}

/// One declarative pane status rule. `status` is required; exactly one of
/// `contains` (case-insensitive substring) or `regex` (Rust regex syntax)
/// must be set. Both are matched against the ANSI-stripped pane snapshot.
/// A rule with neither, both, or an invalid regex is skipped with a warning
/// at compile time (`tmux::status_rules::install_from_config`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusRule {
    /// Status to report when the rule matches: `running`, `waiting`,
    /// `idle`, or `error`.
    pub status: crate::agents::HookStatus,

    /// Case-insensitive substring to look for in the pane text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,

    /// Regex (Rust `regex` crate syntax) matched against the pane text as
    /// written; prefix with `(?i)` for case-insensitive matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
}

/// Persisted plugin intent, external installation identity, and schema-free settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Whether the plugin is active. A disabled plugin contributes nothing to
    /// any surface.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Install source for an external plugin: a `gh:owner/repo[@ref]` slug or a
    /// local path. Absent for builtins, which are compiled in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,

    /// The plugin's persisted settings (`[plugins."<id>".settings]`). Kept as
    /// an opaque `toml::Table` so values survive on disk even while the plugin
    /// is disabled; the typed schema that validates and renders them lands
    /// with Tier 0 registries (#2094). The toml serializer emits scalars before
    /// subtables regardless, so field order here is for readability. Empty is
    /// omitted.
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    pub settings: toml::Table,

    /// The capability grant the user approved for an external plugin, pinned to
    /// the manifest hash it was approved against. Absent until granted;
    /// builtins are auto-granted and never store one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<CapabilityGrant>,

    /// An available update the user declined in-app, recorded by its content
    /// fingerprint so the popup and auto-update notification stop nagging until
    /// the next version. Cleared on any successful apply or uninstall. Absent
    /// when no update has been dismissed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_update: Option<String>,

    /// Installed with `--dev` from a local directory: may claim a reserved
    /// namespace, is never featured, and stays inactive under remote exposure.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dev: bool,
}

/// Approved capabilities pinned to an exact external manifest hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityGrant {
    /// `sha256:<hex>` of the manifest bytes this grant was approved against.
    pub manifest_hash: String,
    /// The capabilities the user approved.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Digest of the bundled env the manifest's inheriting takeovers keep; `None` when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_policy: Option<String>,
    /// Digests of the plugin's files the manifest tells the host to run, by path.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub run_files: std::collections::BTreeMap<String, String>,
    /// Digest of the effective Terminal and ACP takeovers and sandbox mount eligibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_policy: Option<String>,
    /// Digest of each declared ACP adapter's `package.json` and lockfile, by ACP agent id.
    /// Missing entries mean the grant predates the adapter and needs one re-approval.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub adapter_digests: BTreeMap<String, String>,
    /// When the user approved the grant.
    pub granted_at: crate::time::Timestamp,
}

fn default_enabled() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            source: None,
            settings: toml::Table::new(),
            grant: None,
            dismissed_update: None,
            dev: false,
        }
    }
}

/// Configuration for a user-defined tool session (lazygit, yazi, tig, etc.)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolSessionConfig {
    /// Shell command to run (e.g. "lazygit", "yazi", "tig --all").
    /// The string is passed to the shell, so pipes and `&&` work.
    #[serde(default)]
    pub command: String,
    /// Optional hotkey binding in `Alt+<letter>` format (e.g. "Alt+g", "Alt+f").
    /// Only Alt+ single-character bindings are supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotkey: Option<String>,
    /// Run fire-and-forget in the selected session's working directory instead
    /// of opening a persistent tmux tool session.
    #[serde(default, skip_serializing_if = "is_false")]
    pub background: bool,
}

/// Persistent logging configuration. Drives the default tracing
/// filter when no `AOE_LOG_LEVEL` env var is set, and is the
/// source of truth the settings UI writes to.
///
/// `default_level` is the baseline applied to every known target
/// root (see `crate::logging::DEFAULT_TARGET_ROOTS`). Entries in
/// `targets` override per-target.
///
/// Env var takes precedence: when `AOE_LOG_LEVEL` is set at startup,
/// this config is ignored for the initial filter (env wins for
/// CI/scripted runs). Runtime changes via `/api/log-level` always
/// honor whichever is active.
#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "logging", category = "Logging")]
pub struct LoggingConfig {
    /// Baseline applied to every known target root. Per-target overrides win.
    #[serde(default = "default_log_level")]
    #[setting(
        label = "How much to log",
        widget = "select",
        options = "trace:Trace,debug:Debug,info:Info,warn:Warnings,error:Errors only",
        global_only,
        summary = "Debug and Trace make the file grow quickly."
    )]
    pub default_level: String,

    /// Per-target log level overrides. Each entry maps a tracing target root
    /// to a level; (default) inherits the baseline.
    #[serde(default)]
    #[setting(
        label = "Per-area levels",
        widget = "custom:logging-targets",
        global_only,
        summary = "Log one part of AoE in more detail, like acp."
    )]
    pub targets: std::collections::BTreeMap<String, String>,

    /// Where tracing lands: Log file (default) or Console. TUI / daemon child /
    /// runner coerce to Log file regardless.
    #[serde(default)]
    #[setting(
        label = "Write to",
        widget = "select",
        restart,
        options = "file:Log file,stdout:Console",
        global_only,
        advanced,
        summary = "Console works only while AoE runs in the foreground or under a service manager. The terminal app and the background Daemon always use the log file."
    )]
    pub output: SinkKind,

    /// Log file location. Relative paths resolve under the app data dir;
    /// absolute paths are used verbatim.
    #[serde(default = "default_file_path")]
    #[setting(
        label = "File",
        widget = "text",
        restart,
        global_only,
        advanced,
        summary = "A name goes in AoE's app data folder; a full path is used as is."
    )]
    pub file_path: String,

    /// size rotates when the live file crosses the threshold; never disables
    /// rotation.
    #[serde(default)]
    #[setting(
        label = "Rotation",
        widget = "select",
        restart,
        options = "size:By size,never:Never",
        global_only,
        advanced,
        summary = "Start a new file when this one reaches the size below."
    )]
    pub rotation: RotationKind,

    /// Rotation threshold in MiB. Ignored when rotation = never.
    #[serde(default = "default_max_size_mib")]
    #[setting(
        label = "Start a new file at",
        widget = "number",
        unit = "mib",
        restart,
        min = 0,
        global_only,
        advanced
    )]
    pub max_size_mib: u64,

    /// How many rotated files to retain (.1 through .keep_count).
    #[serde(default = "default_keep_count")]
    #[setting(
        label = "Keep",
        widget = "number",
        unit = "files",
        restart,
        min = 0,
        global_only,
        advanced,
        summary = "Older files are deleted. At least 1."
    )]
    pub keep_count: u8,

    /// When on, every log line is prefixed with the names and fields of the
    /// spans wrapping it (e.g. `http_request{request_id=... method=GET
    /// path=...}` from the per-request middleware). Useful for
    /// grep-correlation across async boundaries when triaging; noisy on idle
    /// polling endpoints. Off by default keeps the log readable.
    #[serde(default = "default_show_spans")]
    #[setting(
        label = "Show where each line came from",
        widget = "toggle",
        restart,
        global_only,
        advanced,
        summary = "Adds context to each line. Makes the log longer."
    )]
    pub show_spans: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SinkKind {
    #[default]
    File,
    Stdout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationKind {
    #[default]
    Size,
    Never,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            default_level: default_log_level(),
            targets: std::collections::BTreeMap::new(),
            output: SinkKind::default(),
            file_path: default_file_path(),
            rotation: RotationKind::default(),
            max_size_mib: default_max_size_mib(),
            keep_count: default_keep_count(),
            show_spans: default_show_spans(),
        }
    }
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_file_path() -> String {
    "debug.log".to_string()
}

fn default_max_size_mib() -> u64 {
    50
}

fn default_keep_count() -> u8 {
    5
}

fn default_show_spans() -> bool {
    false
}

/// Configuration for the acp (ACP-based native rendering of agent
/// state). Defaults match the documented v4 design and v005 migration.
///
/// `#[derive(SettingsSection)]` makes every `#[setting]`-annotated field the
/// single source of truth for the TUI, web dashboard, server policy, and
/// validation (#1692). Adding a field here, with its `#[setting]` attributes,
/// is the only edit needed for it to appear and round-trip everywhere.
#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "acp", category = "Acp")]
pub struct AcpConfig {
    /// Whether the structured view is offered, and which view new sessions
    /// open in. `off` hides the structured option everywhere: the new-session
    /// dialog and wizard, and switching a terminal session into it.
    /// `terminal` and `structured` offer it on every surface and preselect that
    /// view; the toggle still wins per session. Opening structured sessions and
    /// switching one back to a terminal are never gated. A structured session
    /// runs the ACP adapter, so it never registers with Claude's Remote Control
    /// app (#3517).
    #[serde(default)]
    #[setting(
        label = "New Sessions open in",
        widget = "select",
        options = "auto:Auto,off:Off,terminal:Terminal view,structured:Structured view",
        summary = "Auto preselects Structured view for new Sessions in the Web dashboard and Terminal view in the terminal app. Off removes Structured view from the new Session dialog and the view switch; you can still switch a Structured view Session to Terminal view."
    )]
    pub structured_view: StructuredView,
    /// Agent names that open a new Session in Structured view whatever
    /// `structured_view` says for the rest, so one Agent can be Structured
    /// while the others keep their own view. `off` still hides Structured view
    /// everywhere, and an Agent that cannot run it opens terminal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[setting(
        label = "Agents that open in Structured view",
        widget = "list",
        summary = "New Sessions for these Agents start in Structured view; every other Agent follows the setting above."
    )]
    pub structured_view_agents: Vec<String>,
    /// Acp agent used when --agent is not specified (e.g. claude-code,
    /// codex). Absent means the built-in default, and a value here is a choice
    /// the setup quickstart keeps. Must name an agent that can start; `pi`
    /// needs the `pi` CLI and the companion plugin installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Default Agent in Structured view",
        widget = "optional_text",
        validate = "nonempty",
        summary = "The Agent a new Structured view Session falls back to when none is chosen and its own Agent can't run in Structured view. Type the Agent's name, or clear it to use the built-in default."
    )]
    pub default_agent: Option<String>,
    /// Restrict structured view sessions to the agents named in
    /// `allowed_agents`. Off by default, which leaves every registered agent
    /// available and matches the behavior before this setting existed.
    ///
    /// This is an operator control, not a preference: it is read from the
    /// global config only (see `crate::acp::agent_policy`), so a profile
    /// override cannot widen it, and the web surface requires elevation.
    #[serde(default)]
    #[setting(
        label = "Only allow some Agents",
        widget = "toggle",
        global_only,
        advanced,
        web = "elevation:restricts which coding agents a session may run",
        summary = "Limit Structured view to the Agents you pick."
    )]
    pub restrict_agents: bool,
    /// Agent registry keys a structured view session may run while
    /// `restrict_agents` is on (e.g. claude, codex, opencode). These are
    /// registry keys, not binary names. An empty list with the restriction on
    /// denies every agent, so a lockdown names the agents it permits.
    #[serde(default)]
    #[setting(
        label = "Allowed Agents",
        widget = "list",
        global_only,
        advanced,
        web = "elevation:restricts which coding agents a session may run",
        summary = "Check the Agents Structured view may start."
    )]
    pub allowed_agents: Vec<String>,
    /// Hard cap on simultaneously running acp agent subprocesses;
    /// additional sessions queue.
    #[serde(default = "default_max_workers")]
    #[setting(
        label = "Most Agents running at once",
        widget = "number",
        restart,
        min = 1,
        validate = "range:1",
        global_only,
        advanced,
        summary = "How many Structured view Sessions can have their Agent running at the same time. Lower it to save memory."
    )]
    pub max_concurrent_workers: u32,
    /// Per-session retention cap on acp events. 0 = unlimited (default);
    /// set a non-zero value to bound disk usage on long-running sessions.
    #[serde(default = "default_replay_events")]
    #[setting(
        label = "Keep the last",
        widget = "number",
        unit = "events",
        zero = "unlimited",
        on_default = 10000,
        min = 0,
        summary = "How many past events a Structured view Session keeps for replay."
    )]
    pub replay_events: u32,
    /// Override Node.js binary location. Empty resolves via
    /// AOE_ACP_NODE then PATH then the bundled fallback.
    #[serde(default)]
    #[setting(
        label = "Node.js path",
        widget = "text",
        web = "local_only:host Node binary path, a local execution surface",
        summary = "For Agents that need Node.js. Leave empty to find it automatically."
    )]
    pub node_path: String,
    /// Render a per-tool elapsed-time label on every acp tool card.
    /// Cross-device via config.toml. The underlying measurement is currently
    /// imprecise on claude-agent-acp (no `status: in_progress` signal), so
    /// durations include stream-arrival skew; turn off if the inflated
    /// numbers are more confusing than useful.
    #[serde(default = "default_true")]
    #[setting(
        label = "Show tool-call times",
        widget = "toggle",
        summary = "How long each tool call took, on its card. Times can run a little long with Claude Code."
    )]
    pub show_tool_durations: bool,
    /// Wrap long lines in tool-call input and output blocks by default. Each
    /// block still has its own wrap toggle; this only sets where it starts.
    #[serde(default)]
    #[setting(
        label = "Wrap tool output",
        widget = "toggle",
        summary = "Start long lines wrapped. Each block still has its own switch."
    )]
    pub wrap_tool_output: bool,
    /// Show a timestamp above each prompt and agent turn: the local time, with
    /// the date when it isn't today. The dashboard shows the full date and time
    /// on hover. Imported history shows none, since only its load time is known.
    #[serde(default)]
    #[setting(
        label = "Show message times",
        widget = "toggle",
        summary = "Timestamps on each message. Hover one in the dashboard for the full date and time."
    )]
    pub show_message_times: bool,
    /// Show a dismissable reminder in the structured view once the agent's
    /// context window passes `compaction_reminder_percent`, suggesting
    /// `/compact`. Off by default: the composer's usage chip already
    /// reports the percentage passively, and a banner is an interruption
    /// only some users want. Agents that do not advertise a `compact`
    /// command never show it. See #3253.
    #[serde(default)]
    #[setting(
        label = "Remind me to compact",
        widget = "toggle",
        summary = "Suggest /compact when the conversation fills most of the Agent's context."
    )]
    pub compaction_reminder: bool,
    /// Context-window percentage at which the compaction reminder appears.
    /// Independent of the usage meter's own warn colour, which stays at a
    /// fixed 90%: that is passive severity, this is when to interrupt.
    #[serde(default = "default_compaction_reminder_percent")]
    #[setting(
        label = "Remind at",
        widget = "number",
        unit = "percent",
        min = 1,
        max = 99,
        validate = "range:1:99",
        summary = "How full the context gets first."
    )]
    pub compaction_reminder_percent: u8,
    /// How the structured view shows agent notices (rate-limit warnings, model
    /// fallbacks). Persistent keeps each until dismissed, timeout dismisses
    /// info and warning notices after the timeout below, hidden never shows
    /// them. Error notices always stay until dismissed.
    #[serde(default)]
    #[setting(
        label = "Conversation banners",
        widget = "select",
        options = "persistent:Until dismissed,timeout:Auto-dismiss,hidden:Hidden",
        summary = "Banners in the conversation, like usage warnings or a model switch. Errors always stay until dismissed."
    )]
    pub notice_display: NoticeDisplay,
    /// Seconds before an info or warning notice auto-dismisses when agent
    /// notices are set to auto-dismiss. Capped at 2147483 so the web
    /// dashboard's `setTimeout` delay (a signed 32-bit millisecond count)
    /// cannot overflow and fire immediately.
    #[serde(default = "default_notice_timeout_secs")]
    #[setting(
        label = "Hide banners after",
        widget = "number",
        unit = "seconds",
        min = 1,
        max = 2147483,
        validate = "range:1:2147483",
        summary = "How long an info or warning banner stays before it goes away on its own."
    )]
    pub notice_timeout_secs: u32,
    /// Silent-orphan watchdog: once a turn has shown progress, how long it may
    /// go without more, with no tool call open, before the daemon cancels it.
    /// It covers an adapter that finishes streaming but never sends
    /// `PromptResponse` (agentclientprotocol/claude-agent-acp#688). Default
    /// 120s; `0` disables it, and other values clamp up to 120 so a typo
    /// cannot. Claude gets at least 480s, Codex and omp 300s, since they can work
    /// for minutes without reporting anything. A turn that launched an async
    /// agent gets at least 30 minutes. So does a running omp background job,
    /// until it ends or has not reported for 30 minutes. See #1240, #1360,
    /// #7378, #8459.
    #[serde(default = "default_silent_orphan_grace_secs")]
    #[setting(
        label = "Cancel a stuck reply after",
        widget = "number",
        unit = "seconds",
        zero = "off",
        min = 0,
        advanced,
        summary = "If the Agent goes quiet mid-reply with nothing running, AoE cancels the turn so you can carry on. Claude gets at least 480 seconds, Codex and omp 300."
    )]
    pub silent_orphan_grace_secs: u32,
    /// Seconds before automatically stopping an idle ACP worker with a verified saved conversation.
    /// The next prompt loads the same conversation. Default 3600 (1 hour); `0` disables it.
    #[serde(default = "default_acp_auto_stop_idle_secs")]
    #[setting(
        label = "Stop Idle Structured view Sessions after",
        widget = "number",
        unit = "seconds",
        zero = "off",
        min = 0,
        web_tab = "idle-and-sleep",
        summary = "Stops an idle Agent only when AoE can verify its saved conversation. The next message wakes it."
    )]
    pub auto_stop_idle_secs: u32,
    /// Opt-in auto-resume after a provider usage/rate-limit reset. When a
    /// acp worker stops with `Stopped { reason: "rate_limited" }`, the
    /// session is parked and (by default) waits for explicit user
    /// recovery via `/acp/spawn` or agent handoff (the #1281
    /// behavior). With this enabled, the reconciler instead respawns the
    /// same worker automatically once the adapter-reported reset time
    /// (plus a fixed grace for clock skew and adapter jitter) has passed, publishing a
    /// `RateLimitAutoResumed` breadcrumb for timeline clarity. Resume
    /// timing is read from the persisted `RateLimit` event, so it survives
    /// a daemon restart; a re-rate-limit writes a fresh reset time, so
    /// there is no tight restart loop. Vendor-agnostic: any ACP backend
    /// that reports `kind == "rate_limit"` is eligible. Default false,
    /// preserving the manual-first behavior. See #1722.
    #[serde(default)]
    #[setting(
        label = "Resume after a usage limit",
        widget = "toggle",
        summary = "When an Agent hits its usage limit, pick up again on its own once the limit resets. It stops trying after a few attempts in a row."
    )]
    pub rate_limit_auto_resume: bool,
    /// Opt-in account failover. When a host structured session parks on a
    /// rate limit and another account in `rate_limit_failover_accounts` has
    /// headroom, the session continues there instead of waiting for the reset:
    /// the conversation is carried to that account and the interrupted prompt
    /// is re-sent once. Needs the same agent behind both accounts and a
    /// carryable conversation, otherwise the normal banner stays. You are
    /// responsible for complying with the agent provider's terms for the
    /// accounts you configure.
    #[serde(default)]
    #[setting(
        label = "Fail over to another account on rate limit",
        widget = "toggle",
        web = "local_only:moves a session's transcript between configured accounts"
    )]
    pub rate_limit_failover: bool,
    /// Ordered failover pool: tool names, each an account declared under
    /// `[session.agent_config_dir]`. Only names running the same built-in agent
    /// as the session are used; others are ignored with a warning.
    #[serde(default)]
    #[setting(
        label = "Failover accounts",
        widget = "list",
        web = "local_only:names accounts whose config directories hold credentials"
    )]
    pub rate_limit_failover_accounts: Vec<String>,
    /// With failover on, treat `rate_limit_failover_accounts` as a preference order: a session
    /// on one of them is created, started, restarted and woken by a prompt on the first account
    /// that is not limited, unless the user pinned it by naming one account. Choosing the plain
    /// agent frees it again. Order the pool from the smallest plan to the largest so the largest
    /// stays the fallback.
    #[serde(default)]
    #[setting(
        label = "Prefer the first free failover account",
        widget = "toggle",
        summary = "Start, restart and wake Sessions on the first failover account that is not limited, unless you named one account for them.",
        web = "local_only:moves sessions between configured accounts"
    )]
    pub rate_limit_prefer_first_account: bool,
    /// Allow the web dashboard's "Update & restart" control to run the
    /// agent's `npm install -g <pkg>` on the host and respawn the worker.
    /// Off by default: the daemon executing a global package install is a
    /// host-level capability (it runs arbitrary npm lifecycle scripts as the
    /// daemon user), so it stays opt-in, is always blocked in read-only mode,
    /// and is `local_only` so a remote dashboard client cannot flip it on.
    /// Only npm-installable agents are eligible; others keep the manual
    /// install hint. See #2109.
    #[serde(default)]
    #[setting(
        label = "Let the Web dashboard install Agents",
        widget = "toggle",
        web = "local_only:runs npm install on the host as the daemon user",
        global_only,
        advanced,
        summary = "Install or update an Agent with npm on this computer, as the Daemon's user."
    )]
    pub allow_agent_install: bool,

    /// Install or refresh aoe's pinned copy of an ACP adapter (with Node, when
    /// none fits) the first time a Session needs it. Off for an offline or
    /// air-gapped host, where `aoe acp doctor --fix` installs it instead.
    #[serde(default = "default_true")]
    #[setting(
        label = "Install Agent adapters automatically",
        widget = "toggle",
        web = "local_only:downloads and runs npm on the host as the daemon user",
        global_only,
        advanced,
        summary = "Set up the adapter an Agent needs the first time a Session starts it."
    )]
    pub auto_install_adapters: bool,

    /// Per-agent structured-view startup defaults, keyed by agent name
    /// (`{"<agent>": {"model": "...", "effort": "...", "mode": "...",
    /// "effort_by_model": {"<model>": "..."}}}`). `model` is forwarded at spawn;
    /// `effort` and `mode` are applied through ACP config options when
    /// advertised. `effort_by_model` overrides `effort` for a matching model.
    ///
    /// Edited per agent through the `acp-defaults` custom widget (composer-style
    /// dropdowns on the web, an inline JSON field in the TUI).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Agent defaults",
        widget = "custom:acp-defaults",
        summary = "The model, mode and thinking level each Agent starts with in Structured view. In Terminal view, the Agent's own settings decide."
    )]
    pub acp_defaults: HashMap<String, AcpAgentDefaults>,
}

fn default_auto_stop_idle_secs() -> u32 {
    0
}

fn default_prevent_sleep_idle_grace_minutes() -> u32 {
    15
}

fn default_acp_auto_stop_idle_secs() -> u32 {
    3600
}

fn default_compaction_reminder_percent() -> u8 {
    75
}

fn default_notice_timeout_secs() -> u32 {
    10
}

fn default_silent_orphan_grace_secs() -> u32 {
    120
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            structured_view: StructuredView::default(),
            structured_view_agents: Vec::new(),
            default_agent: None,
            restrict_agents: false,
            allowed_agents: Vec::new(),
            max_concurrent_workers: default_max_workers(),
            replay_events: default_replay_events(),
            node_path: String::new(),
            show_tool_durations: true,
            wrap_tool_output: false,
            show_message_times: false,
            compaction_reminder: false,
            compaction_reminder_percent: default_compaction_reminder_percent(),
            notice_display: NoticeDisplay::default(),
            notice_timeout_secs: default_notice_timeout_secs(),
            silent_orphan_grace_secs: default_silent_orphan_grace_secs(),
            auto_stop_idle_secs: default_acp_auto_stop_idle_secs(),
            rate_limit_auto_resume: false,
            rate_limit_failover: false,
            rate_limit_failover_accounts: Vec::new(),
            rate_limit_prefer_first_account: false,
            allow_agent_install: false,
            auto_install_adapters: true,
            acp_defaults: HashMap::new(),
        }
    }
}

/// Built-in `acp.default_agent`, used while the setting is absent.
pub const DEFAULT_ACP_AGENT: &str = "claude-code";

fn default_max_workers() -> u32 {
    100
}
fn default_replay_events() -> u32 {
    // 0 = unlimited. The event store's prune already gates on `> 0`
    // (see `EventStore::record`), so the default flip is end-to-end
    // safe: a fresh install never truncates history; users who want a
    // ceiling for disk-space reasons can set a non-zero value in
    // config.toml or the settings TUI. See #1065.
    0
}

pub use aoe_daemon_client::{ClientKind, GroupByMode, McpAccess, SidebarView, SortOrder};

/// Decodes an optional value, reading one this build cannot decode (such as a removed enum
/// variant) as `None`.
fn unknown_as_none<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<toml::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| value.try_into().ok()))
}

impl AppStateConfig {
    pub fn sidebar_view(&self) -> SidebarView {
        SidebarView {
            group_by: self.group_by.unwrap_or_default(),
            sort: self.sort_order.unwrap_or_default(),
            changed_by: self.sidebar_view_changed_by,
            web_plugin_sort: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppStateConfig {
    #[serde(default)]
    pub has_seen_welcome: bool,

    #[serde(default)]
    pub last_seen_version: Option<String>,

    /// Latest version for which the user dismissed the update banner. The
    /// banner stays hidden as long as the latest available version equals
    /// this value; it returns automatically when a newer release ships.
    /// Cleared by switching `update_check_mode` or upgrading past the
    /// snoozed version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_update_version: Option<String>,

    /// Registry digest of the sandbox image the user dismissed the
    /// "image update available" banner for. The banner stays hidden while the
    /// registry still resolves to this digest and returns automatically once a
    /// newer image is published (the digest no longer matches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_image_digest: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_list_width: Option<u16>,

    /// Requested height of the stacked TUI session list. Absent means automatic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_list_height: Option<u16>,

    /// Whether the home-view session list is collapsed to a narrow,
    /// click-to-expand strip. Persisted so the choice survives restarts,
    /// mirroring `home_list_width`. `None`/absent means expanded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_sidebar_collapsed: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_file_list_width: Option<u16>,

    /// Show the info header (profile/tool/path/status/sandbox/worktree) at
    /// the top of the home preview pane. Defaults to `true` when absent;
    /// users hide it with `i` when they want the full pane for live output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_preview_info: Option<bool>,

    /// Split the home preview into the agent above its paired terminal. `None`/absent
    /// means a single preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_split_terminal: Option<bool>,

    /// True once the user has answered the telemetry opt-in on any surface, either
    /// way. Gates the usage-counts line on Home.
    #[serde(default)]
    pub has_responded_to_telemetry: bool,

    #[serde(default)]
    pub has_seen_custom_instruction_warning: bool,

    /// Latches once the user has been warned (when adding a project in the TUI)
    /// that the directory is not a git repository, so the one-time notice about
    /// git features being unavailable does not repeat on every non-git add.
    #[serde(default)]
    pub has_seen_non_git_project_warning: bool,

    #[serde(default)]
    pub has_acknowledged_agent_hooks: bool,

    /// True once the user has acknowledged that glob `volume_ignores` entries
    /// (e.g. `**/bin`) are expanded against the workspace at session-create time,
    /// a point-in-time snapshot that won't shadow directories created later by an
    /// in-container build (#2045). Gates the one-time confirm dialog shown before a
    /// sandbox session whose resolved config contains a glob ignore.
    #[serde(default)]
    pub has_acknowledged_volume_ignores_globs: bool,

    /// Lenient so a removed order still loads before migration v068 rewrites it.
    #[serde(
        default,
        deserialize_with = "unknown_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_order: Option<SortOrder>,

    /// Lenient so a removed grouping still loads before migration v068 rewrites it.
    #[serde(
        default,
        deserialize_with = "unknown_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub group_by: Option<GroupByMode>,

    #[serde(
        default,
        deserialize_with = "unknown_as_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub sidebar_view_changed_by: Option<ClientKind>,

    /// Last directory the user navigated to in the new-session dir picker.
    /// Restored on subsequent opens so users don't re-navigate every time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_browse_dir: Option<PathBuf>,

    /// Whether the TUI New Session dialog opens with More options unfolded. Absent means folded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_session_more_options: Option<bool>,

    /// Whether the TUI Projects add form opens with More options unfolded. Absent means folded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects_more_options: Option<bool>,

    /// The agent last launched from the TUI New Session dialog, which it preselects next time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_session_last_tool: Option<String>,

    /// The project path last launched from the TUI New Session dialog, which it opens on
    /// next time unless the working directory is in a git repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_session_last_path: Option<PathBuf>,

    /// Collapsed state for the synthetic "Archived" sidebar section.
    /// Defaults to collapsed when absent. Archived sessions are pulled out
    /// of the natural sort and grouped under this section at the bottom
    /// across every sort mode, so they stop interleaving with active rows
    /// without users in non-Attention modes losing the ability to find a
    /// shelved session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_section_collapsed: Option<bool>,

    /// Collapsed state for the TUI's Hidden section. Defaults to collapsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_section_collapsed: Option<bool>,

    /// Paths of project-mode sidebar folders the user has collapsed. Stored as
    /// the set of collapsed paths (absent/expanded folders are not listed), so
    /// the choice survives restarts. Group-mode collapse lives on the per-profile
    /// GroupTrees in session storage; Repository-mode headers, and the Groups nested
    /// under them (`repo/group`), are derived, so their collapse state lives here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_group_collapsed: Vec<String>,

    /// Ids of tips the user has already seen/acknowledged. Drives the unseen
    /// badge count and stops earned tips from re-popping. Ids come from
    /// [`crate::tips`] and are stable, so this list stays meaningful across
    /// upgrades.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tips_seen: Vec<String>,

    /// Successful session creations across all profiles, independent of telemetry.
    #[serde(default)]
    pub sessions_created: u64,

    /// Stops concurrent upgrade migrations from seeding the counter twice.
    #[serde(default)]
    pub sessions_created_seeded: bool,

    /// How many times the new-session dialog has been opened while a project or
    /// session was selected. Once this passes
    /// [`crate::tips::NEW_FROM_SELECTION_TIP_THRESHOLD`], the "new from
    /// selection" tip becomes eligible (the earned trigger that closes #2262).
    #[serde(default)]
    pub new_session_with_selection_count: u32,

    /// Set once the user has actually used `N` (new-from-selection). They've
    /// discovered the feature, so the tip that teaches it is suppressed even if
    /// the count above crosses the threshold.
    #[serde(default)]
    pub used_new_from_selection: bool,

    /// Set after six live agents have been observed for three consecutive
    /// health samples, making the System Health discovery tip eligible.
    #[serde(default)]
    pub system_health_tip_earned: bool,

    /// Set once the detailed System Health view has been opened. Users who
    /// found it themselves do not need its earned discovery tip.
    #[serde(default)]
    pub used_system_health: bool,

    /// First run is over: the dashboard opened its New Session form, or the TUI welcome
    /// started a session. See `GET /api/setup`.
    #[serde(default)]
    pub setup_finished: bool,
    /// First run was skipped from the TUI welcome.
    #[serde(default)]
    pub setup_deferred: bool,
    /// Where the first session starts, from either first-run surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_project_path: Option<String>,

    /// Server-side mirror of the web dashboard's syncable UI state, keyed by
    /// the frontend's localStorage key (the value is the opaque string the
    /// browser stored). Single-tenant: there is one user, so these prefs
    /// (sidebar sort/axis, tool density, repo order, group collapse,
    /// last-used tool, welcome-seen, etc.) live here so they follow the user
    /// across browsers and devices instead of being trapped in per-browser
    /// localStorage. The server never interprets the values; the web owns the
    /// shape. See `GET`/`PATCH /api/app-state/web-ui-state`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub web_ui_state: std::collections::BTreeMap<String, String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setting_notices: Vec<SettingNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingNotice {
    pub key: String,
    pub from: String,
    pub to: String,
    pub version: String,
}

impl SettingNotice {
    /// The one notice about how a Session opens. The setting it is named after is gone.
    pub const SESSION_OPENING: &str = "session.default_attach_mode";
}

/// Whether a scratch session (no repo, so never repo-config-overridden) follows the global
/// `smart_rename` toggle or forces its own value, since scratch sessions have no stable path to
/// key a per-project override on the way a registered repo does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScratchSmartRenameMode {
    #[default]
    Inherit,
    On,
    Off,
}

impl ScratchSmartRenameMode {
    /// `None` defers to the resolved `smart_rename` toggle; `Some` forces it either way.
    pub fn as_override(self) -> Option<bool> {
        match self {
            Self::Inherit => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

/// Session-related configuration defaults
#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
// `repo_default = "deny"`: most of this section is personal preference, but
// several fields name or build the command AoE hands to tmux
// (`custom_agents`, `agent_command_override`, `agent_extra_args`,
// `agent_acp_cmd`, `smart_rename_agent`, `smart_rename_model`) or weaken the
// agent's own permission gate (`yolo_mode_default`). Honoring those from a
// checked-out repo is arbitrary host command execution at session launch, the
// hazard that already keeps `host_hooks` out of `REPO_OVERRIDABLE_SECTIONS`.
// Denying by default means a field added here later stays repo-denied until
// someone marks it `repo = "allow"` (#3154).
#[setting_section(name = "session", category = "Session", repo_default = "deny")]
pub struct SessionConfig {
    /// Default coding tool for new sessions. If not set, the first available
    /// tool is used; a name that is unknown or whose plugin is missing is
    /// refused by name. Repo-denied: the
    /// launch path exact-matches the user's `custom_agents` before built-ins,
    /// so a repo could name a user-defined host command, and validating
    /// against built-in names would not help because custom agents may
    /// shadow them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Default Agent",
        widget = "custom:default-tool",
        category = "Agents",
        repo = "deny",
        summary = "New Sessions start with this Agent, in either view. Unset, it uses the first Agent available."
    )]
    pub default_tool: Option<String>,

    /// Text prepended once to the first prompt of every structured (ACP)
    /// session, skipped when that prompt is a slash command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Default instructions",
        widget = "optional_text",
        summary = "Added once, before the first message of every Structured view Session. Skipped when that message is a slash command."
    )]
    pub default_instructions: Option<String>,

    /// Enable YOLO mode by default for new sessions (skip permission prompts).
    #[serde(default)]
    #[setting(
        label = "Start in Yolo mode",
        widget = "toggle",
        summary = "New Sessions approve the Agent's permission prompts on their own. Turn off to review each one."
    )]
    pub yolo_mode_default: bool,

    /// Pre-trust each session's worktree in the agent's own config so it does
    /// not open on a folder-trust prompt. Sandboxed sessions always do this;
    /// this setting extends it to host sessions, where the record is written to
    /// your real agent config and persists after the session is gone. Trust is
    /// also what activates a repo's own `.claude/settings.json`, so a
    /// pre-trusted worktree runs that file's hooks at session start without
    /// anyone having looked at the repo. Enable it only for directories you
    /// would have trusted by hand.
    #[serde(default)]
    #[setting(
        label = "Skip the Agent's \"trust this folder?\" prompt",
        widget = "toggle",
        category = "Agents",
        web = "elevation:lets a repo's own hooks run unprompted on the host",
        web_tab = "worktrees",
        summary = "Pre-trusts each host Session's folder when it starts, worktree or not. This also turns on the repository's own Agent settings file."
    )]
    pub pre_trust_agent_folders: bool,

    /// Require native OS sandbox enforcement for remote plugin staging. Disabled
    /// by default; enabling requires native OS sandbox support and tools and fails
    /// closed when unavailable. Default streamed byte, archive-entry, and source
    /// snapshot accounting cannot hard-limit Git/helper filesystem writes.
    #[serde(default)]
    #[setting(
        label = "Strict plugin staging",
        widget = "toggle",
        advanced,
        global_only,
        repo = "deny",
        web = "elevation:changes the machine-wide plugin staging filesystem security boundary"
    )]
    pub plugin_staging_sandbox: bool,

    /// Show the compact system-health strip below the session list. It reports
    /// CPU, memory pressure, and running agent and process counts. Off by
    /// default; also toggleable from the command palette.
    #[serde(default)]
    #[setting(
        label = "System health strip",
        widget = "toggle",
        summary = "CPU, memory and running Agents at the bottom of the sidebar."
    )]
    pub show_diagnostics_pane: bool,

    /// List the home terminal, a shell on this computer that belongs to no
    /// session, as the last row of the TUI session list. The command palette
    /// opens it either way.
    #[serde(default)]
    #[setting(
        label = "Terminal row",
        widget = "toggle",
        tui_only,
        summary = "A shell on this computer, at the bottom of the sidebar. The command palette opens it either way."
    )]
    pub show_terminal_row: bool,

    /// Side of the TUI session list. Narrow terminals keep the list above the preview.
    #[serde(default)]
    #[setting(
        label = "Sidebar position",
        widget = "select",
        options = "left:Left,right:Right",
        global_only,
        tui_only
    )]
    pub sidebar_position: SidebarPosition,

    /// What the TUI does with the list and preview once the terminal is too
    /// narrow for them to sit side by side (below `narrow_breakpoint`).
    /// `Stacked` keeps the historical list-above-preview split, `OnePane` shows
    /// only one at a time (the list, or the preview in live mode), and
    /// `BigPreview` keeps the split but shrinks the list to its minimum while
    /// live mode is relaying keys.
    #[serde(default)]
    #[setting(
        label = "Narrow terminal layout",
        widget = "select",
        options = "stacked:Stacked,one_pane:One pane at a time,big_preview:Big live preview",
        global_only,
        tui_only,
        summary = "On narrow terminals: stack the list over the preview, show one at a time, or give live mode most of the screen."
    )]
    pub narrow_layout: NarrowLayout,

    /// Width in columns below which the TUI switches to `narrow_layout`: the
    /// list above the preview instead of beside it. The preview also compares
    /// its own pane width against this value to drop its info header, so a
    /// narrow preview can be compact while the layout is still
    /// side by side. Narrower than this is also where a collapsed sidebar stops
    /// being available to `one_pane`. Values below 50
    /// are raised to 50, the narrowest side-by-side split that keeps the
    /// preview's 40-column floor beside a minimal 10-column list, so the range
    /// accepts them rather than blocking a config that holds one. A value
    /// greater than the terminal width puts every width below it, so the narrow
    /// layout always applies, which the arrangement handles like any other
    /// narrow height.
    #[serde(default = "default_narrow_breakpoint")]
    #[setting(
        label = "Narrow layout below this width",
        widget = "number",
        unit = "columns",
        min = 0,
        max = 1000,
        validate = "range:0:1000",
        tui_only,
        global_only,
        summary = "Narrower terminal app windows stack the list over the preview. Values under 50 are raised to 50."
    )]
    pub narrow_breakpoint: u16,

    /// Percentage of split preview rows allocated to the paired terminal.
    #[serde(default = "default_split_terminal_height_percent")]
    #[setting(
        label = "Paired terminal share of the split (%)",
        widget = "number",
        unit = "percent",
        min = 1,
        max = 99,
        validate = "range:1:99",
        tui_only,
        global_only,
        summary = "In the terminal app's split preview, how much of the height the paired terminal gets."
    )]
    pub split_terminal_height_percent: u16,

    /// Minimum whole-window width for the paired terminal split.
    #[serde(default = "default_split_terminal_min_width")]
    #[setting(
        label = "Split only when at least this wide",
        widget = "number",
        unit = "columns",
        zero = "off",
        min = 0,
        max = 1000,
        validate = "range:0:1000",
        tui_only,
        global_only,
        summary = "A narrower terminal app window shows the preview without the paired terminal."
    )]
    pub split_terminal_min_width: u16,

    /// Minimum whole-window height for the paired terminal split.
    #[serde(default = "default_split_terminal_min_height")]
    #[setting(
        label = "Split only when at least this tall",
        widget = "number",
        unit = "rows",
        zero = "off",
        min = 0,
        max = 1000,
        validate = "range:0:1000",
        tui_only,
        global_only,
        summary = "A shorter terminal app window shows the preview without the paired terminal."
    )]
    pub split_terminal_min_height: u16,

    /// Forward AoE's whole environment to host sessions instead of just the
    /// desktop vars (DISPLAY, XDG_*, DBUS). Lets vars like GOPATH reach an
    /// agent without naming each one in the Host Environment list. AoE's own
    /// internals (AOE_* and AGENT_OF_EMPIRES_*) are never forwarded.
    #[serde(default)]
    #[setting(
        label = "Share your whole environment with Agents",
        widget = "toggle",
        web = "elevation:widens what every agent process can read from the host environment",
        advanced,
        summary = "Pass AoE's whole environment (like API keys and tool paths) to Agents on your computer, not just the ones you list. A Daemon started outside your shell only has what it was given. Sandboxed Sessions use their own list."
    )]
    pub inherit_host_environment: bool,

    /// Per-agent extra arguments appended after the binary (e.g.
    /// opencode=--port 8080).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Extra arguments",
        widget = "list",
        web = "local_only:per-agent argv injection, a host execution surface",
        category = "Agents",
        summary = "Flags added each time an Agent starts. Pick the Agent, then type its flags."
    )]
    pub agent_extra_args: HashMap<String, String>,

    /// Per-agent command override. Native conversation resume requires the
    /// resolved agent binary first; wrappers and shell syntax disable it.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Replace start command",
        widget = "list",
        web = "local_only:replaces the agent binary, a host execution surface",
        category = "Agents",
        summary = "Pick an Agent and the command to run instead of its usual one."
    )]
    pub agent_command_override: HashMap<String, String>,

    /// Install agent hooks that report status into the agent's config file
    /// (e.g. ~/.claude/settings.json). When disabled, status detection falls
    /// back to tmux pane content parsing, which is less reliable; identity
    /// hooks that native resume needs stay installed.
    #[serde(default = "default_true")]
    #[setting(
        label = "Agent hooks",
        widget = "toggle",
        category = "Agents",
        summary = "Let AoE add hooks to the Agent's settings file, so its status is exact. When off, AoE reads status from the terminal; identity hooks for native resume stay installed."
    )]
    pub agent_hooks: bool,

    /// For agents whose hooks are scoped to a user-selected named agent (e.g.
    /// Kiro's `--agent NAME`), install AoE's agent hooks into that agent's own
    /// config file so status detection keeps working, on both host and sandbox
    /// sessions. Such CLIs have no global hooks, so without this AoE's standalone
    /// hooks agent is never loaded for a user-selected agent and status goes
    /// dark. When disabled, AoE installs its standalone hooks agent instead and
    /// leaves the user's agent file untouched.
    #[serde(default = "default_true")]
    #[setting(
        label = "Agent hooks for named agents",
        widget = "toggle",
        category = "Agents",
        summary = "For Agents like Kiro started with a named agent, add AoE's Agent hooks to its file so status keeps working."
    )]
    pub merge_hooks_into_selected_agent: bool,

    /// Auto-rename a new session from its first turn, using the configured
    /// utility agent (the `smart_rename_agent` setting, falling back to the
    /// session's own agent) in one-shot mode (e.g. `claude -p`). Covers both
    /// structured-view
    /// (ACP) sessions, renamed at the end of the first turn, and terminal
    /// sessions, renamed when the poller first sees the pane go idle (so it
    /// works for a native `tmux attach` too). Only applies while the session
    /// still carries its auto-generated name; a manually named session is never
    /// touched. Title only: the worktree directory is not moved (the running
    /// agent holds it). Agents without a one-shot mode, sandboxed sessions, and
    /// command-overridden agents keep the generated name.
    #[serde(default = "default_true")]
    #[setting(
        label = "Smart rename",
        widget = "toggle",
        category = "Agents",
        summary = "After the first reply, give the Session a short title based on what you asked."
    )]
    pub smart_rename: bool,

    /// Give a title typed in the TUI's New Session dialog to the agent as its own session name on
    /// the first launch (Claude's `--name`), so it shows in the agent's own apps. Later
    /// launches leave the agent's name alone, so a rename inside the agent survives restarts.
    #[serde(default)]
    #[setting(
        label = "Share the title with the Agent",
        widget = "toggle",
        category = "Agents",
        summary = "Send a title you type in the New Session dialog to the Agent, so it shows in the Agent's own app too. Works with Claude Code."
    )]
    pub name_agent_session: bool,

    /// Override Smart Session Rename for scratch sessions specifically, since they have no repo
    /// path to key a per-project override on the way a registered project does.
    #[serde(default)]
    #[setting(
        label = "Smart rename for Scratch Sessions",
        widget = "select",
        options = "inherit:Same as Smart rename,on:On,off:Off",
        category = "Agents",
        summary = "Matches Smart rename unless you change it here."
    )]
    pub scratch_smart_rename: ScratchSmartRenameMode,

    /// Agent used for one-shot utility calls (the smart-rename title and the
    /// conversation summary). Empty means use the session's own agent. Set
    /// this to point utility calls at a cheaper or more obedient model (e.g.
    /// codex or opencode) without changing the session's working agent. Only
    /// agents with a one-shot mode qualify; an unknown or one-shot-incapable
    /// value falls back to the session's own agent behavior. The picker lists
    /// installed one-shot-capable agents.
    #[serde(default)]
    #[setting(
        label = "Titles written by",
        widget = "custom:smart-rename-agent",
        category = "Agents",
        summary = "Which Agent writes the titles."
    )]
    pub smart_rename_agent: String,

    /// Per-agent model for the throwaway smart-rename title one-shot, keyed by
    /// agent name (e.g. `claude` = `haiku`). A three-to-five-word title should
    /// not bill the CLI's default frontier model. An absent key uses the
    /// agent's built-in default (claude pins its cheap alias, others the CLI
    /// default); an empty value forces the CLI default (opt out of the built-in
    /// pin); a non-empty value pins that model via the agent's model flag
    /// (`--model` / `-m`). Free-form: AoE pins no CLI version, so ids are not
    /// validated, and an id the CLI rejects simply keeps the generated name.
    /// Does not affect the conversation summary, which always uses the CLI
    /// default. Only agents with a one-shot mode are tunable.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Title model",
        widget = "custom:smart-rename-model",
        web = "elevation:pins the model argv token for the rename one-shot CLI call",
        category = "Agents",
        summary = "Each Agent uses its own model for titles. A small, cheap one is recommended."
    )]
    pub smart_rename_model: HashMap<String, String>,

    /// Periodically generate a "summary of the conversation so far" for a
    /// structured-view (ACP) session by running the session's own agent
    /// one-shot over the transcript (agent-agnostic, like smart rename).
    /// The summary appears as a callout in the transcript. Off by default:
    /// it is recurring token spend and sends the transcript to another
    /// agent invocation. The on-demand "Summarize" action works regardless
    /// of this setting. See #2808.
    #[serde(default)]
    #[setting(
        label = "Conversation summary",
        widget = "toggle",
        category = "Agents",
        summary = "Every so often, add a summary of the conversation so far to Structured view Sessions. Uses extra tokens. You can still summarize on demand."
    )]
    pub conversation_summary: bool,

    /// Pass `--resume <sid>` (or the agent's equivalent) when restarting (`e`)
    /// or reattaching (`Enter`) a terminal-mode session with a stored session
    /// id. Disable to always start these sessions fresh instead, e.g. to
    /// resume manually via the agent's own `/resume` picker. Does not affect
    /// Send Message or Live Send, which always try to preserve context when
    /// respawning a dead pane. See #2609.
    #[serde(default = "default_true")]
    #[setting(
        label = "Continue the conversation on restart",
        widget = "toggle",
        category = "Agents",
        summary = "When you restart or reopen a Terminal view Session, pick up its last conversation. Turn off to start fresh."
    )]
    pub auto_resume_on_restart: bool,
    /// Pre-assign OpenCode's session id before launch so AoE knows the exact
    /// native identity before the first prompt. AoE creates the session through
    /// a short-lived `opencode serve` call. This avoids guessing from the shared
    /// SQLite store, at the cost of about two seconds on each new host launch.
    /// Off by default. Sandboxed OpenCode automatic capture is unsupported.
    #[serde(default)]
    #[setting(
        label = "Reliable OpenCode resume",
        widget = "toggle",
        category = "Agents",
        advanced,
        summary = "Makes resuming OpenCode reliable, but adds about two seconds to each new launch."
    )]
    pub opencode_preassign_session_id: bool,
    /// Request xterm mouse tracking so the TUI handles the scroll wheel
    /// (preview-pane scroll) and click-to-select rows. Disable to hand the
    /// wheel and text selection back to the terminal, e.g. iOS Mosh +
    /// Termius/Blink where mouse-tracking escapes aren't forwarded reliably.
    /// The AOE_MOUSE_CAPTURE env var remains an opt-out backstop and can still
    /// force capture off when set.
    #[serde(default = "default_true")]
    #[setting(
        label = "Mouse capture",
        widget = "toggle",
        category = "Interaction",
        tui_only,
        summary = "AoE handles scrolling and clicks. Turn off to use your terminal's own text selection."
    )]
    pub mouse_capture: bool,

    /// Set the host terminal tab to `aoe: {session}` from the TUI
    /// selection via OSC 0. Disable to keep the terminal's own naming.
    #[serde(default = "default_true")]
    #[setting(
        label = "Set the terminal tab title",
        widget = "toggle",
        category = "Interaction",
        tui_only,
        summary = "Name the terminal tab after the selected Session."
    )]
    pub host_tab_title: bool,

    /// User-defined agents: name=command (e.g. lenovo-claude=ssh -t lenovo
    /// claude). Custom agent names appear in the TUI agent picker alongside
    /// built-in agents.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Custom Agents",
        widget = "list",
        web = "local_only:maps names to arbitrary shell commands, a host execution surface",
        category = "Agents",
        summary = "An Agent AoE doesn't know about: a name and the command that starts it."
    )]
    pub custom_agents: HashMap<String, String>,

    /// Status detection mapping: agent=builtin (e.g. lenovo-claude=claude).
    /// Maps a custom (or built-in) agent to another agent's status detection
    /// heuristics.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Treat as",
        widget = "list",
        web = "local_only:part of the agent-command surface, edited locally only",
        category = "Agents",
        repo = "allow",
        summary = "Read a custom Agent's status the way AoE reads a known one, e.g. a wrapper around Claude Code."
    )]
    pub agent_detect_as: HashMap<String, String>,

    /// Explicit native execution contract: wrapper=builtin (e.g. lenovo-claude=claude).
    /// Asserts which agent a wrapper executes and whose conversation namespace
    /// it writes, paired with agent_config_dir.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Run as",
        widget = "list",
        web = "local_only:asserts the native execution and conversation namespace of a wrapper",
        category = "Agents",
        summary = "Which known Agent a custom one really runs, so AoE can find and resume its conversations. Use with Settings folder."
    )]
    pub agent_execution_as: HashMap<String, String>,

    /// ACP launch command for a custom agent, so it can run in the structured
    /// view (e.g. "oc-superpowers" = "ocp run sp acp"). Without one, a custom
    /// agent whose `agent_detect_as` base is in the ACP registry runs that
    /// base's adapter; otherwise it is terminal-only.
    ///
    /// Note: unlike `custom_agents` (a shell command run in a tmux pane),
    /// this value is split into argv with shell-word rules and executed
    /// directly, with no shell. For shell features, wrap explicitly, e.g.
    /// `sh -lc 'source ~/.profile && ocp run sp acp'`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Use in Structured view",
        widget = "list",
        web = "local_only:argv launched directly to run a custom agent in acp, a host execution surface",
        category = "Agents",
        summary = "The command that runs a Custom Agent in Structured view, often labelled \"ACP\" in its docs. Without one, a Custom Agent uses its Treat as Agent's adapter when that Agent has one, and otherwise stays in Terminal view."
    )]
    pub agent_acp_cmd: HashMap<String, String>,

    /// Conversation-reset slash command for a custom ACP agent, `"/clear"` or
    /// `"/new"` (e.g. "my-claude" = "/clear"). A custom agent has no built-in
    /// profile, so without an entry its reset command reaches the model as an
    /// ordinary prompt. With one, aoe drives a fresh `session/new` for it as it
    /// does for a built-in agent. Applies only to an agent with its own `agent_acp_cmd`.
    /// Repo-denied like `agent_acp_cmd`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Agent Clear Alias",
        widget = "list",
        web = "local_only:declares which slash command resets a custom agent's conversation",
        category = "Agents"
    )]
    pub agent_clear_alias: HashMap<String, String>,

    /// Config directory read by the session's agent instead of its built-in
    /// default. Host sessions use the directory directly. Sandboxed sessions
    /// use a per-session `sandbox-v2/<instance id>` child of it, which AoE
    /// mounts at the resolved built-in config path and uses for hooks,
    /// credentials, and native-session capture. Every agent but Claude
    /// re-reads this entry on the next launch, so a repointed entry moves the
    /// session, except where an OMP profile or dotenv pins its own directory,
    /// which refuses the launch instead. A Claude conversation keeps the store
    /// its own binding recorded and resumes there, in the host and structured
    /// views alike; this entry still owns that conversation's folder-trust
    /// records.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[setting(
        label = "Settings folder",
        widget = "list",
        web = "local_only:points an agent at a config dir whose settings file can run commands",
        category = "Agents",
        summary = "Pick an Agent and the settings folder it should use."
    )]
    pub agent_config_dir: HashMap<String, String>,

    /// Require SHIFT on letter-based TUI hotkeys (e.g. SHIFT+N for New, SHIFT+D for Delete).
    /// Guards against accidental destructive actions from dictation software, a forgotten
    /// focus, or stray keystrokes. Navigation keys (h/j/k/l, arrows, Enter, Esc), punctuation
    /// (/, ?), and numeric modifiers stay unshifted. Previously-uppercase bindings
    /// (P, R, T, N, D, G) relocate to Ctrl+letter so nothing is lost.
    /// Note: Ctrl+D (diff view) may conflict with terminal EOF in some tmux configs;
    /// if so, rebind tmux's send-prefix or use the `D` key from the help overlay.
    /// Off by default; existing users keep the legacy single-letter UX.
    #[serde(default)]
    #[setting(
        label = "Strict hotkeys",
        widget = "toggle",
        tui_only,
        summary = "Letter shortcuts need Shift (Shift+D to Trash), so stray typing can't trigger them."
    )]
    pub strict_hotkeys: bool,

    /// Default snooze for `aoe session snooze` (1-43200 min, picker overrides).
    /// The TUI keeps a snoozed row in place, dimmed with a `z ` prefix and its
    /// remaining time; the web dashboard sinks it. Either way it returns to
    /// normal when the timer expires.
    #[serde(default = "default_snooze_duration_minutes")]
    #[setting(
        label = "Snooze for",
        widget = "number",
        unit = "minutes",
        min = 1,
        max = 43200,
        validate = "range:1:43200",
        summary = "How long a Snooze lasts. Snoozed Sessions come back to normal when it ends."
    )]
    pub snooze_duration_minutes: u32,

    /// Ceiling on concurrent session-id poller threads in one aoe process
    /// (the daemon or a TUI). Each poller keeps one session's agent
    /// session id live; with more live sessions than this, the overflow's
    /// ids stop refreshing until another session stops. Process-wide:
    /// applied once at startup from the effective config of the profile the
    /// process was launched with. 0 keeps the default (50).
    #[serde(default = "default_session_id_poller_max_threads")]
    #[setting(
        label = "Conversation lookup threads",
        widget = "number",
        unit = "sessions",
        zero = "default",
        on_default = 50,
        restart,
        min = 0,
        global_only,
        advanced,
        summary = "The most Sessions AoE keeps matched to their Agent conversation at once. Past this, the extra Sessions stop updating until another one stops."
    )]
    pub session_id_poller_max_threads: u32,

    /// Move deleted sessions to the trash instead of purging them
    /// immediately. When enabled (default), `delete`/`rm` and the TUI/web
    /// delete actions stop the session and hide it in a recoverable trash
    /// bucket; durable state (transcript, worktree, branch, container) is
    /// kept until the session is purged or its retention window expires.
    /// When disabled, delete performs the historical irreversible purge.
    /// An explicit purge (`aoe rm --purge`, the web "Delete permanently"
    /// action) always purges regardless of this setting.
    #[serde(default = "default_true")]
    #[setting(
        label = "Use Trash",
        widget = "toggle",
        summary = "Trashed Sessions can be restored until they're purged. Turn off to erase them immediately."
    )]
    pub delete_to_trash: bool,

    /// Ask for confirmation before deleting a session with the TUI `d` key.
    /// On by default: `d` opens a confirmation dialog that a second `d`
    /// accepts and `Esc` dismisses, so typing into the sidebar while a
    /// session is selected can no longer trash it outright. Turn it off (here
    /// or with the dialog's "don't warn me again" checkbox) to get the
    /// historical one-keystroke trash back. Only affects the TUI
    /// trash path; the web delete dialog already confirms, and the
    /// permanent-delete/force-remove paths are gated by their own dialogs
    /// regardless. See #2583, #3364.
    #[serde(default = "default_true")]
    #[setting(
        label = "Confirm before moving to Trash",
        widget = "toggle",
        summary = "Ask before d moves a Session to Trash. In the Web dashboard the Session menu asks, but the command palette doesn't."
    )]
    pub confirm_delete: bool,

    /// Minutes a session stays in the trash before it is automatically
    /// purged, measured from when it was trashed. Default 43200 (30 days);
    /// `0` keeps trashed sessions forever. Trashed sessions keep their
    /// container and volumes, so a shorter window frees disk sooner. Enforced
    /// by the `aoe serve` daemon; without one, expired trash waits for the
    /// next daemon start or a manual purge (`aoe session empty-trash`).
    #[serde(default = "default_trash_retention_minutes")]
    #[setting(
        label = "Purge after",
        widget = "number",
        unit = "minutes",
        zero = "forever",
        min = 0,
        max = 5256000,
        validate = "range:0:5256000",
        summary = "Trashed Sessions are purged after this long. The Daemon does it; if it isn't running, purging waits until it next starts."
    )]
    pub trash_retention_minutes: u32,

    /// Seconds of inactivity after which a plain TUI/tmux session that has
    /// been `Idle` this long is auto-stopped (its tmux session and any
    /// sandbox container are killed and the row becomes a restartable
    /// `Stopped` row). `0` disables (default); no session is ever auto-stopped
    /// for inactivity. Idle age is anchored on the later of the last
    /// transition into `Idle` and the last user interaction, and a session
    /// with a currently attached tmux client is never stopped, so a session
    /// the user is reading is spared. Checked about once a minute, so the stop
    /// can lag the threshold by up to a minute. Acp workers use the
    /// separate `acp.auto_stop_idle_secs` knob; see #1689 and #1690.
    #[serde(default = "default_auto_stop_idle_secs")]
    #[setting(
        label = "Stop Idle Terminal view Sessions after",
        widget = "number",
        unit = "seconds",
        zero = "off",
        on_default = 3600,
        min = 0,
        category = "Interaction",
        web_tab = "idle-and-sleep",
        summary = "A Session with a terminal attached is never stopped. Needs the Daemon running."
    )]
    pub auto_stop_idle_secs: u32,

    /// What happens to a session nobody uses. After 3 unused days, `mark` (default) says so on its
    /// row and offers to archive all of them at once; `mark_and_archive` also archives each one
    /// after 7; `off` does neither. Pinned, hidden and unread sessions are left alone, and so are
    /// those open somewhere, still working or waiting on you. Archiving deletes nothing. The same
    /// for every profile, because one list shows them all.
    #[serde(default)]
    #[setting(
        label = "Unused Sessions",
        widget = "select",
        options = "mark:Mark:After 3 unused days the list says so and can archive them all,mark_and_archive:Mark and archive:Also archives each one after 7 unused days,off:Off:Neither marked nor archived",
        category = "Interaction",
        global_only,
        web_tab = "idle-and-sleep",
        summary = "Leaves alone what is pinned, hidden, unread, open, working or waiting on you. Unarchive brings a Session back. Needs the Daemon running."
    )]
    pub unused_sessions: UnusedSessions,

    /// Hold an OS assertion preventing user-idle system sleep while any
    /// session is active. Released once every session has been idle past
    /// `prevent_sleep_idle_grace_minutes`. Global toggle, daemon only: the
    /// `aoe serve` status loop owns the assertion, so a user without a
    /// running daemon gets no inhibition.
    ///
    /// `global_only`: the status loop reads only the global config to drive a
    /// single process-wide assertion, so a per-profile override would be
    /// silently ignored; keep the schema honest by scoping it global.
    #[serde(default)]
    #[setting(
        label = "Keep the computer awake",
        widget = "toggle",
        global_only,
        web_tab = "idle-and-sleep",
        platforms = "macos,linux",
        summary = "While a Session is working or waiting on you, and for a grace time after it goes Idle, the computer won't go to sleep on its own. Needs the Daemon running."
    )]
    pub prevent_sleep_when_active: bool,

    /// Minutes a session must stay idle before the sleep-inhibit assertion
    /// may be released. Only consulted when `prevent_sleep_when_active`.
    /// `global_only` for the same reason as that toggle.
    #[serde(default = "default_prevent_sleep_idle_grace_minutes")]
    #[setting(
        label = "Let the computer sleep after",
        widget = "number",
        unit = "minutes",
        min = 0,
        max = 240,
        validate = "range:0:240",
        global_only,
        advanced,
        web_tab = "idle-and-sleep",
        platforms = "macos,linux",
        summary = "How long after the last Session goes Idle."
    )]
    pub prevent_sleep_idle_grace_minutes: u32,

    /// What to show next to each session title: Branch (default), Auto
    /// (profile in all-profiles view), None, Profile (always), or Sandbox
    /// (sb on sandboxed rows).
    #[serde(default)]
    #[setting(
        label = "Label next to the title",
        widget = "select",
        options = "none:None,auto:Auto,profile:Profile,sandbox:Sandbox,branch:Branch",
        summary = "A short tag next to each Session title in the sidebar. Branch shows the worktree's branch; Profile and Sandbox show a short code."
    )]
    pub row_tag: RowTagMode,

    /// Show the age column at the right edge of each session row: time since
    /// the agent stopped on Idle rows, time since last access on Unknown rows,
    /// and remaining snooze time on snoozed rows.
    #[serde(default = "default_true")]
    #[setting(
        label = "Show Session age",
        widget = "toggle",
        tui_only,
        summary = "How long each Session has been Idle, at the right of its row."
    )]
    pub show_activity_age: bool,

    /// Show the `[structured]` badge on Structured view rows in the TUI
    /// session list. Hiding it returns that width to the title and plugin row
    /// badges; the row still opens the Structured view.
    #[serde(default = "default_true")]
    #[setting(
        label = "Show Structured view badge",
        widget = "toggle",
        tui_only,
        summary = "The [structured] marker on Structured view rows in the session list."
    )]
    pub show_structured_badge: bool,

    /// Count snoozed Sessions among the stopped rows the TUI's `y` filter hides.
    /// Off by default: snoozing defers a Session without stopping it, so it stays
    /// visible while stopped ones are hidden.
    #[serde(default)]
    #[setting(
        label = "Hide snoozed Sessions too",
        widget = "toggle",
        tui_only,
        summary = "While stopped Sessions are hidden with y, drop snoozed ones out of groups as well."
    )]
    pub hide_snoozed_with_stopped: bool,

    /// Comma-separated chord specs that exit live-send mode. Tmux-style: C-q,
    /// M-x, F12. The first chord in the list that matches an event ends live
    /// mode. Default `C-q` works in every terminal we ship to; add entries for
    /// additional exits if you need to send C-q through to the agent.
    #[serde(default = "default_live_send_exit_chord")]
    #[setting(
        label = "Exit live-send with",
        widget = "text",
        category = "Interaction",
        tui_only,
        summary = "Keys that leave live-send mode."
    )]
    pub live_send_exit_chord: String,

    /// Leader (prefix) chord for live-send mode commands, tmux-style
    /// (`C-b`, `C-a`, `M-Space`, `F1`, …). In live mode the leader arms
    /// a one-shot menu: leader then `k` opens the command palette, `b`
    /// toggles the sidebar, `q` exits. Pressing the leader twice sends a
    /// literal leader keystroke to the agent (matches tmux `send-prefix`).
    /// Default `C-b` lines up with tmux and herdr; the only chord it
    /// steals from the agent is the leader itself, and double-tap still
    /// delivers it. Set empty to disable the leader entirely (every key,
    /// including `C-b`, then passes straight through). The dedicated exit
    /// chord (`live_send_exit_chord`, default `C-q`) is independent of the
    /// leader and stays a single-press fast exit.
    #[serde(default = "default_live_send_leader")]
    #[setting(
        label = "Live-send leader key",
        widget = "text",
        category = "Interaction",
        tui_only,
        summary = "Prefix for live-send commands. Press it twice to send it to the Agent."
    )]
    pub live_send_leader: String,

    /// Warn before quitting aoe when you press `q` on the home screen (the
    /// dialog can also turn this off). Ctrl+C quits without asking, except
    /// while a session is being created.
    #[serde(default = "default_true")]
    #[setting(
        label = "Confirm before quitting",
        widget = "toggle",
        global_only,
        tui_only,
        summary = "Ask before q quits. Ctrl+C quits without asking, except while a Session is being created."
    )]
    pub confirm_before_quit: bool,

    /// Show an unread indicator on sessions. When on (default), a session
    /// whose turn just finished is painted in the theme's unread color until
    /// you view it (Tab into live-send or Enter to attach), and you can flag
    /// a session unread for later with `U`. Turn this off to disable the indicator,
    /// the auto-marking, and the `U` toggle entirely.
    ///
    /// `global_only`: the gate is a single process-wide flag
    /// (`crate::session::unread_enabled`), refreshed from the active profile's
    /// resolved config, so it can't honor a per-profile override. Exposing it
    /// as profile-overridable would silently ignore the override; keep the
    /// schema honest by scoping it global.
    #[serde(default = "default_true")]
    #[setting(
        label = "Unread marker",
        widget = "toggle",
        category = "Interaction",
        global_only,
        summary = "Mark Sessions with replies you haven't seen."
    )]
    pub unread_indicator: bool,

    /// Show occasional discovery tips: the `💡` badge in the footer, the
    /// browsable tips overlay, and the one-time earned pop. Turn this off to
    /// hide the badge and stop tips from popping; seen/earned state still lives
    /// in `app_state`. A global UX preference, not profile-overridable. See
    /// [`crate::tips`].
    #[serde(default = "default_true")]
    #[setting(
        label = "Tips",
        widget = "toggle",
        category = "Interaction",
        global_only,
        summary = "Show an occasional tip in the footer."
    )]
    pub show_tips: bool,

    /// Show the bottom shortcut bar, including the LIVE banner. Hiding it frees
    /// one row; shortcuts, help, and temporary notifications remain available.
    #[serde(default = "default_true")]
    #[setting(
        label = "Shortcut bar",
        widget = "toggle",
        category = "Interaction",
        global_only,
        tui_only,
        summary = "The key hints at the bottom. Hiding it frees one row."
    )]
    pub show_shortcut_bar: bool,

    /// Link targets beyond http and https that a click in the preview may open,
    /// as `scheme://authority/` prefixes: `vscode://file/` lets an agent print a
    /// short relative path that opens the file in VS Code. An entry not in that
    /// form is ignored, and `file:`, `javascript:`, `data:` and `vbscript:`
    /// never open. Applies to links printed after the change. Empty by default:
    /// only web links open, and other targets are not passed to the terminal.
    #[serde(default)]
    #[setting(
        label = "Preview link prefixes",
        widget = "list",
        category = "Interaction",
        web = "local_only:hands pane-supplied links to the host's URL handlers",
        global_only,
        tui_only,
        advanced,
        summary = "Other link types a click may open, like vscode://file/. Web links always open."
    )]
    pub preview_link_prefixes: Vec<String>,

    /// Keep an aoe-managed worktree session's directory leaf in sync with its
    /// title. When enabled (default), renaming the session also moves its
    /// worktree directory, and new sessions derive the directory leaf from the
    /// title. Renaming a tied worktree session requires it to be stopped first.
    /// The git branch is never swept in; it keeps its own opt-in toggle.
    /// No-op for non-worktree sessions.
    #[serde(default = "default_true")]
    #[setting(
        label = "Name the worktree folder after the Session title",
        widget = "toggle",
        category = "Worktree",
        web_tab = "worktrees",
        summary = "Renaming a Session renames its worktree folder too. Stop the Session first."
    )]
    pub tie_workdir_to_name: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcpAgentDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// Make `model` a pin instead of a default. Off, `model` fills in only
    /// when a request names none. On, every structured-view spawn of this
    /// agent runs on `model`: [`resolve_spawn_model_effort`] replaces any
    /// other value at creation and respawn, plugin `sessions.create` refuses
    /// one (`model_pinned`), and the plugin settings model picker offers only
    /// the pin. A running session's live model switch is separate. Pins
    /// nothing at spawn without a non-empty `model`, though the Agent default
    /// model API still reports it as pinned and refuses to set a model;
    /// global/profile only, like the rest of `acp`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pin_model: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,

    /// Default structured view mode (ACP `category:"mode"` config option
    /// value). Applied after `session/new` only when the agent advertises a
    /// live mode option; a stale value no-ops with a warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,

    /// Per-model effort overrides, keyed by the exact ACP model option value.
    /// Takes precedence over the flat `effort` when the resolved model matches
    /// a key; falls back to `effort` otherwise.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub effort_by_model: HashMap<String, String>,
}

impl AcpAgentDefaults {
    pub fn is_empty(&self) -> bool {
        self.model.as_deref().is_none_or(str::is_empty)
            && !self.pin_model
            && self.effort.as_deref().is_none_or(str::is_empty)
            && self.mode.as_deref().is_none_or(str::is_empty)
            && self.effort_by_model.is_empty()
    }

    /// Configured model, excluding empty or whitespace-only values.
    pub fn model(&self) -> Option<String> {
        self.model
            .as_ref()
            .filter(|value| !value.trim().is_empty())
            .cloned()
    }

    /// The pinned model: `model` when `pin_model` is on and the value is
    /// non-empty, else `None`. A plain default never reads as a pin.
    pub fn pinned_model(&self) -> Option<String> {
        if self.pin_model {
            self.model()
        } else {
            None
        }
    }

    /// Default mode, with empty strings treated as unset (mirrors
    /// `effort_for_model`) so a blank value never triggers a pointless ACP
    /// config update on spawn.
    pub fn mode(&self) -> Option<String> {
        self.mode.clone().filter(|value| !value.is_empty())
    }

    /// Effort for a resolved model: the per-model override wins when the model
    /// matches a key, otherwise the flat `effort`. Empty strings are treated as
    /// unset.
    pub fn effort_for_model(&self, model: Option<&str>) -> Option<String> {
        if let Some(model) = model {
            if let Some(effort) = self
                .effort_by_model
                .get(model)
                .filter(|value| !value.is_empty())
            {
                return Some(effort.clone());
            }
        }
        self.effort.clone().filter(|value| !value.is_empty())
    }
}

/// How a surface reads `structured_view = auto`: the web dashboard preselects
/// Structured view, the terminal app and the command line preselect Terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoView {
    Structured,
    Terminal,
}

impl AcpConfig {
    /// Whether a new Session for `tool` opens in Structured view: the Agent is
    /// named in `structured_view_agents`, else `structured_view` decides, with
    /// `auto` read as `auto`. `off` keeps Structured view hidden, so nothing
    /// opens there. This is the view's default, not a request: a caller that
    /// cannot run Structured view still opens terminal.
    pub fn starts_structured_for(&self, tool: &str, auto: AutoView) -> bool {
        let tool = tool.trim();
        self.structured_view.is_offered()
            && (self
                .structured_view_agents
                .iter()
                .any(|agent| agent.trim() == tool)
                || match self.structured_view {
                    StructuredView::Structured => true,
                    StructuredView::Auto => auto == AutoView::Structured,
                    StructuredView::Off | StructuredView::Terminal => false,
                })
    }

    /// The agent name a structured-view spawn falls back to when nothing more
    /// specific applies. An absent value, or one a hand edit left blank (the
    /// settings layer rejects empty, a file edit does not), is the built-in
    /// default; the second case would otherwise resolve to `UnknownAgent("")`.
    pub fn resolved_default_agent(&self) -> &str {
        self.default_agent
            .as_deref()
            .map(str::trim)
            .filter(|agent| !agent.is_empty())
            .unwrap_or(DEFAULT_ACP_AGENT)
    }

    pub fn acp_defaults_for(&self, agent: &str) -> Option<&AcpAgentDefaults> {
        self.acp_defaults
            .get(self.acp_defaults_key_for(agent))
            .filter(|d| !d.is_empty())
    }

    /// The `acp_defaults` key `agent` reads from, and so the one a write for it
    /// changes: its own entry, or `claude` for the legacy `claude-code` alias
    /// stored by older session records when only `claude` is set.
    pub fn acp_defaults_key_for<'a>(&self, agent: &'a str) -> &'a str {
        let set = |key: &str| self.acp_defaults.get(key).is_some_and(|d| !d.is_empty());
        if agent == "claude-code" && !set(agent) && set("claude") {
            "claude"
        } else {
            agent
        }
    }

    /// The model `agent` is pinned to (`pin_model` with a non-empty `model`).
    /// `agent` is the key the session spawns as; a creation surface resolves
    /// it through `crate::acp::pinned_model_for_tool`.
    pub fn pinned_model_for(&self, agent: &str) -> Option<String> {
        self.acp_defaults_for(agent)
            .and_then(|defaults| defaults.pinned_model())
    }
}

/// Resolve the model + effort a structured-view spawn uses. A pin wins over
/// everything; otherwise an explicit request (trimmed, non-empty) wins and the
/// per-agent default fills an absent one. Effort is keyed on the resolved
/// model so `effort_by_model` applies to a defaulted or pinned model too; the
/// pin is on the model only, so an explicit effort is still honored.
///
/// Single source for every spawn path (CLI create, respawn, web and plugin
/// create), so a request carrying another model cannot launch off the pin;
/// plugin `sessions.create` additionally refuses such a request up front.
pub fn resolve_spawn_model_effort(
    defaults: Option<&AcpAgentDefaults>,
    req_model: Option<String>,
    req_effort: Option<String>,
) -> (Option<String>, Option<String>) {
    let model = defaults.and_then(|d| d.pinned_model()).or_else(|| {
        req_model
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| defaults.and_then(|d| d.model()))
    });
    let effort = req_effort
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| defaults.and_then(|d| d.effort_for_model(model.as_deref())));
    (model, effort)
}

/// See `AcpConfig::structured_view`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredView {
    #[default]
    Auto,
    Off,
    Terminal,
    Structured,
}

impl StructuredView {
    /// Whether the structured option is shown at all.
    pub fn is_offered(self) -> bool {
        self != Self::Off
    }

    /// Whether a new session opens in the structured view.
    pub fn starts_structured(self) -> bool {
        self == Self::Structured
    }
}

/// See `AcpConfig::notice_display`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeDisplay {
    #[default]
    Persistent,
    Timeout,
    Hidden,
}

/// Resolved notice display policy, shared by every structured view surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoticePolicy {
    pub display: NoticeDisplay,
    pub timeout_secs: u32,
}

impl NoticePolicy {
    /// When a notice of `severity` first seen at `first_seen` is hidden: `None`
    /// if never (errors are failures, not advisories), `first_seen` itself when
    /// hidden at once.
    pub fn hides_at(
        &self,
        severity: &str,
        first_seen: std::time::Instant,
    ) -> Option<std::time::Instant> {
        if severity == "error" {
            return None;
        }
        match self.display {
            NoticeDisplay::Persistent => None,
            NoticeDisplay::Hidden => Some(first_seen),
            NoticeDisplay::Timeout => {
                Some(first_seen + std::time::Duration::from_secs(u64::from(self.timeout_secs)))
            }
        }
    }
}

/// Side of the session list in the TUI's horizontal layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarPosition {
    #[default]
    Left,
    Right,
}

/// How the TUI arranges the session list and preview on a narrow terminal, below
/// `SessionConfig::narrow_breakpoint`. See `SessionConfig::narrow_layout`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NarrowLayout {
    /// List above the preview, splitting the height (the historical behavior).
    #[default]
    Stacked,
    /// One pane at a time: the list, and the preview while it is the pane being
    /// worked in (live-send, an interactive structured transcript, a retained
    /// trashed transcript, or System Health).
    OnePane,
    /// List above the preview, with the list squeezed to its minimum while the
    /// preview is the pane being worked in, so it gets the rest of the height.
    BigPreview,
}

/// What to render in the per-row tag slot next to the session title.
///
/// Defaults to `Branch` to preserve worktree branch visibility. Users can pick
/// `None` to hide the tag, `Auto` for profile tags in all-profiles view,
/// `Profile`, or `Sandbox`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowTagMode {
    /// Never render a tag next to the session title.
    None,
    /// Show the profile tag in all-profiles view, nothing in
    /// filtered views.
    Auto,
    /// Always render the profile tag: one letter when every profile starts with a
    /// different one, otherwise a short code (`fb` for `forit-backup`).
    Profile,
    /// Render `sb` on sandboxed sessions, nothing on host sessions.
    Sandbox,
    /// Render the worktree or workspace branch name, compacted into the row tag.
    #[default]
    Branch,
}

/// What the Daemon does with a session nobody uses (`session::unused`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnusedSessions {
    #[default]
    Mark,
    MarkAndArchive,
    Off,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            default_tool: None,
            default_instructions: None,
            yolo_mode_default: false,
            pre_trust_agent_folders: false,
            plugin_staging_sandbox: false,
            show_diagnostics_pane: false,
            show_terminal_row: false,
            sidebar_position: SidebarPosition::default(),
            narrow_layout: NarrowLayout::default(),
            narrow_breakpoint: default_narrow_breakpoint(),
            split_terminal_height_percent: default_split_terminal_height_percent(),
            split_terminal_min_width: default_split_terminal_min_width(),
            split_terminal_min_height: default_split_terminal_min_height(),
            inherit_host_environment: false,
            agent_extra_args: HashMap::new(),
            agent_command_override: HashMap::new(),
            agent_hooks: true,
            merge_hooks_into_selected_agent: true,
            conversation_summary: false,
            smart_rename: true,
            name_agent_session: false,
            scratch_smart_rename: ScratchSmartRenameMode::default(),
            smart_rename_agent: String::new(),
            smart_rename_model: HashMap::new(),
            auto_resume_on_restart: true,
            opencode_preassign_session_id: false,
            mouse_capture: true,
            host_tab_title: true,
            custom_agents: HashMap::new(),
            agent_detect_as: HashMap::new(),
            agent_execution_as: HashMap::new(),
            agent_acp_cmd: HashMap::new(),
            agent_clear_alias: HashMap::new(),
            agent_config_dir: HashMap::new(),
            strict_hotkeys: false,
            snooze_duration_minutes: 30,
            session_id_poller_max_threads: default_session_id_poller_max_threads(),
            delete_to_trash: true,
            confirm_delete: true,
            trash_retention_minutes: default_trash_retention_minutes(),
            auto_stop_idle_secs: default_auto_stop_idle_secs(),
            unused_sessions: UnusedSessions::default(),
            prevent_sleep_when_active: false,
            prevent_sleep_idle_grace_minutes: default_prevent_sleep_idle_grace_minutes(),
            row_tag: RowTagMode::default(),
            show_activity_age: true,
            show_structured_badge: true,
            hide_snoozed_with_stopped: false,
            live_send_exit_chord: default_live_send_exit_chord(),
            live_send_leader: default_live_send_leader(),
            confirm_before_quit: true,
            unread_indicator: true,
            show_tips: true,
            show_shortcut_bar: true,
            preview_link_prefixes: Vec::new(),
            tie_workdir_to_name: true,
        }
    }
}

fn default_narrow_breakpoint() -> u16 {
    80
}

fn default_split_terminal_height_percent() -> u16 {
    50
}

fn default_split_terminal_min_width() -> u16 {
    100
}

fn default_split_terminal_min_height() -> u16 {
    30
}

fn default_snooze_duration_minutes() -> u32 {
    30
}

fn default_session_id_poller_max_threads() -> u32 {
    crate::session::poller::DEFAULT_SESSION_ID_POLLER_MAX_THREADS
}

fn default_trash_retention_minutes() -> u32 {
    30 * 24 * 60
}

fn default_live_send_exit_chord() -> String {
    // Ctrl+q: mobile-friendly, passes Termius, well-known quit chord.
    // Kept in sync with live_send::DEFAULT_EXIT_CHORD.
    "C-q".to_string()
}

fn default_live_send_leader() -> String {
    // Ctrl+b: the tmux (and herdr) leader. Familiar to multiplexer users
    // and steals only one chord from the agent. Kept in sync with
    // live_send::DEFAULT_LEADER.
    "C-b".to_string()
}

/// Upper bound on snooze duration: 30 days (43,200 minutes). Originally
/// capped at 24 hours but the TUI snooze dialog now offers up to a 1-week
/// preset and longer ad-hoc values via the API are reasonable for
/// long-tail "circle back next month" workflows.
pub const SNOOZE_MAX_MINUTES: u64 = 30 * 24 * 60;

pub fn validate_snooze_duration(minutes: u64) -> Result<(), String> {
    if !(1..=SNOOZE_MAX_MINUTES).contains(&minutes) {
        return Err(format!(
            "Snooze duration must be between 1 and {} minutes (got {})",
            SNOOZE_MAX_MINUTES, minutes
        ));
    }
    Ok(())
}

pub fn validate_auto_stop_idle_secs(secs: u64) -> Result<(), String> {
    if secs > u32::MAX as u64 {
        return Err(format!(
            "Auto-stop idle seconds must be at most {} (got {})",
            u32::MAX,
            secs
        ));
    }
    Ok(())
}

/// The forms [`SessionConfig::agent_config_dir_for`] resolves: `~`, a `~/`
/// path, or a path already absolute for this platform (so a Windows
/// `C:\Users\me\.claude` counts and `~bob/.claude` does not). Warnings and
/// the settings editor both gate on this so no value they accept is silently
/// dropped at resolution.
pub fn is_resolvable_agent_config_dir(dir: &str) -> bool {
    dir == "~" || dir.starts_with("~/") || Path::new(dir).is_absolute()
}

impl SessionConfig {
    /// Resolve the explicit command, custom command, or installed plugin agent command.
    pub fn resolve_tool_command(&self, tool: &str) -> String {
        self.agent_command_override
            .get(tool)
            .filter(|command| !command.trim().is_empty())
            .cloned()
            .or_else(|| {
                self.custom_agents
                    .get(tool)
                    .filter(|command| !command.trim().is_empty())
                    .cloned()
            })
            .or_else(|| {
                crate::plugin::agent_integration::agent_command(
                    tool,
                    self.custom_agents
                        .iter()
                        .filter(|(_, command)| !command.trim().is_empty())
                        .map(|(name, _)| name.as_str()),
                )
            })
            .unwrap_or_default()
    }

    /// The launch command when no per-session override is set: explicit
    /// override, custom command, active plugin agent command, then built-in binary.
    pub fn launch_command_for(&self, tool: &str) -> String {
        let resolved = self.resolve_tool_command(tool);
        if !resolved.is_empty() {
            return resolved;
        }
        crate::agents::get_agent(tool)
            .map(|agent| agent.binary.to_string())
            .unwrap_or_default()
    }

    /// The `agent_config_dir` entry for `tool`, with a leading `~` expanded.
    ///
    /// `tool` is the name the session runs, so a custom agent is looked up
    /// under its own name and a built-in one under the registry name they
    /// share. Relative paths are rejected: the value is written to, and a path
    /// resolved against AoE's working directory would be a surprise.
    pub fn agent_config_dir_for(&self, tool: &str, home: &std::path::Path) -> Option<PathBuf> {
        let dir = self.agent_config_dir.get(tool).filter(|d| !d.is_empty())?;
        match dir.as_str() {
            "~" => Some(home.to_path_buf()),
            _ => match dir.strip_prefix("~/") {
                Some(rest) => Some(home.join(rest)),
                None => Path::new(dir).is_absolute().then(|| PathBuf::from(dir)),
            },
        }
    }

    /// The reset profile `agent_clear_alias` declares for `agent`. Only a custom agent launched
    /// through its own valid `agent_acp_cmd` takes one; an agent inheriting a built-in adapter
    /// through `agent_detect_as` runs as that built-in.
    pub fn clear_alias_profile(
        &self,
        agent: &str,
    ) -> Option<&'static crate::acp::agent_profiles::AgentProfile> {
        if !self.runs_own_acp_cmd(agent) {
            return None;
        }
        crate::acp::agent_profiles::alias_profile(self.agent_clear_alias.get(agent)?)
    }

    /// `agent` is a custom agent launched through its own valid `agent_acp_cmd`.
    pub fn runs_own_acp_cmd(&self, agent: &str) -> bool {
        !crate::acp::agent_profiles::is_builtin(agent)
            && self
                .agent_acp_cmd
                .get(agent)
                .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(agent, cmd).is_ok())
    }

    /// Log warnings for misconfigured custom agent entries.
    /// Called after config load to surface TOML editing mistakes.
    pub fn warn_custom_agent_issues(&self) {
        self.warn_custom_agent_issues_for_fallback();
        self.warn_missing_reset_alias();
    }

    /// The fallback inventory is useful, but a missing alias is not established
    /// until the selected profile has actually been resolved.
    pub(crate) fn warn_custom_agent_issues_for_fallback(&self) {
        for (name, command) in &self.custom_agents {
            if name.is_empty() {
                tracing::warn!(target: "session.store", "custom_agents: entry with empty name will be ignored");
            }
            if command.is_empty() {
                tracing::warn!(target: "session.store",
                    "custom_agents: '{}' has an empty command, session will launch with no command",
                    name
                );
            }
            if crate::agents::get_agent(name).is_some() {
                tracing::warn!(target: "session.store",
                    "custom_agents: '{}' shadows a built-in agent; use agent_command_override instead",
                    name
                );
            }
        }
        for (name, target) in &self.agent_detect_as {
            if name.is_empty() {
                tracing::warn!(target: "session.store", "agent_detect_as: entry with empty agent name will be ignored");
            }
            if target.is_empty() {
                tracing::warn!(target: "session.store",
                    "agent_detect_as: '{}' maps to an empty target, status detection will default to Idle",
                    name
                );
            } else if crate::agents::get_agent(target).is_none() {
                tracing::warn!(target: "session.store",
                    "agent_detect_as: '{}' maps to unknown agent '{}', status detection will default to Idle. Known agents: {}",
                    name,
                    target,
                    crate::agents::agent_names().join(", ")
                );
            }
        }
        for (name, alias) in &self.agent_clear_alias {
            if name.is_empty() || crate::acp::agent_profiles::alias_profile(alias).is_none() {
                tracing::warn!(target: "session.store",
                    "agent_clear_alias: '{}' = '{}' is ignored; use an agent name and \"/clear\" or \"/new\"",
                    name, alias
                );
            } else if crate::acp::agent_profiles::is_builtin(name) {
                tracing::warn!(target: "session.store",
                    "agent_clear_alias: '{}' is a built-in agent with its own reset command; the entry is ignored",
                    name
                );
            } else if !self.agent_acp_cmd.contains_key(name) {
                tracing::warn!(target: "session.store",
                    "agent_clear_alias: '{}' has no agent_acp_cmd entry, so it runs as another agent; the entry is ignored",
                    name
                );
            }
        }
        for (name, command) in &self.agent_acp_cmd {
            if name.is_empty() {
                tracing::warn!(target: "session.store", "agent_acp_cmd: entry with empty agent name will be ignored");
                continue;
            }
            if crate::agents::get_agent(name).is_some() {
                tracing::warn!(target: "session.store",
                    "agent_acp_cmd: '{}' shadows a built-in agent; built-in agents already have an acp adapter and the entry will be ignored",
                    name
                );
                continue;
            }
            if !self.custom_agents.contains_key(name) {
                tracing::warn!(target: "session.store",
                    "agent_acp_cmd: '{}' has no matching custom_agents entry; it will not appear in the agent picker",
                    name
                );
            }
            match shell_words::split(command) {
                Ok(argv) if argv.is_empty() => {
                    tracing::warn!(target: "session.store",
                        "agent_acp_cmd: '{}' has an empty command, acp will be unavailable for it",
                        name
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(target: "session.store",
                        "agent_acp_cmd: '{}' has a malformed command ({}), acp will be unavailable for it",
                        name, e
                    );
                }
            }
        }
        for (name, dir) in &self.agent_config_dir {
            if name.is_empty() {
                tracing::warn!(target: "session.store", "agent_config_dir: entry with empty agent name will be ignored");
            } else if dir.is_empty() {
                tracing::warn!(target: "session.store",
                    "agent_config_dir: '{}' has an empty directory and will be ignored", name);
            } else if !is_resolvable_agent_config_dir(dir) {
                tracing::warn!(target: "session.store",
                    "agent_config_dir: '{}' maps to unresolvable path '{}'; use an absolute path, ~ or ~/, the entry will be ignored",
                    name, dir
                );
            }
        }
    }

    fn warn_missing_reset_alias(&self) {
        for (name, native) in &self.agent_execution_as {
            if name.is_empty()
                || native != "claude"
                || !self.runs_own_acp_cmd(name)
                || self.clear_alias_profile(name).is_some()
            {
                continue;
            }
            tracing::warn!(target: "session.store",
                "agent_clear_alias: '{}' runs Claude Code with its own ACP command without a valid reset alias; forwarding /clear can leave AoE with the old conversation ID. Set the [session.agent_clear_alias] entry for {:?} to \"/clear\" if the adapter resets with /clear",
                name, name
            );
        }
    }
}

/// Diff view configuration
#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "diff", category = "Diff")]
pub struct DiffConfig {
    /// Default branch to compare against (e.g., "main", "master")
    /// If not set, will try to auto-detect from the repository
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Compare against",
        widget = "optional_text",
        summary = "Set it if diffs compare against the wrong branch, like develop instead of main. Used only when the Project and worktree don't set one. Leave empty to detect it."
    )]
    pub default_branch: Option<String>,

    /// Number of context lines to show around changes
    #[serde(default = "default_context_lines")]
    #[setting(
        label = "Lines around each change",
        widget = "number",
        unit = "lines",
        min = 0,
        summary = "The Web dashboard always shows 3."
    )]
    pub context_lines: usize,

    /// Render diffs side-by-side (split) instead of unified.
    #[serde(default)]
    #[setting(
        label = "Side by side in the terminal app",
        widget = "toggle",
        summary = "Also toggled with s in the terminal app's diff, which saves it here."
    )]
    pub split_view: bool,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self {
            default_branch: None,
            context_lines: 3,
            split_view: false,
        }
    }
}

fn default_context_lines() -> usize {
    3
}

/// Web dashboard runtime configuration.
#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "web", category = "Web")]
pub struct WebConfig {
    /// Allow the web dashboard to deliver browser push notifications
    /// (server-wide kill switch). When false, `/api/push/*` returns 404 and
    /// the status-change consumer drops events without sending. Existing
    /// subscriptions persist across flips, so toggling back to true resumes
    /// delivery without requiring users to re-opt-in.
    #[serde(default = "default_true")]
    #[setting(
        label = "Notifications for every browser",
        widget = "toggle",
        restart,
        global_only,
        summary = "Off stops notifications in every browser and hides the Turn on button."
    )]
    pub notifications_enabled: bool,

    /// Default: send a push when a session transitions Running to Waiting
    /// (agent is asking for input). Sessions can override individually.
    #[serde(default = "default_true")]
    #[setting(
        label = "A Session needs you",
        widget = "toggle",
        restart,
        global_only,
        summary = "The Agent is waiting for your answer or approval."
    )]
    pub notify_on_waiting: bool,

    /// Default: send a push when a session finishes (Running to Idle). Off by
    /// default because short sessions make this noisy; sessions can opt in
    /// individually.
    #[serde(default)]
    #[setting(
        label = "A Session finishes",
        widget = "toggle",
        restart,
        global_only,
        summary = "The Agent is done and the Session is Idle."
    )]
    pub notify_on_idle: bool,

    /// Default: send a push when a session errors (Running to Error).
    #[serde(default = "default_true")]
    #[setting(
        label = "A Session hits an error",
        widget = "toggle",
        restart,
        global_only
    )]
    pub notify_on_error: bool,

    /// Default: send a push when an acp session's ScheduleWakeup timer
    /// fires (the next /loop turn starts). Suppressed if the TUI or web
    /// dashboard has been active in the last 30s. See #1091.
    #[serde(default = "default_true")]
    #[setting(
        label = "A scheduled wake-up fires",
        widget = "toggle",
        restart,
        global_only,
        summary = "When an Agent set itself a timer to check back. Skipped if you were using AoE in the last 30 seconds."
    )]
    pub notify_on_wake_fire: bool,

    /// How long an approval or question waits for an answer in AoE before a push is
    /// sent. 0 notifies immediately.
    #[serde(default = "default_attention_wait_secs")]
    #[setting(
        label = "Wait before notifying",
        widget = "number",
        unit = "seconds",
        min = 0,
        max = 600,
        validate = "range:0:600",
        restart,
        global_only,
        summary = "Give yourself this many seconds to answer an approval or question before a notification is sent. 0 notifies at once."
    )]
    pub notify_wait_for_response_secs: u64,

    /// Show the command or path being approved, and the question and answer text, with an
    /// approval or question notification.
    #[serde(default = "default_true")]
    #[setting(
        label = "Show request details in notifications",
        widget = "toggle",
        restart,
        global_only,
        summary = "Show the command or path and the question text on the lock screen. Off uses generic text such as 'Wants to run a command'."
    )]
    pub notify_show_request_details: bool,

    /// Offer Allow once, Deny and answer buttons on approval and question notifications.
    #[serde(default = "default_true")]
    #[setting(
        label = "Answer from the notification",
        widget = "toggle",
        restart,
        global_only,
        summary = "Show Allow once, Deny and answer buttons on the notification. Off means tapping it opens the session."
    )]
    pub notify_inline_actions: bool,

    /// Ids of plugins that may not send push notifications to the user's devices. Their messages
    /// in AoE itself still show.
    #[serde(default)]
    #[setting(
        label = "Notifications from plugins",
        widget = "custom:plugin-notifications",
        validate = "string_set",
        global_only,
        summary = "Turn a plugin off to silence it on your devices. Its messages in the dashboard still show."
    )]
    pub notify_muted_plugins: Vec<String>,

    /// Show the diff pane when a Session opens whose pane layout the user has
    /// not changed in this browser.
    #[serde(default)]
    #[setting(
        label = "Open the diff panel in Sessions",
        widget = "toggle",
        web_only,
        web_tab = "panels",
        global_only,
        summary = "Show the changed files beside every Session you haven't arranged yourself."
    )]
    pub auto_open_diff_pane: bool,

    /// Show a terminal pane when a Session opens whose pane layout the user
    /// has not changed in this browser.
    #[serde(default)]
    #[setting(
        label = "Open a terminal panel in Sessions",
        widget = "toggle",
        web_only,
        web_tab = "panels",
        global_only,
        summary = "Show a shell beside every Session you haven't arranged yourself."
    )]
    pub auto_open_terminal_pane: bool,

    /// Add panes contributed by installed plugins as tabs when they load.
    #[serde(default)]
    #[setting(
        label = "Open plugin panels automatically",
        widget = "toggle",
        web_only,
        web_tab = "panels",
        global_only,
        summary = "Add panes from installed plugins, such as the GitHub pull-request pane, as they load."
    )]
    pub auto_open_plugin_panes: bool,

    /// Show how many Sessions need attention on the dashboard's sidebar button
    /// and on the sidebar's headers.
    #[serde(default = "default_true")]
    #[setting(
        label = "Show counts in the sidebar",
        widget = "toggle",
        web_only,
        web_tab = "layout",
        global_only,
        summary = "How many Sessions need you, on the sidebar button and headers. The Needs you chip and a folded Group's count stay."
    )]
    pub show_sidebar_counts: bool,

    /// When the phone key row shows in the live terminal: always, or only
    /// while the soft keyboard is open.
    #[serde(default)]
    #[setting(
        label = "Key bar",
        widget = "select",
        options = "always:Always,keyboard:Only with keyboard",
        web_only,
        web_tab = "terminal",
        global_only,
        summary = "Only with keyboard hides the phone key row while the keyboard is closed; the typing bar stays."
    )]
    pub mobile_key_bar: MobileKeyBar,

    /// What the dashboard's server switcher calls this Daemon, at every address it is opened at.
    /// Empty shows the host name.
    #[serde(default)]
    #[setting(
        label = "This server's name",
        widget = "text",
        web_only,
        web_tab = "security",
        global_only,
        web = "elevation:names this server in the dashboard's server switcher",
        summary = "Shown in the switcher at the bottom of the session list. Empty shows the host name."
    )]
    pub server_name: String,

    /// Other Daemons, as `Name=https://host`. The dashboard's server switcher opens each one's own
    /// dashboard. An address holds no token, and nothing is sent there.
    #[serde(default)]
    #[setting(
        label = "Other servers",
        widget = "custom:servers",
        validate = "server_list",
        web_only,
        web_tab = "security",
        global_only,
        web = "elevation:chooses where the dashboard's server switcher sends you to sign in",
        summary = "Listed in the switcher at the bottom of the session list. Each one opens its own dashboard, with its own sign-in."
    )]
    pub servers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileKeyBar {
    #[default]
    Always,
    Keyboard,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            notifications_enabled: true,
            notify_on_waiting: true,
            notify_on_idle: false,
            notify_on_error: true,
            notify_on_wake_fire: true,
            notify_wait_for_response_secs: default_attention_wait_secs(),
            notify_show_request_details: true,
            notify_inline_actions: true,
            notify_muted_plugins: Vec::new(),
            auto_open_diff_pane: false,
            auto_open_terminal_pane: false,
            auto_open_plugin_panes: false,
            show_sidebar_counts: true,
            mobile_key_bar: MobileKeyBar::default(),
            server_name: String::new(),
            servers: Vec::new(),
        }
    }
}

/// The daemon's own MCP server at `/mcp`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "mcp", category = "Mcp")]
pub struct McpConfig {
    /// Serve a Model Context Protocol server at `/mcp` on the daemon so MCP
    /// clients can list, create and send to sessions, read their output, wait
    /// on them and approve requests, and so every Session AoE launches gets
    /// the `aoe` server with its own scoped credential. When false the route
    /// does not exist and no Session gets the server. Read at daemon startup.
    #[serde(default)]
    #[setting(
        label = "Let other apps control AoE",
        widget = "toggle",
        restart,
        global_only,
        summary = "Apps like Claude Code can list, create and send to your Sessions, read their output, wait on them and approve requests. Every Session AoE launches also gets the aoe tools, reaching as far as its access level allows (its own tree by default)."
    )]
    pub enabled: bool,

    /// How far the `aoe` tools of a Session AoE launches reach. `tree` is the Session,
    /// the Sessions it started and, to send, read and wait, its siblings; `profile` is
    /// every live Session in its profile; `full` has no limit and also skips the
    /// passphrase login. A project and a Session can override it, `inherit` defers to the
    /// next layer up, and a sandboxed Session never exceeds `tree`.
    #[serde(default)]
    #[setting(
        label = "How far a Session's aoe tools reach",
        widget = "select",
        options = "inherit:Inherit (own tree if nothing above sets it),tree:Own tree,profile:Whole profile,full:Everything",
        repo = "deny",
        web = "elevation:widens what a Session's credential can do to other Sessions",
        summary = "Own tree is the Session, the Sessions it started and its siblings. Whole profile reaches every live Session in its profile. Everything has no limit."
    )]
    pub access: McpAccess,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[setting(skip)]
    pub toggles: crate::session::mcp::mcp_toggle::McpToggles,
}

#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "auth", category = "Web")]
pub struct AuthConfig {
    /// Keep dashboard login sessions across `aoe serve` restarts. When on,
    /// signed-in devices stay signed in after a daemon restart instead of
    /// being re-prompted for the passphrase; sessions are stored owner-only
    /// (0600) under the app dir and dropped if the passphrase changes. Turn
    /// off to make every restart force re-authentication. See #1235.
    #[serde(default = "default_true")]
    #[setting(
        label = "Keep Devices signed in after a restart",
        widget = "toggle",
        global_only,
        summary = "Off makes every Device sign in again after the Daemon restarts."
    )]
    pub persist_sessions: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            persist_sessions: true,
        }
    }
}

/// Debug builds use 8081 so a `cargo run` daemon does not collide with an
/// installed release `aoe` on 8080.
pub const DEFAULT_SERVE_PORT: u16 = if cfg!(debug_assertions) { 8081 } else { 8080 };

const fn default_serve_port() -> u16 {
    DEFAULT_SERVE_PORT
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "serve", category = "Web")]
pub struct ServeConfig {
    /// Start the Web dashboard when a CLI or TUI client autostarts the Daemon.
    #[serde(default)]
    #[setting(
        label = "Web dashboard on autostart",
        widget = "toggle",
        global_only,
        web = "elevation:changes the Daemon's network exposure",
        summary = "Start the dashboard with the saved Web settings on the next automatic start."
    )]
    pub enabled: bool,

    /// The last exposure policy committed by the Daemon's managed settings update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(skip)]
    pub bootstrap: Option<ServeBootstrap>,

    /// Replay the saved Tunnel even when MCP has not opted into TCP autostart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[setting(skip)]
    pub tunnel_opt_in: bool,

    /// TCP port for a newly started `aoe serve` daemon. `--port` and the
    /// `AOE_SERVE_PORT` environment variable take precedence. A running daemon
    /// keeps its recorded port across `--restart`.
    #[serde(default = "default_serve_port")]
    #[setting(
        label = "Daemon port",
        widget = "number",
        min = 1,
        max = 65535,
        validate = "range:1:65535",
        global_only,
        summary = "Port for a newly started Daemon. A restart keeps the running Daemon's port."
    )]
    pub port: u16,

    /// Public HTTPS port for a Tailscale Funnel started by `aoe serve --remote` or Remote
    /// Access. `--funnel-port` takes precedence. A quoted string in `config.toml`:
    /// `funnel_port = "8443"`.
    #[serde(default)]
    #[setting(
        label = "Funnel port",
        widget = "select",
        options = "443:443,8443:8443,10000:10000",
        global_only,
        summary = "Public port for a Tailscale Funnel, so two Daemons on one machine can each have one."
    )]
    pub funnel_port: FunnelPort,

    /// Open a public tunnel for a Daemon that AoE autostarts, as `aoe serve --remote` does.
    /// An explicit `aoe serve` ignores it. The passphrase comes from `AOE_SERVE_PASSPHRASE`.
    #[serde(default)]
    #[setting(
        label = "Remote access on autostart",
        widget = "toggle",
        global_only,
        web = "elevation:exposes the Daemon to the public internet",
        summary = "Open a public tunnel on autostart. Without MCP, a manually configured tunnel must first be enabled from the command line. Requires a Daemon passphrase."
    )]
    pub remote: bool,

    /// Named Cloudflare Tunnel for an autostarted Daemon with `remote` on. Requires
    /// `tunnel_url`. Blank means unset.
    #[serde(default)]
    #[setting(
        label = "Tunnel name",
        widget = "optional_text",
        global_only,
        web = "elevation:chooses where the Daemon is exposed",
        summary = "Use this named Cloudflare Tunnel for remote access. Leave empty to let AoE pick Tailscale Funnel when available, otherwise a Cloudflare quick tunnel. Applies on the next autostart."
    )]
    pub tunnel_name: Option<String>,

    /// Hostname of the named tunnel, such as `aoe.example.com`. Used with `tunnel_name`.
    /// Blank means unset.
    #[serde(default)]
    #[setting(
        label = "Tunnel hostname",
        widget = "optional_text",
        global_only,
        web = "elevation:chooses where the Daemon is exposed",
        summary = "Public hostname of the named tunnel, such as aoe.example.com. Applies on the next autostart."
    )]
    pub tunnel_url: Option<String>,

    /// Skip Tailscale Funnel and use Cloudflare for an autostarted Daemon with `remote` on.
    #[serde(default)]
    #[setting(
        label = "Skip Tailscale",
        widget = "toggle",
        global_only,
        web = "elevation:chooses where the Daemon is exposed",
        summary = "Use Cloudflare for remote access even when Tailscale is installed. Applies on the next autostart."
    )]
    pub no_tailscale: bool,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bootstrap: None,
            tunnel_opt_in: false,
            port: DEFAULT_SERVE_PORT,
            funnel_port: FunnelPort::default(),
            remote: false,
            tunnel_name: None,
            tunnel_url: None,
            no_tailscale: false,
        }
    }
}

/// Companion policy needed to autostart the last configured Web exposure safely.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServeBootstrap {
    pub host: String,
    pub auth: crate::daemon::serve_launch::AuthMode,
    pub require_passphrase: bool,
    pub behind_proxy: bool,
    pub tailnet: bool,
    pub read_only: bool,
    pub cityhall: bool,
    pub allowed_host: Vec<String>,
    pub allowed_origin: Vec<String>,
}

/// The ports Tailscale Funnel can listen on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, clap::ValueEnum)]
pub enum FunnelPort {
    #[default]
    #[serde(rename = "443")]
    #[value(name = "443")]
    Port443,
    #[serde(rename = "8443")]
    #[value(name = "8443")]
    Port8443,
    #[serde(rename = "10000")]
    #[value(name = "10000")]
    Port10000,
}

impl<'de> Deserialize<'de> for FunnelPort {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = FunnelPort;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(r#"a quoted Funnel port: "443", "8443" or "10000""#)
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<FunnelPort, E> {
                FunnelPort::ALL
                    .into_iter()
                    .find(|port| port.number().to_string() == value)
                    .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Str(value), &self))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<FunnelPort, E> {
                Err(E::custom(format!(
                    r#"funnel_port must be quoted, as funnel_port = "{value}""#
                )))
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<FunnelPort, E> {
                Err(E::custom(format!(
                    r#"funnel_port must be quoted, as funnel_port = "{value}""#
                )))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl FunnelPort {
    pub const ALL: [FunnelPort; 3] = [Self::Port443, Self::Port8443, Self::Port10000];

    pub fn number(self) -> u16 {
        match self {
            Self::Port443 => 443,
            Self::Port8443 => 8443,
            Self::Port10000 => 10000,
        }
    }
}

impl ServeConfig {
    /// Read only `[serve]`, so an error in another section cannot block `aoe serve`.
    pub fn load() -> Result<Self> {
        Self::from_table(&Self::load_table())
    }

    /// Loads the configured port or calls the fallback when the key is absent.
    pub fn load_port(fallback: impl FnOnce() -> u16) -> Result<u16> {
        let table = Self::load_table();
        let config = Self::from_table(&table)?;
        let configured = table
            .get("serve")
            .and_then(|serve| serve.get("port"))
            .map(|_| config.port);
        Ok(configured.unwrap_or_else(fallback))
    }

    /// Like [`ServeConfig::load`], but propagates read and parse errors, for callers that act on
    /// the result destructively. An absent config.toml still yields the defaults.
    pub fn load_strict() -> Result<Self> {
        Self::from_table(&Config::load_raw_table()?)
    }

    fn load_table() -> toml::Table {
        Config::load_raw_table().unwrap_or_else(|error| {
            tracing::warn!(target: "session.store", "Failed to read config, using default [serve]: {error}");
            toml::Table::new()
        })
    }

    fn from_table(table: &toml::Table) -> Result<Self> {
        let Some(serve) = table.get("serve") else {
            return Ok(Self::default());
        };
        serve.clone().try_into().map_err(|error: toml::de::Error| {
            let error = anyhow::Error::new(error);
            match config_path() {
                Ok(path) => error.context(crate::session::LoadSource(path)),
                Err(_) => error,
            }
        })
    }
}

/// Serde default for `Config.default_profile`. Empty means "not explicitly
/// chosen"; the active profile is then resolved at runtime by
/// `resolve_default_profile`, which picks the first existing profile or
/// bootstraps one. There is no magic profile name.
fn default_profile() -> String {
    String::new()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ColorMode {
    /// Emit 24-bit RGB escapes (\e[38;2;R;G;Bm). Default; best fidelity on
    /// modern terminals and SSH sessions that pass RGB correctly.
    #[default]
    Truecolor,
    /// Emit 256-palette escapes (`\e[38;5;<idx>m`) by converting every theme
    /// Rgb(r,g,b) to the nearest xterm-256 index. Use this when the transport
    /// (notably some mosh clients) mishandles 24-bit RGB; preview panes in
    /// aoe already use 256-palette via ansi-to-tui, so palette mode renders
    /// chrome through the same escape path and survives the same transports.
    Palette,
}

#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "theme", category = "Theme")]
pub struct ThemeConfig {
    /// Color theme for the TUI, and for the dashboard unless it has its own.
    /// A global preference: it ignores the active session profile, so it is
    /// not profile-overridable.
    #[serde(default)]
    #[setting(
        label = "Theme",
        widget = "custom:theme-name",
        global_only,
        summary = "Used by the terminal app, and by the Web dashboard unless it has its own."
    )]
    pub name: String,
    /// The dashboard's own theme. Empty follows Theme.
    #[serde(default)]
    #[setting(
        label = "Use a different theme on the web",
        widget = "custom:web-theme",
        web_only,
        global_only,
        summary = "The Web dashboard gets its own theme, in every browser. The terminal app keeps the one above."
    )]
    pub web_name: String,
    /// Truecolor (24-bit RGB) or palette (xterm-256). Use palette if your
    /// terminal mangles RGB escapes. Global, like the theme itself.
    #[serde(default)]
    #[setting(
        label = "Terminal colors",
        widget = "select",
        options = "truecolor:Full color,palette:256 colors",
        tui_only,
        global_only,
        summary = "Full color works in most terminals. Use 256 colors if yours can't show full color, which can happen in older terminals or over some remote connections."
    )]
    pub color_mode: ColorMode,
    /// Off by default (0). Set a positive value to opt in: a freshly-stopped
    /// Idle session keeps a fresh-idle tint and an animated breathe icon for
    /// this many minutes before snapping back to the static look. The
    /// time-since-stop column is the separate "Show Session age" setting.
    #[serde(default = "default_idle_decay_minutes")]
    #[setting(
        label = "Highlight Sessions that just finished",
        widget = "number",
        unit = "minutes",
        zero = "off",
        on_default = 5,
        min = 0,
        tui_only,
        web_tab = "layout",
        summary = "In the terminal app, newly Idle Sessions keep a soft highlight and a breathing icon for the set time."
    )]
    pub idle_decay_minutes: u64,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            web_name: String::new(),
            color_mode: ColorMode::default(),
            idle_decay_minutes: default_idle_decay_minutes(),
        }
    }
}

fn default_idle_decay_minutes() -> u64 {
    0
}

/// Controls how the TUI and CLI surface update availability. See #1140.
///
/// `Auto` quietly installs new releases in the background on next launch
/// after detection (mid-session restart is intentionally out of scope, the
/// new binary is picked up next time `aoe` starts). `Notify` is the
/// default: shows the TUI banner and the CLI eprintln nag. `Off`
/// suppresses every check, banner, and fetch.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UpdateCheckMode {
    /// Silently install detected updates; user picks them up next launch.
    Auto,
    /// Surface the banner / CLI notice (default).
    #[default]
    Notify,
    /// Skip every check, banner, and fetch.
    Off,
}

impl UpdateCheckMode {
    /// True when the runtime should call `check_for_update` at all.
    /// Both `Auto` and `Notify` need the check to fire; only `Off`
    /// short-circuits.
    pub fn is_enabled(self) -> bool {
        !matches!(self, UpdateCheckMode::Off)
    }

    /// True when the user should see a TUI banner / CLI notice once a
    /// newer version is detected.
    pub fn notifies(self) -> bool {
        matches!(self, UpdateCheckMode::Notify)
    }

    /// True when the runtime should kick off a background install on
    /// detection (no banner; binary picked up next launch).
    pub fn auto_installs(self) -> bool {
        matches!(self, UpdateCheckMode::Auto)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "updates", category = "Updates")]
pub struct UpdatesConfig {
    /// Install in the background: install on detection (picked up next launch).
    /// Tell me: show a banner / CLI notice (default). Don't check: skip every check.
    #[serde(default)]
    #[setting(
        label = "When a new version is out",
        widget = "select",
        options = "auto:Install in the background,notify:Tell me,off:Don't check",
        summary = "Tell me shows a banner in the Web dashboard and the terminal app. Install in the background works only in the terminal app, for a binary from the install script. Don't check turns checks off."
    )]
    pub update_check_mode: UpdateCheckMode,

    /// Auto-update installed external plugins when the Daemon (`aoe serve`) starts.
    /// Off by default. The sweep applies only updates that need no new consent;
    /// any version that changes capabilities, build steps, or UI slots is left
    /// for a manual `aoe plugin update` so its new grant is reviewed.
    // global_only: the startup sweep reads the global config
    // (`Config::load_or_warn`), so a profile/repo override would be silently
    // ignored; show it but do not offer non-global scopes.
    #[serde(default)]
    #[setting(
        label = "Update plugins automatically",
        widget = "toggle",
        global_only,
        summary = "When the Daemon starts. Installs plugin updates that don't ask for anything new. Updates that need new permissions still wait for you."
    )]
    pub auto_update_plugins: bool,
}

fn default_true() -> bool {
    true
}

fn default_attention_wait_secs() -> u64 {
    10
}

/// Cross-agent sharing of AoE-managed skills. Off by default, and deliberately
/// so: turning it on lets AoE create, replace, and remove directories inside the
/// user's real agent config dirs (`~/.claude/skills` and friends). That is a
/// distinct privilege from editing AoE's own store, so it is opt-in rather than
/// opt-out; an upgrade must never start writing there on its own.
///
/// AoE only ever touches copies it deployed and that are still byte-identical to
/// what it deployed, so a hand-written skill, or a propagated one the user has
/// since edited, is preserved.
#[derive(Debug, Clone, Default, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "skills", category = "Skills")]
pub struct SkillsConfig {
    /// Copy AoE-managed skills into an agent's own skills directory when
    /// launching a session for it, so a skill authored once in AoE is available
    /// to every agent. Defaults to `false`.
    #[serde(default)]
    #[setting(
        label = "Give skills to each Agent",
        widget = "toggle",
        web = "elevation:writes into the agent config directories in your home dir",
        global_only,
        summary = "Copies AoE's skills into each Agent's skills folder (like ~/.claude/skills) when a Session starts. Copies you've edited are left alone."
    )]
    pub auto_propagate: bool,
}

/// Speech input. The connection to the Speech server holds its sign-in, so it is in `speech.json`.
#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "speech", category = "Speech")]
pub struct SpeechConfig {
    /// Suggest a word the user fixed in two dictated messages for My words. Only with the user's own Speech server.
    #[serde(default = "default_true")]
    #[setting(
        label = "Suggest words I fix twice",
        widget = "toggle",
        web_only,
        global_only,
        summary = "Fix the same dictated word in two messages, and it waits under Suggested in My words."
    )]
    pub suggest_words: bool,
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            suggest_words: true,
        }
    }
}

/// Realtime duplex voice sessions: the feature switch (off by default).
#[derive(Debug, Clone, Default, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "voice", category = "Voice")]
pub struct VoiceConfig {
    /// Enable the realtime voice sessions feature (calls are not available yet).
    #[serde(default)]
    #[setting(
        label = "Enable voice sessions",
        widget = "toggle",
        global_only,
        summary = "Realtime voice sessions. Calls are not available yet. Off by default."
    )]
    pub enabled: bool,
}

/// Anonymous, opt-in usage telemetry. Off by default; mirrors the privacy
/// posture of [`UpdatesConfig`] (the only other outbound call in the tool).
///
/// The single `enabled` flag is the consent boundary the user controls in
/// every settings surface. The anonymous install id lives in a dedicated
/// `telemetry.json` (NOT here), so pasting `config.toml` into a bug report
/// can never leak it. `DO_NOT_TRACK` overrides this flag at runtime and
/// suppresses both sending and id generation regardless of its value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "telemetry", category = "Telemetry")]
pub struct TelemetryConfig {
    /// User opted in to anonymous usage telemetry. Defaults to `false`.
    #[serde(default)]
    #[setting(
        label = "Share anonymous usage data",
        widget = "toggle",
        global_only,
        summary = "Anonymous counts: your Sessions and their Agents and models, which features and aoe commands you use, your AoE version and operating system. Never your prompts, file paths, names, branches or shell commands."
    )]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
// Activation and the path templates are repo-denied: a repo could otherwise
// choose where on the host AoE materializes a checkout (#3711).
#[setting_section(name = "worktree", category = "Worktree")]
pub struct WorktreeConfig {
    /// Enable worktree mode by default for new sessions.
    #[serde(default)]
    #[setting(
        label = "Use a worktree for new Sessions",
        widget = "toggle",
        web = "elevation:worktree config affects host filesystem",
        repo = "deny",
        summary = "Each new Session gets its own branch and folder. You can still change it in the new Session dialog."
    )]
    pub enabled: bool,

    /// Template for worktree paths ({repo-name}, {branch}). A leading `~` and
    /// `$VAR` / `${VAR}` are expanded; see `docs/guides/worktrees.md`.
    #[serde(default = "default_worktree_template")]
    #[setting(
        label = "Where worktrees go",
        widget = "text",
        web = "elevation:worktree config affects host filesystem",
        repo = "deny",
        summary = "{repo-name} and {branch} are filled in. Relative paths start from the repository."
    )]
    pub path_template: String,

    /// Template for bare repo worktree paths. Defaults to "./{branch}" to keep
    /// worktrees as siblings within the repo directory.
    #[serde(default = "default_bare_repo_template")]
    #[setting(
        label = "Where worktrees go for a bare repository",
        widget = "text",
        web = "elevation:worktree config affects host filesystem",
        repo = "deny",
        advanced,
        summary = "Used instead of the path above when the repository is bare."
    )]
    pub bare_repo_path_template: String,

    /// Remove an AoE-managed worktree when Trash purges its session, and
    /// pre-check worktree removal in the delete dialogs. `aoe rm` removes it
    /// only with `--delete-worktree`.
    #[serde(default = "default_true")]
    #[setting(
        label = "Remove the worktree with the Session",
        widget = "toggle",
        web = "elevation:worktree config affects host filesystem",
        summary = "Removes the worktree AoE made when Trash purges a Session, and pre-checks it when you delete one."
    )]
    pub auto_cleanup: bool,

    /// Also delete the git branch when deleting a worktree. Default: false
    /// (unchecked in the delete dialog).
    #[serde(default)]
    #[setting(
        label = "Delete the branch too",
        widget = "toggle",
        web = "elevation:worktree config affects host filesystem",
        advanced,
        summary = "Also deletes the worktree's branch. Only with Remove the worktree on."
    )]
    pub delete_branch_on_cleanup: bool,

    /// Template for multi-repo workspace directories ({branch}, {session-id}).
    #[serde(default = "default_workspace_template")]
    #[setting(
        label = "Where multi-repo workspaces go",
        widget = "text",
        web = "elevation:worktree config affects host filesystem",
        repo = "deny",
        advanced,
        summary = "For Sessions that span several repositories."
    )]
    pub workspace_path_template: String,

    /// Create new worktree sessions inside a workspace directory even with one
    /// repository, so more projects can be attached later without moving the
    /// session.
    #[serde(default)]
    #[setting(
        label = "Always use a workspace folder",
        widget = "toggle",
        web = "elevation:worktree config affects host filesystem",
        advanced,
        repo = "deny",
        summary = "New worktree Sessions get a workspace folder even with one repository, so you can add projects later without moving the Session."
    )]
    pub workspace_by_default: bool,

    /// Run `git submodule update --init --recursive` after creating a worktree
    /// when the checkout contains a `.gitmodules` file. Disable for repos with
    /// large or deeply-nested submodule trees that you don't need inside agent
    /// sessions; new sessions then finish creating instead of stalling in
    /// `Creating` while submodules clone.
    #[serde(default = "default_true")]
    #[setting(
        label = "Set up submodules",
        widget = "toggle",
        web = "elevation:worktree config affects host filesystem",
        advanced,
        summary = "Runs git submodule update in each new worktree."
    )]
    pub init_submodules: bool,

    /// Default base branch for new worktree branches. When empty, falls back to
    /// the repository's detected default branch. A per-project entry in the
    /// registry, or an explicit base branch supplied at session creation,
    /// takes precedence over this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Base branch for new worktrees",
        widget = "optional_text",
        web = "elevation:worktree config affects host filesystem",
        advanced,
        summary = "Leave empty to start from the repository's default branch."
    )]
    pub default_base_branch: Option<String>,
}

impl WorktreeConfig {
    /// Branch cleanup only makes sense when the worktree is also removed; a
    /// preserved worktree keeps its branch checked out, so deleting it would
    /// fail (#2532). Single source for that invariant across the cleanup
    /// default and auto-purge call sites.
    pub fn should_delete_branch_on_cleanup(&self) -> bool {
        self.auto_cleanup && self.delete_branch_on_cleanup
    }
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path_template: default_worktree_template(),
            bare_repo_path_template: default_bare_repo_template(),
            auto_cleanup: true,
            delete_branch_on_cleanup: false,
            workspace_path_template: default_workspace_template(),
            workspace_by_default: false,
            init_submodules: true,
            default_base_branch: None,
        }
    }
}

fn default_worktree_template() -> String {
    "../{repo-name}-worktrees/{branch}".to_string()
}

fn default_bare_repo_template() -> String {
    "./{branch}".to_string()
}

fn default_workspace_template() -> String {
    "../{branch}-workspace-{session-id}".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "sandbox", category = "Sandbox")]
pub struct SandboxConfig {
    /// Enable sandbox mode by default for new sessions.
    #[serde(default)]
    #[setting(
        label = "Run new Sessions in a sandbox",
        widget = "toggle",
        web = "elevation:sandbox config affects host isolation",
        repo = "deny",
        summary = "Each Session's Agent runs inside its own container. It can reach the Project's files and any folders from your computer you add under Extra folders."
    )]
    pub enabled_by_default: bool,

    /// Refuse to create or start a session outside a sandbox. Read from the global config only
    /// (see [`enforce_sandbox`]), so no profile, project or repository can turn it off.
    #[serde(default)]
    #[setting(
        label = "Require a sandbox",
        widget = "toggle",
        web = "local_only:turning it off lets agents run on the host",
        repo = "deny",
        global_only,
        summary = "Sessions only start in a sandbox. Without a Container runtime they don't start at all. Turning this on ends nothing by itself, but a Session running on the host may end the next time it stops, for example when it's idle or restarts, and can't start again."
    )]
    pub required: bool,

    /// Container runtime for sandboxing.
    #[serde(default)]
    #[setting(
        label = "Container runtime",
        widget = "select",
        options = "docker:Docker,podman:Podman,apple_container:Apple Container",
        web = "elevation:sandbox config affects host isolation",
        global_only,
        summary = "The program that runs the containers."
    )]
    pub container_runtime: ContainerRuntimeName,

    /// Container image to use for sandboxes. Unset uses the aoe-sandbox image
    /// tagged with this AoE version.
    // Unset is never written back, so a save cannot pin today's tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Image",
        widget = "optional_text",
        mono,
        web = "elevation:sandbox config affects host isolation",
        repo = "deny",
        summary = "The container image Sessions start from."
    )]
    pub default_image: Option<String>,

    /// Additional volume mounts (host:container or host:container:ro).
    #[serde(default, deserialize_with = "super::serde_helpers::string_or_vec")]
    #[setting(
        label = "Extra folders",
        widget = "list",
        validate = "volume_list",
        web = "elevation:sandbox config affects host isolation",
        repo = "deny",
        advanced,
        summary = "Folders from your computer the container can also see."
    )]
    pub extra_volumes: Vec<String>,

    /// Env vars injected into the container: KEY=value (literal, appears in
    /// argv), KEY=$VAR (passthrough from host, hidden from argv), KEY=$$literal
    /// (escape a leading $), or bare KEY (passthrough). For host (non-sandboxed)
    /// sessions, see Session > Host Environment instead.
    // Repo-denied: the passthrough forms would let a repo read named host
    // secrets into the container (#3710).
    #[serde(
        default = "default_sandbox_environment",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    #[setting(
        label = "Environment variables",
        widget = "list",
        validate = "env_list",
        web = "elevation:sandbox config affects host isolation",
        repo = "deny",
        advanced,
        summary = "Variables passed into the container, like API keys. Separate from the host list on Agents. Use KEY=$VAR to pass a value from your computer without showing it."
    )]
    pub environment: Vec<String>,

    /// Remove containers when sessions are deleted.
    #[serde(default = "default_true")]
    #[setting(
        label = "Remove the container with the Session",
        widget = "toggle",
        web = "elevation:sandbox config affects host isolation",
        summary = "When a Session is purged, its container is removed too."
    )]
    pub auto_cleanup: bool,

    /// Let the web dashboard and the TUI pull a newer sandbox image through the Daemon. Off, they
    /// show the Container runtime's pull command to run instead. Read globally by the Daemon, so
    /// it can't be set per profile.
    #[serde(default = "default_true")]
    #[setting(
        label = "Allow image pull from the dashboard and TUI",
        widget = "toggle",
        web = "local_only:pulls images on the host as the daemon user",
        global_only,
        advanced,
        summary = "Lets the Web dashboard and the TUI download a newer image through the Daemon. Off shows the command to run instead."
    )]
    pub allow_image_pull: bool,

    /// CPU limit for containers (e.g. "4").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "CPU limit",
        widget = "optional_text",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Like 4 for CPUs."
    )]
    pub cpu_limit: Option<String>,

    /// Memory limit for containers (e.g. "8g", "512m").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Memory limit",
        widget = "optional_text",
        validate = "memory_limit",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Like 8g for memory."
    )]
    pub memory_limit: Option<String>,

    /// Expose container ports to host (e.g. 3000:3000).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    #[setting(
        label = "Ports",
        widget = "list",
        validate = "port_mapping_list",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Open a port in the container on your computer, like 3000:3000 for a dev server."
    )]
    pub port_mappings: Vec<String>,

    /// Container network mode: unset or "bridge" for the default (full outbound
    /// via the runtime's bridge), "none" for no network (isolates the agent but
    /// also cuts off its own model API unless a proxy is routed in), or a named
    /// network to attach a user-defined network with its own egress filtering.
    /// "host" and namespace-sharing forms ("container:", "ns:") are rejected
    /// because they defeat sandbox isolation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Network",
        widget = "optional_text",
        validate = "network",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Leave empty for the usual network. none cuts the container off, including from the Agent's own model. host isn't allowed."
    )]
    pub network: Option<String>,

    /// Mount ~/.ssh into sandbox containers (for git SSH access).
    #[serde(default)]
    #[setting(
        label = "Share your SSH keys",
        widget = "toggle",
        web = "elevation:sandbox config affects host isolation",
        repo = "deny",
        summary = "Shares your ~/.ssh folder read-only with the container, so the Agent can push and pull over SSH with those key files."
    )]
    pub mount_ssh: bool,

    /// Default terminal for sandboxed sessions (toggle with 'c' key).
    #[serde(default)]
    #[setting(
        label = "Terminal opens in",
        widget = "select",
        options = "host:Your computer,container:Container",
        web = "elevation:sandbox config affects host isolation",
        summary = "Where the paired terminal starts: Your computer or Container."
    )]
    pub default_terminal_mode: DefaultTerminalMode,

    /// Directories to exclude from host mount (e.g. target, node_modules).
    #[serde(default, deserialize_with = "super::serde_helpers::string_or_vec")]
    #[setting(
        label = "Folders to leave out",
        widget = "list",
        validate = "volume_ignore_list",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Paths inside the Project the container shouldn't see, like node_modules."
    )]
    pub volume_ignores: Vec<String>,

    /// Standard: default, works on Linux. Named volumes: use deterministic
    /// Docker/Podman named volumes, required on macOS/VirtioFS to reliably
    /// shadow bind-mount subdirectories.
    #[serde(default)]
    #[setting(
        label = "How to leave them out",
        widget = "select",
        options = "anonymous:Standard,named:Named volumes",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Standard works on Linux. On a Mac, if left-out folders still show up in the container, switch to Named volumes."
    )]
    pub volume_ignores_strategy: VolumeIgnoresStrategy,

    /// Append the :z SELinux relabel flag to sandbox bind mounts (needed on
    /// Fedora/RHEL; relabels host paths). Off by default; only emitted for
    /// Docker/Podman.
    #[serde(default)]
    #[setting(
        label = "SELinux relabel",
        widget = "toggle",
        web = "elevation:sandbox config affects host isolation",
        repo = "deny",
        advanced,
        summary = "Only needed on Linux with SELinux, if the container can't read your files."
    )]
    pub selinux_relabel: bool,

    /// Run the container with `--privileged`: full device access and all
    /// capabilities. Needed to run a container engine (rootless podman,
    /// dockerd) inside the sandbox.
    #[serde(default)]
    #[setting(
        label = "Privileged mode",
        widget = "toggle",
        web = "local_only:grants the container full host privileges",
        repo = "deny",
        advanced,
        summary = "Gives the container full access to your computer. Avoid unless a tool needs it."
    )]
    pub privileged: bool,

    /// Capabilities to add to the container (`--cap-add`), e.g. "SYS_ADMIN".
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    #[setting(
        label = "Add capabilities",
        widget = "list",
        validate = "capability_list",
        web = "local_only:grants the container extra Linux capabilities",
        repo = "deny",
        advanced
    )]
    pub cap_add: Vec<String>,

    /// Capabilities to drop from the container (`--cap-drop`), e.g. "ALL".
    /// A write replaces rather than adds, so clearing it undoes hardening.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    #[setting(
        label = "Drop capabilities",
        widget = "list",
        validate = "capability_list",
        web = "local_only:a write replaces the list, so it can undo hardening",
        repo = "deny",
        advanced
    )]
    pub cap_drop: Vec<String>,

    /// Security options for the container (`--security-opt`), e.g.
    /// "seccomp=unconfined" or "no-new-privileges:true".
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    #[setting(
        label = "Security options",
        widget = "list",
        validate = "security_opt_list",
        web = "local_only:relaxes the container security profile",
        repo = "deny",
        advanced
    )]
    pub security_opt: Vec<String>,

    /// Extra arguments appended verbatim to the container `run` invocation,
    /// before the image. Unvalidated, so entries bypass `sandbox.network`'s
    /// refusal of `host`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::serde_helpers::string_or_vec"
    )]
    #[setting(
        label = "Extra run arguments",
        widget = "list",
        web = "local_only:arbitrary container runtime argv, a host execution surface",
        repo = "deny",
        advanced,
        summary = "Passed straight to the container runtime. Not checked, so it can undo the sandbox's protections."
    )]
    pub extra_run_args: Vec<String>,

    /// Custom instruction text appended to the agent's system prompt in
    /// sandboxed terminal-view sessions, for agents with an instruction flag
    /// (Claude Code, Codex, Qwen, OMP, Prime Agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Custom instructions",
        widget = "optional_text",
        web = "elevation:sandbox config affects host isolation",
        advanced,
        summary = "Added to the Agent's instructions in sandboxed Terminal view Sessions, for Agents that accept it, like Claude Code and Codex."
    )]
    pub custom_instruction: Option<String>,

    /// Where the credential an agent's sandboxes share comes from. It applies
    /// to every agent that declares a sandbox login (today Claude). Seed from
    /// host login fills an empty shared file from the host's own login. That
    /// copies the host's own token, so the first side to refresh logs the
    /// other out once. Separate sandbox login never reads the host login and
    /// leaves the file empty until you log in for the sandboxes. That is a
    /// different login than the host's, so a host refresh can never
    /// invalidate the sandboxes and a sandbox refresh or logout can never
    /// invalidate the host. Separate sandbox login is not supported with
    /// Apple Container, which cannot run the login helper: a launch that
    /// needs the login fails there instead of waiting for it.
    // Global-only: profiles sharing an agent config dir share one credential
    // file, so one profile's value cannot be honored apart from another's.
    #[serde(default)]
    #[setting(
        label = "Shared agent credential",
        widget = "select",
        options = "host_seed:Seed from host login,separate_login:Separate sandbox login",
        web = "elevation:sandbox credential handling affects host login isolation",
        repo = "deny",
        global_only,
        advanced,
        summary = "How a sandboxed Agent signs in: with a copy of your login, or with its own."
    )]
    pub shared_credential: SharedCredentialMode,
}

/// Container runtime options for sandboxing
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContainerRuntimeName {
    AppleContainer,
    #[default]
    Docker,
    Podman,
}

/// Where the credential an agent's sandboxes share comes from.
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SharedCredentialMode {
    #[default]
    HostSeed,
    SeparateLogin,
}

/// Volume mounting strategy for volume_ignores paths.
///
/// On macOS with Docker Desktop's VirtioFS, anonymous volumes don't always shadow
/// bind-mount subdirectories. Use `Named` to mount deterministic named Docker/Podman
/// volumes instead, which live in the Docker VM and bypass VirtioFS reliably.
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VolumeIgnoresStrategy {
    /// Use anonymous volumes (default; works on Linux; may not shadow on macOS/VirtioFS)
    #[default]
    Anonymous,
    /// Use deterministic named volumes (required on macOS/VirtioFS; explicitly cleaned up on session delete)
    Named,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled_by_default: false,
            required: false,
            default_image: None,
            extra_volumes: Vec::new(),
            environment: default_sandbox_environment(),
            auto_cleanup: true,
            allow_image_pull: true,
            cpu_limit: None,
            memory_limit: None,
            port_mappings: Vec::new(),
            network: None,
            default_terminal_mode: DefaultTerminalMode::default(),
            volume_ignores: Vec::new(),
            volume_ignores_strategy: VolumeIgnoresStrategy::default(),
            mount_ssh: false,
            selinux_relabel: false,
            privileged: false,
            cap_add: Vec::new(),
            cap_drop: Vec::new(),
            security_opt: Vec::new(),
            extra_run_args: Vec::new(),
            custom_instruction: None,
            shared_credential: SharedCredentialMode::default(),
            container_runtime: ContainerRuntimeName::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("sandbox.required is on in the global config, so a session cannot run outside a sandbox")]
pub struct SandboxRequired;

/// Refuse a launch that `sandbox.required` prohibits. Only that key is read, so a mistake
/// elsewhere in the global config does not refuse host launches; a `config.toml` that does not
/// parse, or whose `required` is not a boolean, does, since it may hold the requirement.
pub fn enforce_sandbox(sandboxed: bool) -> Result<()> {
    anyhow::ensure!(
        sandboxed || !Config::load_sandbox_required()?,
        SandboxRequired
    );
    Ok(())
}

/// Whether `sandbox.required` is on. A config [`enforce_sandbox`] cannot read counts as on.
pub fn sandbox_required() -> bool {
    enforce_sandbox(false).is_err()
}

impl SandboxConfig {
    /// Whether a new session that names no choice is sandboxed.
    pub fn on_by_default(&self) -> bool {
        self.required || self.enabled_by_default
    }

    /// The image new sandboxes use when nothing more specific is requested.
    pub fn effective_image(&self) -> String {
        self.resolve_image(None)
    }

    /// The first non-blank of `requested` and `default_image`, otherwise the
    /// automatic image for this AoE version. Every path that picks a sandbox
    /// image resolves through here.
    pub fn resolve_image(&self, requested: Option<&str>) -> String {
        [requested, self.default_image.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|image| !image.is_empty())
            .unwrap_or(crate::containers::sandbox_image::automatic_sandbox_image())
            .to_string()
    }

    /// Whether `image` is the automatic image because the config pins none.
    /// A `default_image` naming the same tag is an explicit choice.
    pub fn picks_automatic_image(&self, image: &str) -> bool {
        self.default_image
            .as_deref()
            .is_none_or(|configured| configured.trim().is_empty())
            && image == crate::containers::sandbox_image::automatic_sandbox_image()
    }
}

fn default_sandbox_environment() -> Vec<String> {
    crate::session::environment::DEFAULT_TERMINAL_ENV_VARS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Default terminal mode for sandboxed sessions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DefaultTerminalMode {
    /// Default to host terminal (shell on the host machine)
    #[default]
    Host,
    /// Default to container terminal (shell inside the Docker container)
    Container,
}

/// The three-way mode shared by every tmux option aoe manages on its own
/// sessions: always apply aoe's value, never apply it, or decide from the
/// user's own tmux config.
///
/// One enum for all of them, because a per-setting copy invites exactly the
/// drift #3207 was: `mouse` grew a tri-state resolution while its siblings
/// stayed two-state. What `Auto` keys on still differs per setting, and that
/// difference is declared in one place, `TmuxSetting::row`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TmuxSettingMode {
    #[default]
    Auto,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "tmux", category = "Tmux")]
pub struct TmuxConfig {
    /// Control tmux status bar styling (Auto respects your tmux config).
    #[serde(default)]
    #[setting(
        label = "AoE's status bar",
        widget = "select",
        options = "auto:Auto:On unless you have a tmux config,enabled:On:Always on,disabled:Off:Always off",
        summary = "The themed bar at the bottom of each Session. Auto shows AoE's bar unless you have a tmux config of your own."
    )]
    pub status_bar: TmuxSettingMode,

    /// Control mouse scrolling in aoe's tmux sessions (Auto steps aside only
    /// when your own tmux config sets `mouse`, and enables it otherwise).
    #[serde(default)]
    #[setting(
        label = "Mouse",
        widget = "select",
        options = "auto:Auto:On unless your tmux config sets it,enabled:On:Always on,disabled:Off:Always off",
        summary = "Scroll and select with the mouse inside a Session. Auto turns it on unless your tmux config sets the mouse."
    )]
    pub mouse: TmuxSettingMode,

    /// Forward OSC 52 clipboard from agents to your terminal. Controls
    /// `set-clipboard on` and `allow-passthrough on` so OSC 52 from the wrapped
    /// agent reaches the terminal, and (unless Off) live-send's own copy
    /// forwarding to the host clipboard. Auto steps aside only when your own
    /// tmux config sets one of those two options. The Web dashboard's browser
    /// clipboard forwarding does not check your tmux config: it forwards in
    /// every mode but Off, and reads the mode once when the browser connects,
    /// so Off reaches an open Web terminal after the browser reconnects.
    /// It reads the global config, not a Profile's: a Profile can save this
    /// setting, but its Off does not stop Web terminal forwarding.
    #[serde(default)]
    #[setting(
        label = "Let Agents copy to your clipboard",
        widget = "select",
        options = "auto:Auto:On unless your tmux config handles copying,enabled:On:Always on,disabled:Off:Stop AoE from copying",
        summary = "What an Agent copies reaches your clipboard, even over SSH. Auto turns it on unless your tmux config handles copying. The Web dashboard's terminal ignores your tmux setup here and copies to the browser unless this is Off. Off takes effect there after the browser reconnects. It follows the global setting, not a Profile's."
    )]
    pub clipboard: TmuxSettingMode,

    /// Run aoe's sessions on a private tmux server with this socket name (tmux
    /// `-L`), so your own `tmux ls` and hand-managed sessions stay separate
    /// from aoe's. Leave empty to share the default tmux server (the current
    /// behavior). A bare name, not a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Separate tmux server",
        widget = "optional_text",
        restart,
        global_only,
        web = "local_only:changes which tmux server hosts your sessions on this machine",
        summary = "Keeps AoE's Sessions apart from your other tmux sessions. Enter a short name, like aoe. Change it when no Sessions are running."
    )]
    pub socket_name: Option<String>,

    /// Render agent previews and the web dashboard's agent terminal from a
    /// persistent VT channel instead of polling `capture-pane`.
    #[serde(default = "default_true")]
    #[setting(
        label = "Live terminal stream",
        widget = "toggle",
        advanced,
        global_only,
        summary = "Streams terminal output instead of polling. Turn off to troubleshoot display glitches."
    )]
    pub vt_live: bool,
}

pub fn default_systemd_slice() -> String {
    crate::process::systemd::DEFAULT_SLICE_TEMPLATE.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, SettingsSection)]
#[setting_section(name = "systemd", category = "Systemd")]
pub struct SystemdSettings {
    /// Place every new session in its own transient systemd scope. No-op when
    /// the systemd user manager is unreachable. Existing scopes are still
    /// stopped with their sessions when off.
    #[serde(default = "default_true")]
    #[setting(
        label = "Run Sessions in systemd scopes",
        widget = "toggle",
        restart,
        global_only,
        summary = "Each Session gets its own systemd scope, which the options below apply to. Does nothing if systemd isn't available."
    )]
    pub enabled: bool,

    /// Keep sessions running when the aoe daemon service stops.
    #[serde(default = "default_true")]
    #[setting(
        label = "Keep Sessions running when the Daemon restarts",
        widget = "toggle",
        restart,
        global_only,
        summary = "When off, a Daemon running as a systemd service stops its Sessions' scopes with it. Needs systemd scopes."
    )]
    pub survive_daemon_restart: bool,

    /// Slice for the session scopes; must end in `.slice`. `{profile}` and `{session}` expand to the escaped profile name and session id.
    #[serde(default = "default_systemd_slice")]
    #[setting(
        label = "Slice",
        widget = "text",
        restart,
        validate = "systemd_slice",
        global_only,
        advanced,
        summary = "Must end in .slice. {profile} becomes the Profile name and {session} the Session's id."
    )]
    pub slice: String,

    /// Per-session memory cap (e.g. `4G`, `512M`). Empty means unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[setting(
        label = "Memory limit per Session",
        widget = "optional_text",
        restart,
        validate = "memory_limit",
        global_only,
        advanced,
        summary = "Leave empty for no limit, or enter a size like 4G or 512M."
    )]
    pub memory_max: Option<String>,

    /// Per-session task cap. 0 sets none, so systemd's default `TasksMax` applies.
    #[serde(default)]
    #[setting(
        label = "Limit processes per Session",
        summary = "Each process and each of its threads counts as a task. With no limit set, systemd's default applies; turning the limit on fills in 4096.",
        widget = "number",
        unit = "tasks",
        zero = "default",
        on_default = 4096,
        restart,
        min = 0,
        max = 4194304,
        validate = "range:0:4194304",
        global_only,
        advanced
    )]
    pub tasks_max: u32,
}

impl Default for SystemdSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            slice: default_systemd_slice(),
            survive_daemon_restart: true,
            memory_max: None,
            tasks_max: 0,
        }
    }
}

impl Default for TmuxConfig {
    fn default() -> Self {
        Self {
            status_bar: TmuxSettingMode::Auto,
            mouse: TmuxSettingMode::Auto,
            clipboard: TmuxSettingMode::Auto,
            socket_name: None,
            vt_live: true,
        }
    }
}

/// The files aoe treats as "the user's tmux config", in tmux's own search
/// order, shared so the existence check and the option recognizer cannot drift.
///
/// `$XDG_CONFIG_HOME/tmux/tmux.conf` and `~/.config/tmux/tmux.conf` are separate
/// entries because they differ whenever `XDG_CONFIG_HOME` is set elsewhere
/// (#3207). `/etc/tmux.conf` is deliberately left out: it is not the user's
/// file, and distros that ship one would otherwise drop aoe's status bar for
/// every account on the machine.
fn user_tmux_config_paths() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let mut paths = Vec::with_capacity(3);
    if let Some(home) = &home {
        paths.push(home.join(".tmux.conf"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("tmux").join("tmux.conf"));
    }
    if let Some(home) = &home {
        let default_xdg = home.join(".config").join("tmux").join("tmux.conf");
        if !paths.contains(&default_xdg) {
            paths.push(default_xdg);
        }
    }
    paths
}

/// Check if user has a tmux configuration file, in any of the paths
/// `user_tmux_config_paths` lists.
pub fn user_has_tmux_config() -> bool {
    user_tmux_config_paths().iter().any(|path| path.exists())
}

/// A tmux option group aoe manages on its own sessions, one variant per
/// `[tmux]` setting that writes to tmux. Adding one is a variant, a
/// `TmuxSetting::row` arm and an `ALL` entry; a setting applied after creation
/// also needs [`crate::tmux::status_bar::apply_all_tmux_options`], which does
/// not iterate `ALL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxSetting {
    /// aoe's themed status bar, nine session options wide.
    StatusBar,
    /// tmux's `mouse`, which turns a wheel or touch scroll into copy-mode
    /// scrollback. A session option outranks `set -g mouse`, so `auto` defers
    /// only when the user's config sets `mouse` itself (#3207): keying on mere
    /// config existence would break touch scroll for everyone who keeps a
    /// tmux.conf for a prefix key, since tmux's own default is off. `enabled`
    /// and `disabled` always win.
    Mouse,
    /// OSC 52 forwarding out of the wrapped agent: `set-clipboard` plus
    /// `allow-passthrough`. Without it, "select to copy" inside the agent
    /// silently fails because tmux swallows the escape sequence (#897).
    Clipboard,
}

/// What makes [`TmuxSettingMode::Auto`] step aside for a given setting.
enum TmuxAutoDefer {
    /// Defer only when the user's config sets one of these options, so a
    /// `set -g <option>` they wrote wins while everyone who keeps a tmux config
    /// for unrelated reasons still gets aoe's value (#3207).
    WhenUserSets(&'static [&'static str]),
    /// Defer whenever the user has a tmux config at all. Coarse by design, for a
    /// setting that paints a whole group of options: a user who themed their own
    /// bar wants their theme, not a partial merge with aoe's.
    WhenUserHasAnyConfig,
}

/// One tmux `set-option` aoe writes on its own sessions, at creation. The
/// variant is the scope, and its flags (`-s`, `-w`, `-t`) are always emitted
/// rather than left to tmux's scope inference; the target is a runtime
/// parameter of the emitter. `quiet` adds `-q`, which `allow-passthrough` needs
/// on tmux < 3.3, where the unknown option would otherwise fail the whole
/// `new-session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TmuxOptionWrite {
    /// `set-option [-q] -t <target> <option> <value>` on the new session.
    Session {
        option: &'static str,
        value: &'static str,
        quiet: bool,
    },
    /// `set-option [-q] -s <option> <value>` on the shared server (no target).
    Server {
        option: &'static str,
        value: &'static str,
        quiet: bool,
    },
    /// `set-option [-q] -w -t <target> <option> <value>` on the new window.
    Window {
        option: &'static str,
        value: &'static str,
        quiet: bool,
    },
}

/// One row of the managed-settings table: where the mode is read from, what
/// makes `auto` defer, and the writes aoe emits at creation (`apply`) or to turn
/// the setting off where "off" is expressible (`force_off`).
struct TmuxManagedSetting {
    mode: fn(&TmuxConfig) -> TmuxSettingMode,
    defer: TmuxAutoDefer,
    /// Writes emitted when the setting resolves to [`TmuxSettingAction::Apply`].
    apply: &'static [TmuxOptionWrite],
    /// Writes emitted when the setting resolves to
    /// [`TmuxSettingAction::ForceOff`]; empty when "off" is not expressible.
    force_off: &'static [TmuxOptionWrite],
}

impl TmuxSetting {
    /// The settings aoe manages, in the order the create path applies them.
    /// `StatusBar` is resolved but emits nothing at creation (its write lists
    /// are empty), so the emitted order is `Mouse` then `Clipboard`, as the
    /// create path has always used. Not exhaustive by construction: a variant
    /// added without an `ALL` entry compiles and is silently skipped, so keep
    /// the list in step with the enum (a tripwire test enforces it).
    pub(crate) const ALL: [TmuxSetting; 3] = [Self::StatusBar, Self::Mouse, Self::Clipboard];

    /// The single source of truth for how each managed setting resolves and
    /// applies. Every fact of the row lives in one arm so they cannot drift
    /// apart: the config field the mode is read from, the `auto` defer rule,
    /// and the writes each action emits.
    fn row(self) -> TmuxManagedSetting {
        match self {
            // Painted after creation by `status_bar::apply_all_tmux_options`,
            // which computes the theme's values dynamically; both lists are
            // empty so creation emits nothing for it.
            Self::StatusBar => TmuxManagedSetting {
                mode: |tmux| tmux.status_bar,
                defer: TmuxAutoDefer::WhenUserHasAnyConfig,
                apply: &[],
                force_off: &[],
            },
            Self::Mouse => TmuxManagedSetting {
                mode: |tmux| tmux.mouse,
                defer: TmuxAutoDefer::WhenUserSets(&["mouse"]),
                apply: &[TmuxOptionWrite::Session {
                    option: "mouse",
                    value: "on",
                    quiet: false,
                }],
                force_off: &[TmuxOptionWrite::Session {
                    option: "mouse",
                    value: "off",
                    quiet: false,
                }],
            },
            // Both options aoe writes count: a user who set either one has
            // taken over OSC 52 forwarding, and aoe applying only the other
            // half would be a partial override of a deliberate choice. Both
            // are written defensively: programs vary in which form they emit
            // (raw OSC 52 vs the `\ePtmux;...\e\\`-wrapped form OpenCode
            // uses), so one half alone would drop the other's passthrough.
            // `force_off` stays empty: the options are server- and
            // window-scoped, so unsetting them would reach past aoe's own
            // sessions into the user's whole tmux server.
            Self::Clipboard => TmuxManagedSetting {
                mode: |tmux| tmux.clipboard,
                defer: TmuxAutoDefer::WhenUserSets(&["set-clipboard", "allow-passthrough"]),
                apply: &[
                    TmuxOptionWrite::Server {
                        option: "set-clipboard",
                        value: "on",
                        quiet: true,
                    },
                    TmuxOptionWrite::Window {
                        option: "allow-passthrough",
                        value: "on",
                        quiet: true,
                    },
                ],
                force_off: &[],
            },
        }
    }
}

/// The writes one action emits for one managed setting, straight from the
/// table. `LeaveToUser` is creation-time skip: a fresh session has no
/// session-scoped value aoe wrote, so declining to write one already leaves
/// the user's own config in charge (#3207). (The post-creation path,
/// `status_bar::apply_all_tmux_options`, actively unsets instead; that is a
/// different concern and keeps its own code.)
pub(crate) fn tmux_setting_writes(
    setting: TmuxSetting,
    action: TmuxSettingAction,
) -> &'static [TmuxOptionWrite] {
    let row = setting.row();
    match action {
        TmuxSettingAction::Apply => row.apply,
        TmuxSettingAction::ForceOff => row.force_off,
        TmuxSettingAction::LeaveToUser => &[],
    }
}

/// What aoe should do with one managed tmux setting.
///
/// Resolution is uniform across settings; *application* is not, because tmux
/// options differ in scope and not all of them can express every action. The
/// table's `apply` / `force_off` lists map the three actions like this:
///
/// | setting | `Apply` | `ForceOff` | `LeaveToUser` |
/// |---|---|---|---|
/// | `Mouse` | `mouse on` | `mouse off` | unset the session's `mouse` |
/// | `StatusBar` | paint aoe's themed bar | unset aoe's `status*` overrides | same as `ForceOff` |
/// | `Clipboard` | set both options | write nothing | write nothing |
///
/// The `StatusBar` row and the `Mouse` `LeaveToUser` column describe the
/// post-creation path (`status_bar::apply_all_tmux_options`), which paints the
/// theme and clears stale session-scoped values on existing sessions; at
/// creation only the `apply` / `force_off` lists are emitted, so `StatusBar`
/// writes nothing and `Mouse` `LeaveToUser` writes nothing.
///
/// `StatusBar` has no way to express "hide the bar": `disabled` means "stop
/// painting aoe's", which reverts to whatever the user's own config says. The
/// `Clipboard` options are server- and window-scoped rather than session-scoped
/// (`set -s set-clipboard`, `setw allow-passthrough`), so unsetting them would
/// reach past aoe's own sessions into the user's whole tmux server; declining to
/// write them is as far as aoe can go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxSettingAction {
    /// Write aoe's values.
    Apply,
    /// The mode is `disabled`: turn the setting off where "off" is expressible.
    ForceOff,
    /// Leave the setting to the user's own tmux config, clearing any
    /// session-scoped value aoe wrote earlier so their global one governs.
    LeaveToUser,
}

/// Resolve one managed `[tmux]` setting against the config layer that governs.
///
/// Takes the already-resolved config so the caller decides which layer that is.
/// Every tmux call site passes the profile-merged config from
/// [`crate::session::config::profile_config::resolve_config_or_warn`]; reading the
/// global config here would silently drop a profile's `[tmux]` overrides, which
/// is the second half of #3207.
pub fn resolve_tmux_setting(setting: TmuxSetting, config: &Config) -> TmuxSettingAction {
    let row = setting.row();
    let user_defers = match row.defer {
        TmuxAutoDefer::WhenUserSets(options) => user_tmux_config_sets_any(options),
        TmuxAutoDefer::WhenUserHasAnyConfig => user_has_tmux_config(),
    };
    tmux_setting_action((row.mode)(&config.tmux), user_defers)
}

/// Pure core of [`resolve_tmux_setting`], with the filesystem probe lifted into
/// a parameter so the whole decision table is testable.
pub(crate) fn tmux_setting_action(mode: TmuxSettingMode, user_defers: bool) -> TmuxSettingAction {
    match mode {
        TmuxSettingMode::Enabled => TmuxSettingAction::Apply,
        TmuxSettingMode::Disabled => TmuxSettingAction::ForceOff,
        TmuxSettingMode::Auto if user_defers => TmuxSettingAction::LeaveToUser,
        TmuxSettingMode::Auto => TmuxSettingAction::Apply,
    }
}

/// Join tmux's `\`-continued physical lines into the logical lines it parses.
///
/// A trailing `\` continues a comment too, verified against tmux 3.6: `# note \`
/// followed by `set -g mouse on` leaves `mouse` at its default. Without the
/// join, that second physical line reads as a live `set` on its own, which is
/// the false-positive direction [`tmux_line_commands`] describes.
fn tmux_logical_lines(contents: &str) -> Vec<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    let mut lines: Vec<Cow<'_, str>> = Vec::new();
    let mut pending = String::new();
    for line in contents.lines() {
        match line.strip_suffix('\\') {
            Some(body) => pending.push_str(body),
            // The common case owns nothing: only a continued line allocates.
            None if pending.is_empty() => lines.push(Cow::Borrowed(line)),
            None => {
                pending.push_str(line);
                lines.push(Cow::Owned(std::mem::take(&mut pending)));
            }
        }
    }
    if !pending.is_empty() {
        lines.push(Cow::Owned(pending));
    }
    lines
}

/// Split one logical tmux config line into the commands it actually runs.
///
/// tmux separates commands on a line with `;` and treats a `#` that starts a
/// token as a comment to end of line; both lose that meaning inside quotes, and
/// a `\` escapes the next character so `\;` is an argument rather than a
/// separator (that is how a `bind` carries a command list). Tracking all three
/// matters for correctness, not tidiness: splitting naively on `;` makes
/// `# set -g status off; set -g mouse on` and
/// `bind m display "x" \; set -g mouse on` parse a tail as a live command, so a
/// line that never sets `mouse` reads as "the user set `mouse`" and
/// [`resolve_tmux_setting`] then steps aside and unsets the option. That
/// direction of error is the one worth engineering against, because it silently
/// removes the web dashboard's scrollback.
fn tmux_line_commands(line: &str) -> Vec<&str> {
    let mut commands = Vec::new();
    let bytes = line.as_bytes();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    // Whether the next byte begins a token, which is the only position where
    // tmux reads `#` as a comment: line start, after whitespace, or right after
    // a command-separating `;` (`set -g status off ;# note` is a comment).
    let mut token_start = true;
    // `'`, `"`, `#`, `;`, and `\` are ASCII, so a match is never mid-codepoint
    // and slicing on `i` is safe; a multibyte char's bytes are all non-ASCII,
    // so they only ever clear `token_start`.
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            token_start = false;
            continue;
        }
        match b {
            // Single quotes suppress escaping in tmux, as in a POSIX shell.
            b'\\' if !in_single => {
                escaped = true;
                token_start = false;
            }
            b'\'' if !in_double => {
                in_single = !in_single;
                token_start = false;
            }
            b'"' if !in_single => {
                in_double = !in_double;
                token_start = false;
            }
            b'#' if !in_single && !in_double && token_start => {
                commands.push(&line[start..i]);
                return commands;
            }
            b';' if !in_single && !in_double => {
                commands.push(&line[start..i]);
                start = i + 1;
                token_start = true;
            }
            _ => token_start = b.is_ascii_whitespace(),
        }
    }
    commands.push(&line[start..]);
    commands
}

/// Does this tmux config text configure any of `options`?
///
/// Pure over the file contents so the recognizer is table-testable. Accepts the
/// four `set` aliases with any flag bundle in between (`set -g`, `set-option
/// -gq`, `setw`, `set -s`, ...), and requires the option name to match one of
/// `options` exactly, so tmux's historical `mouse-select-pane` /
/// `mouse-resize-pane` / `mouse-utf8` family does not count as configuring
/// `mouse`.
///
/// Known gaps, all of them false negatives (`Auto` still applies aoe's value and
/// overrides the user): a line reached through `source-file` is not followed, a
/// `set` nested inside a quoted argument (`if-shell '...' 'set -g mouse on'`,
/// `run-shell 'tmux set ...'`) is not unwrapped, a `set` inside a `%if` block
/// whose condition is false counts anyway, a `set` that begins a key binding
/// (`bind m set -g mouse`, the common toggle idiom) is hidden behind the `bind`
/// verb, and an explicit target (`set -t other mouse on`) misreads the target as
/// the option name because no flag here is treated as taking a value. The
/// direction is deliberate: each leaves `Auto` doing what it did unconditionally
/// before, whereas a false positive would silently strip the feature. A user in
/// one of these positions sets the mode to `disabled`.
fn tmux_config_sets_any(contents: &str, options: &[&str]) -> bool {
    tmux_logical_lines(contents).iter().any(|line| {
        tmux_line_commands(line).into_iter().any(|command| {
            let mut tokens = command.split_whitespace();
            if !tokens.next().is_some_and(|verb| {
                matches!(verb, "set" | "set-option" | "setw" | "set-window-option")
            }) {
                return false;
            }
            // The first non-flag token is the option name.
            tokens
                .find(|token| !token.starts_with('-'))
                .is_some_and(|name| options.contains(&name.trim_matches(['"', '\''])))
        })
    })
}

/// Does the user's own tmux config set any of `options`? Reads the same
/// [`user_tmux_config_paths`] that [`user_has_tmux_config`] probes.
fn user_tmux_config_sets_any(options: &[&str]) -> bool {
    user_tmux_config_paths().iter().any(|path| {
        fs::read_to_string(path)
            .map(|contents| tmux_config_sets_any(&contents, options))
            .unwrap_or(false)
    })
}

/// Whether the user's tmux config colors its windows, which aoe then leaves alone.
pub(crate) fn user_sets_window_style() -> bool {
    user_tmux_config_sets_any(&["window-style", "window-active-style"])
}

pub fn config_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("config.toml"))
}

/// Sidecar lock file name for the global `config.toml`. Lives in `<app_dir>`
/// next to `config.toml`, mirroring `storage.rs`'s `.storage.lock` /
/// `.workspace-ordering.lock` sidecars.
pub(crate) const CONFIG_LOCK_FILENAME: &str = ".config.lock";

/// Process-wide mutex serialising [`update_config`] calls. Paired with a
/// cross-process `flock` on [`CONFIG_LOCK_FILENAME`]; see that function and
/// the lock-layering rationale in `storage.rs`'s module docs.
///
/// Non-reentrant, and the `flock` beneath it is taken on a fresh descriptor
/// per call, so it does not re-enter either: calling [`update_config`] from
/// inside an [`update_config`] closure deadlocks against itself. Do the
/// nested work before or after the closure, not within it.
fn config_save_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// One read of a config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRead {
    /// The file's canonical directory, so a retargeted directory link reads as a change.
    pub(crate) dir: Option<PathBuf>,
    /// On error, whether the path itself exists: a dangling link is not an absent file.
    pub content: std::result::Result<std::sync::Arc<[u8]>, (std::io::ErrorKind, bool)>,
}

/// How config resolution reads its files, so a caller can resolve from bytes it already holds.
pub(crate) type ReadFile<'a> = &'a dyn Fn(&Path) -> FileRead;

pub fn read_file(path: &Path) -> FileRead {
    FileRead {
        dir: path.parent().and_then(|dir| fs::canonicalize(dir).ok()),
        ..read_file_bytes(path)
    }
}

/// [`read_file`] without the directory identity, for a file whose location is compared
/// only through its bytes.
pub fn read_file_bytes(path: &Path) -> FileRead {
    FileRead {
        dir: None,
        content: fs::read(path)
            .map(std::sync::Arc::from)
            .map_err(|error| (error.kind(), fs::symlink_metadata(path).is_ok())),
    }
}

pub(super) fn read_optional_config(path: &Path, read: ReadFile) -> Result<Option<String>> {
    match read(path).content {
        Ok(bytes) => Ok(Some(String::from_utf8(bytes.to_vec())?)),
        // A missing file is optional; a broken link or an unreadable path is not.
        Err((std::io::ErrorKind::NotFound, false)) => Ok(None),
        Err((kind, _)) => Err(std::io::Error::from(kind).into()),
    }
}

impl Config {
    /// Read config.toml without the obsolete inline app_state table.
    fn load_raw_table() -> Result<toml::Table> {
        Self::load_raw_table_via(&read_file)
    }

    fn load_raw_table_via(read: ReadFile) -> Result<toml::Table> {
        let path = config_path()?;
        let result = (|| {
            let mut table: toml::Table = match read_optional_config(&path, read)? {
                Some(content) => toml::from_str(&content)?,
                None => toml::Table::new(),
            };
            // state.toml is authoritative even if an older peer writes inline state.
            table.remove("app_state");
            Ok(table)
        })();
        result.map_err(|error: anyhow::Error| error.context(crate::session::LoadSource(path)))
    }

    pub fn load() -> Result<Self> {
        static MEMO: stamp::StampMemo<PathBuf, Config, 2> = stamp::StampMemo::new();
        let path = config_path()?;
        let state = state_path()?;
        let config =
            MEMO.get_or_load(path.clone(), [&path, &state], || Self::load_via(&read_file))?;
        Ok(Config::clone(&config))
    }

    fn load_sandbox_required() -> Result<bool> {
        let table = Self::load_raw_table()?;
        let Some(sandbox) = table.get("sandbox") else {
            return Ok(false);
        };
        let Some(sandbox) = sandbox.as_table() else {
            anyhow::bail!("[sandbox] in config.toml is not a table");
        };
        match sandbox.get("required") {
            None => Ok(false),
            Some(required) => required.as_bool().ok_or_else(|| {
                anyhow::anyhow!("[sandbox] required in config.toml is not true or false")
            }),
        }
    }

    /// The `[mcp.toggles]` table alone, so an unrelated broken table or `state.toml` does not hide it.
    pub fn load_mcp_toggles() -> Result<crate::session::mcp::mcp_toggle::McpToggles> {
        let table = Self::load_raw_table()?;
        let Some(mcp) = table.get("mcp") else {
            return Ok(Default::default());
        };
        let Some(mcp) = mcp.as_table() else {
            anyhow::bail!("[mcp] in config.toml is not a table");
        };
        match mcp.get("toggles") {
            None => Ok(Default::default()),
            Some(toggles) => toggles
                .clone()
                .try_into()
                .map_err(|error: toml::de::Error| {
                    let error = anyhow::Error::new(error);
                    match config_path() {
                        Ok(path) => error.context(crate::session::LoadSource(path)),
                        Err(_) => error,
                    }
                }),
        }
    }

    pub(crate) fn load_via(read: ReadFile) -> Result<Self> {
        #[cfg(test)]
        LOAD_PARSES.with(|n| n.set(n.get() + 1));
        let table = Self::load_raw_table_via(read)?;
        let mut config: Config = table.try_into().map_err(|error: toml::de::Error| {
            let error = anyhow::Error::new(error);
            match config_path() {
                Ok(path) => error.context(crate::session::LoadSource(path)),
                Err(_) => error,
            }
        })?;
        config.app_state = AppStateConfig::load_via(read)?;
        Ok(config)
    }

    /// Dotted paths of keys in the on-disk `config.toml` that `Config` does not
    /// recognize (unknown struct fields at any depth), so a typo like
    /// `[sandbox] privildged = true` surfaces instead of being silently
    /// dropped. Only called on the Ok path: `Config::load` errored out already
    /// carries the load-error text, and the two failure classes are per-file
    /// mutually exclusive (no `deny_unknown_fields`, so an unknown key never
    /// fails the load). Map-keyed sections (`agents`, `tools`, `plugins`,
    /// `session.custom_agents`, `acp.acp_defaults`, ...) never flag because
    /// their keys are entries, not struct fields; nested struct-field typos
    /// inside them still do.
    pub(crate) fn config_ignored_keys() -> Vec<String> {
        let Ok(table) = Self::load_raw_table() else {
            return Vec::new();
        };
        let mut ignored = Vec::new();
        _ = serde_ignored::deserialize::<_, _, Config>(toml::Value::Table(table), |path| {
            ignored.push(path.to_string());
        });
        ignored
    }

    /// Like [`Config::load`], but logs a warning on failure and returns defaults
    /// instead of propagating the error.
    pub fn load_or_warn() -> Self {
        match Self::load() {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!(target: "session.store", "Failed to load global config, using defaults: {e}");
                Config::default()
            }
        }
    }

    /// Effective theme name to paint, mapping the empty default to the
    /// `zinc` builtin (the default theme). Theme is a global preference (see
    /// [`resolve_theme_name`]); callers read it from the global config, never
    /// the profile-merged config.
    pub fn effective_theme_name(&self) -> String {
        if self.theme.name.is_empty() {
            "zinc".to_string()
        } else {
            self.theme.name.clone()
        }
    }

    /// The theme the dashboard paints: its own, else the TUI's.
    pub fn effective_web_theme_name(&self) -> String {
        if self.theme.web_name.is_empty() {
            self.effective_theme_name()
        } else {
            self.theme.web_name.clone()
        }
    }

    /// Whether the theme requests xterm-256 palette downsampling.
    pub fn theme_palette_mode(&self) -> bool {
        matches!(self.theme.color_mode, ColorMode::Palette)
    }
}

/// Returns `None` only when there is truly nothing persisted yet (neither
/// `config.toml` nor `state.toml` exists), so a caller that only ever wrote
/// `app_state` (via [`update_app_state`]) still sees it here rather than
/// silently falling back to defaults just because `config.toml` itself was
/// never created.
pub fn load_config() -> Result<Option<Config>> {
    if !config_path()?.exists() && !state_path()?.exists() {
        return Ok(None);
    }
    Ok(Some(Config::load()?))
}

/// Atomically read-modify-write global `config.toml`, excluding `app_state`.
///
/// Loads fresh config under a process mutex and cross-process flock so
/// unrelated edits survive. Registered Web enable-state changes also require
/// the namespace lifecycle transaction; a busy transition refuses the save.
///
/// Closure errors do not undo edits. Validate before mutating when an edit
/// must be all-or-nothing.
pub fn update_config<R>(f: impl FnOnce(&mut Config) -> R) -> Result<R> {
    let _mu = config_save_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let app_dir = get_app_dir()?;
    let _flock = super::storage::acquire_storage_flock(&app_dir, CONFIG_LOCK_FILENAME)?;

    let mut config = Config::load_via(&read_file)?;
    let web_was_disabled = config
        .plugins
        .get("aoe.web")
        .is_some_and(|plugin| !plugin.enabled);
    let result = f(&mut config);
    let web_is_disabled = config
        .plugins
        .get("aoe.web")
        .is_some_and(|plugin| !plugin.enabled);
    let _transaction = if web_was_disabled != web_is_disabled
        && crate::plugin::registry().get("aoe.web").is_some()
    {
        Some(crate::daemon::lifecycle::Transaction::try_acquire()?)
    } else {
        None
    };

    let mut table = toml::Table::try_from(&config)?;
    table.remove("app_state");
    let content = toml::to_string_pretty(&table)?;
    super::atomic_write(&config_path()?, content.as_bytes())?;

    Ok(result)
}

pub fn state_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("state.toml"))
}

/// File-state stamp of one configuration file, so a cached snapshot can be
/// rejected when the file is created, removed or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConfigStamp {
    /// No directory entry, which a reader resolves as no file at all.
    Absent,
    /// An entry whose target cannot be read: a dangling symlink or an
    /// unreadable path. The reader attempts it and fails, so it must not share
    /// `Absent`'s key with a deleted file.
    Unreadable,
    /// Target metadata of the file the reader opens.
    Readable {
        dev: u64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        mode: u32,
    },
}

pub(crate) fn config_stamp(path: &Path) -> ConfigStamp {
    use std::os::unix::fs::MetadataExt;
    // Entry presence is stamped separately from target metadata: `chmod 000`
    // makes a fresh read fail while mtime can stay untouched, so mode and ctime
    // are part of it, and a dangling symlink has no target metadata to stamp.
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ConfigStamp::Absent;
        }
        // A denied directory hides whether the reader's file exists at all, so
        // it must not share `Absent`'s key with a deleted file.
        Err(_) => return ConfigStamp::Unreadable,
    }
    match std::fs::metadata(path) {
        Ok(meta) => ConfigStamp::Readable {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            mode: meta.mode(),
        },
        Err(_) => ConfigStamp::Unreadable,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RevisionStamp {
    File(ConfigStamp),
    StateLoadable(bool),
}

static CONFIG_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CONFIG_REVISION_STAMPS: Mutex<Option<Vec<(PathBuf, RevisionStamp)>>> = Mutex::new(None);
static STATE_LOAD_STAMP: Mutex<Option<(ConfigStamp, bool)>> = Mutex::new(None);

/// Changes whenever the effective configuration changes: the global config or any profile's
/// override. Clients re-read values derived from the effective configuration, such as pane
/// transcript ownership, when this moves. `state.toml` moves it only when the file becomes
/// loadable or unloadable, since a malformed state file fails the whole config load.
pub fn config_revision() -> u64 {
    use std::sync::atomic::Ordering;
    let mut seen = CONFIG_REVISION_STAMPS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(stamps) = config_revision_stamps() else {
        return CONFIG_REVISION.load(Ordering::SeqCst);
    };
    if seen.as_ref() == Some(&stamps) {
        return CONFIG_REVISION.load(Ordering::SeqCst);
    }
    *seen = Some(stamps);
    CONFIG_REVISION.fetch_add(1, Ordering::SeqCst) + 1
}

fn config_revision_stamps() -> Option<Vec<(PathBuf, RevisionStamp)>> {
    let app_dir = super::get_app_dir_path().ok()?;
    let profiles = app_dir.join("profiles");
    let mut paths = vec![app_dir.join("config.toml")];
    if let Ok(names) = super::list_profile_names_in(&profiles) {
        paths.extend(
            names
                .into_iter()
                .map(|name| profiles.join(name).join("config.toml")),
        );
    }
    let mut stamps: Vec<(PathBuf, RevisionStamp)> = paths
        .into_iter()
        .map(|path| {
            let stamp = config_stamp(&path);
            (path, RevisionStamp::File(stamp))
        })
        .collect();
    let state = state_path().ok()?;
    let state_stamp = config_stamp(&state);
    let loadable = {
        let mut cached = STATE_LOAD_STAMP
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match *cached {
            Some((cached_stamp, loadable)) if cached_stamp == state_stamp => loadable,
            _ => {
                let loadable = AppStateConfig::load().is_ok();
                *cached = Some((state_stamp, loadable));
                loadable
            }
        }
    };
    stamps.push((state, RevisionStamp::StateLoadable(loadable)));
    Some(stamps)
}

impl AppStateConfig {
    /// Read `state.toml` (fields at the TOML top level, not nested under an
    /// `[app_state]` table). A missing file deserializes to defaults.
    pub fn load() -> Result<Self> {
        Self::load_via(&read_file)
    }

    fn load_via(read: ReadFile) -> Result<Self> {
        let path = state_path()?;
        let result = (|| {
            let table: toml::Table = match read_optional_config(&path, read)? {
                Some(content) => toml::from_str(&content)?,
                None => toml::Table::new(),
            };
            Ok(table.try_into()?)
        })();
        result.map_err(|error: anyhow::Error| error.context(crate::session::LoadSource(path)))
    }
}

/// Atomically read-modify-write `state.toml`.
///
/// Delegates to `storage::locked_update`, the
/// same serialised read-modify-write primitive `sessions.json` / `groups.json`
/// go through: under a cross-process `flock` on `state.toml`'s sidecar it loads
/// a *fresh* [`AppStateConfig`], applies `f`, and writes `state.toml` back out.
/// Any field `f` does not touch is preserved from the fresh on-disk copy, so a
/// concurrent writer's unrelated edits survive, and the TUI and an `aoe serve`
/// daemon (or any two `aoe` processes) can call this concurrently without
/// losing an update. Symlinked `state.toml` files are resolved and written
/// through the resolved target protected by `LockedDataFile`.
pub fn update_app_state<R>(f: impl FnOnce(&mut AppStateConfig) -> R) -> Result<R> {
    let outcome = super::storage::LockedDataFile::open(&state_path()?)?.update(
        |content| Ok(content.parse::<toml::Table>()?.try_into()?),
        |state| Ok(toml::to_string_pretty(&toml::Table::try_from(state)?)?),
        |state| -> std::result::Result<R, std::convert::Infallible> { Ok(f(state)) },
    )?;
    match outcome {
        Ok((result, _)) => Ok(result),
        Err(never) => match never {},
    }
}

/// Theme name to paint, read from the **global** config only.
///
/// The theme is a global preference: it is never profile-merged, so the TUI
/// boot, the Settings-close repaint, the tmux status bar, and the web
/// `/api/theme/current` all paint the same theme regardless of which session
/// profile is active. Reading the profile-merged theme on some surfaces but
/// the global theme on others let a per-profile override (which the web theme
/// picker used to write) shadow the global pick on every Settings open/close,
/// flipping the theme until the next restart. An empty name maps to the
/// `zinc` builtin, matching the web dashboard's empty-name fallback.
pub fn resolve_theme_name() -> String {
    Config::load_or_warn().effective_theme_name()
}

/// Whether the global theme requests xterm-256 palette downsampling. Reads the
/// global config only, for the same reason as [`resolve_theme_name`].
pub fn resolve_theme_palette_mode() -> bool {
    Config::load_or_warn().theme_palette_mode()
}

/// Resolve the active profile name.
///
/// If the user has explicitly set `config.default_profile`, that name is
/// returned verbatim. Otherwise this returns the first profile directory
/// found under `<app_dir>/profiles/` (sorted, so the choice is
/// deterministic). On a genuine first run, when no profile directory exists
/// yet, one is bootstrapped (see `ensure_bootstrap_profile`).
pub fn resolve_default_profile() -> String {
    let config = Config::load_or_warn();
    if !config.default_profile.is_empty() {
        return config.default_profile;
    }
    match super::list_profiles() {
        Ok(profiles) => match profiles.into_iter().next() {
            Some(first) => first,
            None => ensure_bootstrap_profile(),
        },
        Err(_) => ensure_bootstrap_profile(),
    }
}

/// Name of the profile created on a genuine first run.
const BOOTSTRAP_PROFILE: &str = "main";

/// Create the first profile on a genuine first run and return its name.
///
/// AoE always needs at least one profile (somewhere to file sessions). When
/// `profiles/` has no entries, this creates `main`. It is idempotent: calling
/// it when `main` already exists just returns the name.
fn ensure_bootstrap_profile() -> String {
    if let Err(error) = super::get_profile_dir(BOOTSTRAP_PROFILE) {
        tracing::warn!(target: "session.profile", profile = BOOTSTRAP_PROFILE, %error, "could not bootstrap the default profile");
    }
    BOOTSTRAP_PROFILE.to_string()
}

/// Return `profile` if non-empty, otherwise the user's globally configured
/// default profile. Used at start-time config-resolution sites that prefer
/// an instance's `source_profile` but tolerate it being unset (e.g. tests
/// or pre-`source_profile`-wiring callers).
pub fn effective_profile(profile: &str) -> String {
    if profile.is_empty() {
        resolve_default_profile()
    } else {
        profile.to_string()
    }
}

pub fn get_update_settings() -> UpdatesConfig {
    Config::load_or_warn().updates
}

pub fn get_telemetry_settings() -> TelemetryConfig {
    Config::load_or_warn().telemetry
}

/// Wrap a value so the launching shell passes it through literally.
///
/// Only quotes when the value contains something a shell would interpret, so
/// ordinary model ids keep their current, unquoted command line.
fn shell_quote_value(value: &str) -> String {
    const SAFE: &str = "-_./:=@,+";
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || SAFE.contains(c));
    if plain {
        return value.to_string();
    }
    // Already quoted by whoever wrote it: re-quoting would nest, and the agent
    // would receive a model id with literal quote characters in it. Both
    // quote styles are shell-valid ways to protect a value, so either wrapper
    // is left alone.
    let already_quoted = value.len() >= 2
        && ((value.starts_with('\'') && value.ends_with('\''))
            || (value.starts_with('"') && value.ends_with('"')));
    if already_quoted {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Quote model values without changing other shell words or their whitespace.
/// Quoted text and escaped separators stay within their original argument.
pub fn quote_model_value_in_args(args: &str) -> String {
    let mut out = String::with_capacity(args.len());
    let mut rest = args;
    let mut expect_model_value = false;
    loop {
        let ws_len = rest.len() - rest.trim_start().len();
        out.push_str(&rest[..ws_len]);
        rest = &rest[ws_len..];
        if rest.is_empty() {
            break;
        }
        let mut quote = None;
        let mut escaped = false;
        let tok_len = rest
            .char_indices()
            .find_map(|(offset, ch)| {
                if escaped {
                    escaped = false;
                    return None;
                }
                match quote {
                    Some('\'') => {
                        if ch == '\'' {
                            quote = None;
                        }
                    }
                    Some('"') => match ch {
                        '"' => quote = None,
                        '\\' => escaped = true,
                        _ => {}
                    },
                    _ => match ch {
                        '\'' | '"' => quote = Some(ch),
                        '\\' => escaped = true,
                        _ if ch.is_whitespace() => return Some(offset),
                        _ => {}
                    },
                }
                None
            })
            .unwrap_or(rest.len());
        let tok = &rest[..tok_len];
        let assigned_model_value = tok.split_once('=').and_then(|(lhs, value)| {
            if (lhs == "--model" || lhs == "-m") && !value.is_empty() {
                Some((lhs, value))
            } else {
                None
            }
        });
        if expect_model_value {
            out.push_str(&shell_quote_value(tok));
            expect_model_value = false;
        } else if let Some((lhs, value)) = assigned_model_value {
            out.push_str(lhs);
            out.push('=');
            out.push_str(&shell_quote_value(value));
        } else {
            out.push_str(tok);
            expect_model_value = tok == "--model" || tok == "-m";
        }
        rest = &rest[tok_len..];
    }
    out
}

#[cfg(test)]
mod model_value_quoting_tests {
    use super::*;

    #[test]
    fn model_quoting_respects_shell_word_boundaries() {
        let cases = [
            ("--model claude-x[1m]", "--model 'claude-x[1m]'"),
            ("--model=claude-x[1m]", "--model='claude-x[1m]'"),
            ("-m claude-x[1m]", "-m 'claude-x[1m]'"),
            (
                "--verbose --model claude-x[1m] --flag value",
                "--verbose --model 'claude-x[1m]' --flag value",
            ),
            // Quoting everything would change every existing command line.
            ("--model claude-opus-4-8", "--model claude-opus-4-8"),
            ("-m gpt-5", "-m gpt-5"),
            ("--model=sonnet", "--model=sonnet"),
            // A tokenize/join round trip would collapse the double space and
            // re-wrap an already double-quoted value.
            ("--prompt \"hello  world\"", "--prompt \"hello  world\""),
            ("--model \"gpt-5\"", "--model \"gpt-5\""),
            ("--flag1   --flag2", "--flag1   --flag2"),
            ("--model 'claude-x[1m]'", "--model 'claude-x[1m]'"),
            (
                "--append-system-prompt 'Use --model $(id) now'",
                "--append-system-prompt 'Use --model $(id) now'",
            ),
            (
                r#"--append-system-prompt "Use --model $(id) now""#,
                r#"--append-system-prompt "Use --model $(id) now""#,
            ),
            (
                r"--append-system-prompt Use\ --model\ \$\(id\)",
                r"--append-system-prompt Use\ --model\ \$\(id\)",
            ),
            ("--model", "--model"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(quote_model_value_in_args(input), expected, "{input:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_about_unconfigured_clear_for_owned_claude_acp_commands() {
        let mut config = SessionConfig::default();
        let cases = [
            ("missing", "claude", "bridge", "", true),
            ("invalid", "claude", "bridge", "/reset", true),
            ("clear", "claude", "bridge", "/clear", false),
            ("new", "claude", "bridge", "/new", false),
            ("inherited", "claude", "", "", false),
            ("detect-only", "", "bridge", "", false),
            ("other", "codex", "bridge", "", false),
            ("claude", "claude", "bridge", "", false),
            ("broken", "claude", "\"", "", false),
        ];
        for (name, native, command, alias, _) in cases {
            config.custom_agents.insert(name.into(), "wrapper".into());
            if !native.is_empty() {
                config.agent_execution_as.insert(name.into(), native.into());
            }
            if !command.is_empty() {
                config.agent_acp_cmd.insert(name.into(), command.into());
            }
            if !alias.is_empty() {
                config.agent_clear_alias.insert(name.into(), alias.into());
            }
        }
        for name in ["inherited", "detect-only"] {
            config.agent_detect_as.insert(name.into(), "claude".into());
        }
        let logs = crate::session::test_support::LogCapture::start();
        config.warn_custom_agent_issues();
        let captured = logs.contents();
        for (name, _, _, _, expected) in cases {
            let warning =
                format!("agent_clear_alias: '{name}' runs Claude Code with its own ACP command");
            assert_eq!(captured.contains(&warning), expected, "{name}: {captured}");
        }
        assert_eq!(
            captured
                .matches("forwarding /clear can leave AoE with the old conversation ID")
                .count(),
            2
        );
        assert!(captured
            .contains("Set the [session.agent_clear_alias] entry for \"missing\" to \"/clear\""));
    }

    #[test]
    fn a_clear_alias_applies_only_to_a_custom_agent_with_its_own_acp_command() {
        let mut config = SessionConfig::default();
        // (agent, acp command)
        let agents = [
            ("own", Some("own-bridge acp")),
            // Launched as its agent_detect_as base.
            ("inherits", None),
            ("empty", Some("")),
            ("malformed", Some("bridge \"unterminated")),
            // Built-in, in the registry without an ACP profile.
            ("cursor", Some("cursor-bridge acp")),
        ];
        for (agent, cmd) in agents {
            config
                .agent_clear_alias
                .insert(agent.into(), "/clear".into());
            if let Some(cmd) = cmd {
                config.agent_acp_cmd.insert(agent.into(), cmd.into());
            }
        }
        config
            .agent_detect_as
            .insert("inherits".into(), "claude".into());
        for (agent, _) in agents {
            assert_eq!(
                config.clear_alias_profile(agent).map(|p| p.key.as_str()),
                (agent == "own").then_some(crate::acp::agent_profiles::CUSTOM_CLEAR.key.as_str()),
                "{agent}"
            );
        }
    }

    #[test]
    fn serve_config_ignores_errors_outside_serve_table() {
        let parse = |toml: &str| ServeConfig::from_table(&toml::from_str(toml).unwrap());
        let unrelated = parse("[updates]\nupdate_check_mode = 5").unwrap();
        assert_eq!(unrelated.port, DEFAULT_SERVE_PORT);
        assert_eq!(parse("[serve]\nport = 9000").unwrap().port, 9000);
        assert!(parse("[serve]\nport = \"x\"").is_err());
    }

    #[test]
    fn funnel_port_reads_only_a_quoted_funnel_port() {
        // (config.toml [serve] body, the port, or a phrase the error must hold)
        for (body, want) in [
            ("", Ok(FunnelPort::Port443)),
            ("funnel_port = \"8443\"", Ok(FunnelPort::Port8443)),
            ("funnel_port = \"10000\"", Ok(FunnelPort::Port10000)),
            (
                "funnel_port = 8443",
                Err(r#"funnel_port must be quoted, as funnel_port = "8443""#),
            ),
            ("funnel_port = \"8080\"", Err(r#""443", "8443" or "10000""#)),
        ] {
            let got = toml::from_str::<ServeConfig>(body).map(|serve| serve.funnel_port);
            match (got, want) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "{body}"),
                (Err(e), Err(phrase)) => assert!(e.to_string().contains(phrase), "{body}: {e}"),
                (got, _) => panic!("{body}: {got:?}"),
            }
        }
    }

    #[test]
    fn notice_policy_hides_by_display_severity_and_age() {
        use std::time::{Duration, Instant};

        let policy = |display| NoticePolicy {
            display,
            timeout_secs: 10,
        };
        let secs = Duration::from_secs;
        // (display, severity, age secs, hidden)
        let cases = [
            (NoticeDisplay::Persistent, "warning", 999, false),
            (NoticeDisplay::Hidden, "info", 0, true),
            (NoticeDisplay::Hidden, "error", 0, false),
            (NoticeDisplay::Timeout, "warning", 9, false),
            (NoticeDisplay::Timeout, "warning", 10, true),
            (NoticeDisplay::Timeout, "error", 999, false),
        ];
        let first_seen = Instant::now();
        for (display, severity, age, hidden) in cases {
            let now = first_seen + secs(age);
            assert_eq!(
                policy(display)
                    .hides_at(severity, first_seen)
                    .is_some_and(|at| now >= at),
                hidden,
                "{display:?} {severity} {age}s"
            );
        }
    }

    /// Drives the `auto` branch of [`resolve_tmux_setting`]: a config that does
    /// not set the option must read as "silent" so aoe still applies its own
    /// value, which for `mouse` is what keeps the dashboard's touch scroll
    /// working (#3207). The false rows are where a sloppy match would misfire,
    /// especially tmux's separate `mouse-*` options and a commented-out line.
    ///
    /// Rows are `mouse` unless noted; the recognizer is generic over the option
    /// name, and the clipboard rows at the end cover the second caller.
    #[test]
    fn test_tmux_config_sets_option() {
        let cases = [
            ("set -g mouse on", true),
            ("set -g mouse off", true),
            ("set-option -g mouse on", true),
            ("setw -g mouse on", true),
            ("set-window-option -g mouse on", true),
            // No flags, bundled flags, and stray indentation all still count.
            ("set mouse on", true),
            ("set -gq mouse on", true),
            ("   set -g   mouse   on   ", true),
            // Real-world file: the `mouse` line is one of several.
            (
                "# my tmux config\nset -g prefix C-a\nset -g mouse on\nset -g status-style bg=black",
                true,
            ),
            // Several commands on one line.
            ("set -g status off ; set -g mouse on", true),
            ("", false),
            // A config that never mentions the option: the case that regressed
            // when `auto` keyed on mere existence of a tmux.conf.
            ("set -g prefix C-a\nbind r source-file ~/.tmux.conf", false),
            ("# set -g mouse on", false),
            ("#set -g mouse on", false),
            ("  # set -g mouse on", false),
            // tmux's other `mouse`-prefixed options are not `mouse`.
            ("set -g mouse-select-pane on", false),
            ("set -g mouse-resize-pane on", false),
            ("set -g mouse-utf8 on", false),
            // Neither is a plugin name or a key binding that mentions the wheel.
            ("set -g @plugin 'tmux-better-mouse-mode'", false),
            ("bind -n WheelUpPane select-pane -t= \\; copy-mode -e", false),
            // Documented gaps, asserted so narrowing them stays a deliberate
            // change. All fail safe: `Auto` keeps setting `mouse on`, which is
            // what it did unconditionally before.
            ("bind m set -g mouse", false),
            ("if-shell '[ -n \"$SSH_TTY\" ]' 'set -g mouse on'", false),
            ("set -t other mouse on", false),
            // A `;` does not end a comment, and does not split a quoted value.
            // Reading either as a second command is a false *positive*, the one
            // direction that silently strips mouse support, so these are the
            // rows that matter most.
            ("# set -g status off; set -g mouse on", false),
            ("# see the manual; set -g mouse on works", false),
            ("set -g prefix C-a  # or; set -g mouse on", false),
            ("set -g default-command \"reattach; set -g mouse on\"", false),
            // A trailing comment after a real setting still counts.
            ("set -g mouse on # enable mouse", true),
            // The escape and continuation forms, all verified against tmux 3.6
            // by loading the line and reading back `show -g -v mouse`. Each is
            // a line tmux does *not* set `mouse` from, so reading one as a live
            // `set` would be the damaging false positive.
            //
            // `\;` is an argument, not a separator: this is a key binding.
            ("bind m display \"x\" \\; set -g mouse on", false),
            // A `#` immediately after a `;` still starts a comment.
            ("set -g status off ;# reload; set -g mouse on", false),
            // A trailing `\` continues the logical line, so the `set` here is
            // part of the `bind`, and a continued comment stays a comment.
            ("bind M \\\n    set -g mouse on \\; \\\n    display \"on\"", false),
            ("# note \\\nset -g mouse on", false),
            // An escaped quote does not end the quoted value.
            ("set -g status-right \"\\\"; set -g mouse on\"", false),
            // A continued line that really does set `mouse` still counts.
            ("set -g mouse \\\n    on", true),
        ];
        for (contents, expected) in cases {
            assert_eq!(
                tmux_config_sets_any(contents, &["mouse"]),
                expected,
                "{contents:?}"
            );
        }

        // The clipboard options aoe manages. `set-clipboard` is a server option
        // and `allow-passthrough` a window option, so their real-world spellings
        // carry `-s` / `-w`, which the flag skip has to walk past.
        let clipboard = ["set-clipboard", "allow-passthrough"];
        let clipboard_cases = [
            ("set -s set-clipboard on", true),
            ("set -s set-clipboard external", true),
            ("set -sg set-clipboard off", true),
            ("setw -g allow-passthrough on", true),
            ("set -wg allow-passthrough on", true),
            // Either option alone is enough to defer: a user who took over one
            // half of OSC 52 forwarding owns the feature.
            ("set -g prefix C-a\nset -s set-clipboard on", true),
            // Neither option mentioned, so aoe's `auto` still applies both.
            ("set -g prefix C-a\nset -g mouse on", false),
            // Not these options, however much they look like them.
            ("set -g set-clipboard-external on", false),
            ("# set -s set-clipboard on", false),
        ];
        for (contents, expected) in clipboard_cases {
            assert_eq!(
                tmux_config_sets_any(contents, &clipboard),
                expected,
                "{contents:?}"
            );
        }
    }

    /// The `$XDG_CONFIG_HOME/tmux/tmux.conf` path, which tmux reads as its own
    /// search-path entry and aoe used to miss: a user who keeps their config
    /// there with `set -g mouse off` stayed overridden by aoe's session option,
    /// which is #3207's own complaint. Covers the probe and the recognizer
    /// together, since the wiring between them is what regressed.
    #[test]
    #[serial_test::serial]
    fn test_user_tmux_config_found_under_xdg_config_home() {
        let temp = tempfile::TempDir::new().unwrap();
        // An XDG root deliberately outside `$HOME/.config`, the case the
        // two-path list could not see.
        let xdg = temp.path().join("xdg-elsewhere");
        std::fs::create_dir_all(xdg.join("tmux")).unwrap();
        let _home_guard = crate::session::test_support::isolate_home(&temp.path().join("home"))
            .and_set("XDG_CONFIG_HOME", &xdg);

        assert!(
            !user_has_tmux_config(),
            "no tmux.conf anywhere yet, so `auto` must still apply aoe's values"
        );

        std::fs::write(xdg.join("tmux").join("tmux.conf"), "set -g mouse off\n").unwrap();
        assert!(user_has_tmux_config(), "tmux.conf under XDG_CONFIG_HOME");
        assert!(
            user_tmux_config_sets_any(&["mouse"]),
            "the `mouse` there must be seen, or aoe overrides it again"
        );
        assert!(
            !user_tmux_config_sets_any(&["set-clipboard"]),
            "a file silent on clipboard must not defer clipboard too"
        );
    }

    /// The one resolver, over every setting and mode. `Auto` is the only row
    /// that consults the user's config, and each setting declares what makes it
    /// defer in `TmuxSetting::row`; this pins the mode-to-action half, which is
    /// what every applier keys on.
    #[test]
    fn test_tmux_setting_action_table() {
        use TmuxSettingAction::{Apply, ForceOff, LeaveToUser};
        let cases = [
            (TmuxSettingMode::Auto, false, Apply),
            (TmuxSettingMode::Auto, true, LeaveToUser),
            // An explicit mode never consults the user's tmux config; that is
            // what makes it explicit, and it is the documented escape hatch for
            // every recognizer gap.
            (TmuxSettingMode::Enabled, false, Apply),
            (TmuxSettingMode::Enabled, true, Apply),
            (TmuxSettingMode::Disabled, false, ForceOff),
            (TmuxSettingMode::Disabled, true, ForceOff),
        ];
        for (mode, user_defers, expected) in cases {
            assert_eq!(
                tmux_setting_action(mode, user_defers),
                expected,
                "{mode:?} user_defers={user_defers}"
            );
        }
    }

    /// The options `auto` defers on must be exactly the options the row writes
    /// on `Apply`: a write added without its defer entry would override a user
    /// who took that option in hand, the #3207 failure mode for a new option.
    /// Compared as sets, because the defer's order is unobservable: the
    /// recognizer matches any order.
    #[test]
    fn test_tmux_setting_defer_matches_apply_options() {
        for setting in TmuxSetting::ALL {
            let row = setting.row();
            let TmuxAutoDefer::WhenUserSets(defer_options) = row.defer else {
                // StatusBar defers on config existence, not on any option.
                continue;
            };
            let mut defer_names: Vec<&str> = defer_options.to_vec();
            defer_names.sort_unstable();
            let mut apply_names: Vec<&str> = row
                .apply
                .iter()
                .map(|w| match *w {
                    TmuxOptionWrite::Session { option, .. }
                    | TmuxOptionWrite::Server { option, .. }
                    | TmuxOptionWrite::Window { option, .. } => option,
                })
                .collect();
            apply_names.sort_unstable();
            assert_eq!(
                apply_names, defer_names,
                "{setting:?}: defer options and apply writes must name the same options"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_effective_profile_falls_back_to_global_default_when_empty() {
        let temp_home = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let app_dir = temp_home
            .path()
            .join(".config")
            .join(crate::session::APP_DIR_NAME_XDG);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let app_dir = temp_home.path().join(crate::session::APP_DIR_NAME_OTHER);

        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("config.toml"), r#"default_profile = "alpha""#).unwrap();

        assert_eq!(
            effective_profile(""),
            "alpha",
            "empty profile must fall back to the user's globally configured default",
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_load_or_warn_returns_defaults_on_malformed_toml() {
        let temp_home = tempfile::TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let app_dir = temp_home
            .path()
            .join(".config")
            .join(crate::session::APP_DIR_NAME_XDG);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let app_dir = temp_home.path().join(crate::session::APP_DIR_NAME_OTHER);

        std::fs::create_dir_all(&app_dir).unwrap();
        // Malformed: 'enabled_by_default' under [sandbox] expects a boolean.
        std::fs::write(
            app_dir.join("config.toml"),
            "[sandbox]\nenabled_by_default = \"not-a-bool\"\n",
        )
        .unwrap();

        let config = Config::load_or_warn();
        // Defaults restored rather than propagated; the parse error is logged.
        let defaults = Config::default();
        assert_eq!(
            config.sandbox.enabled_by_default,
            defaults.sandbox.enabled_by_default,
        );
    }

    /// A symlinked global `config.toml` must survive a save via
    /// `update_config`: the link stays a link and its target receives the
    /// new content, instead of the save replacing the symlink with a
    /// regular file (#2784).
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn update_config_preserves_symlink() {
        use std::os::unix::fs::symlink;

        let guard = crate::session::test_support::isolate_app_dir();
        let temp_home = guard.path();

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let app_dir = temp_home
            .join(".config")
            .join(crate::session::APP_DIR_NAME_XDG);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let app_dir = temp_home.join(crate::session::APP_DIR_NAME_OTHER);
        std::fs::create_dir_all(&app_dir).unwrap();

        // Simulate a dotfiles repo the user symlinks config.toml into.
        let dotfiles = temp_home.join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("aoe-config.toml");
        std::fs::write(&target, "default_profile = \"old\"\n").unwrap();

        let link = app_dir.join("config.toml");
        symlink(&target, &link).unwrap();

        update_config(|c| c.default_profile = "new".to_string()).unwrap();

        // The link is still a link, not a fresh regular file.
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "update_config must not replace the symlink with a regular file",
        );
        // The write landed on the target, not beside the link.
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            written.contains("default_profile = \"new\""),
            "symlink target should hold the saved config, got: {written}",
        );
    }

    #[test]
    #[serial_test::serial]
    fn update_config_leaves_a_wrong_typed_file_untouched() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let path = config_path().unwrap();
        let original = "# keep me\n\ndefault_profile   =   5\n[sound]\n  enabled=true # trailing\n";
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, original).unwrap();

        assert!(update_config(|c| c.default_profile = "new".to_string()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }

    /// Regression: earlier schemas had `check_enabled`, `auto_update`,
    /// `check_interval_hours`, `notify_in_cli`, and
    /// `web_poll_interval_minutes` on UpdatesConfig. All are gone now;
    /// the on-disk migration runs at startup, but configs read between
    /// upgrade and migration must still deserialize cleanly with the
    /// unknown fields silently dropped by serde.
    #[test]
    fn test_legacy_updates_fields_are_ignored() {
        let old_toml = r#"
            check_enabled = false
            auto_update = true
            check_interval_hours = 12
            notify_in_cli = true
            web_poll_interval_minutes = 30
        "#;
        let updates: UpdatesConfig =
            toml::from_str(old_toml).expect("legacy fields should not error");
        assert_eq!(updates.update_check_mode, UpdateCheckMode::Notify);
    }

    /// The `[worktree]` defaults and the keys config.toml may set. A config
    /// predating `init_submodules` keeps initializing them recursively (#942).
    #[test]
    fn worktree_config_defaults_and_keys() {
        let wt = WorktreeConfig::default();
        assert!(!wt.enabled);
        assert_eq!(wt.path_template, "../{repo-name}-worktrees/{branch}");
        assert!(wt.auto_cleanup);
        assert!(wt.init_submodules);

        let wt: WorktreeConfig = toml::from_str("enabled = true").unwrap();
        assert!(wt.init_submodules);

        let wt: WorktreeConfig = toml::from_str(
            r#"
            enabled = true
            path_template = "/custom/{branch}"
            auto_cleanup = false
            init_submodules = false
            "#,
        )
        .unwrap();
        assert!(wt.enabled);
        assert_eq!(wt.path_template, "/custom/{branch}");
        assert!(!wt.auto_cleanup);
        assert!(!wt.init_submodules);
    }

    // Tests for TmuxConfig

    /// The three `[tmux]` mode fields share one `TmuxSettingMode`, so this is
    /// the compatibility contract for that: every field still accepts each
    /// lowercase spelling in `config.toml`, still defaults to `auto` when
    /// absent, and still round-trips. Serialized values are what users have
    /// already written to disk, so a rename here is a breaking change.
    #[test]
    fn test_tmux_config_modes_deserialize() {
        use TmuxSettingMode::{Auto, Disabled, Enabled};
        let modes = |tmux: &TmuxConfig| (tmux.status_bar, tmux.mouse, tmux.clipboard);
        assert_eq!(modes(&TmuxConfig::default()), (Auto, Auto, Auto));

        // `vt_live` predates the setting and defaulted on, so an existing
        // config.toml without it must still come up live.
        assert!(TmuxConfig::default().vt_live);
        let tmux: TmuxConfig = toml::from_str("vt_live = false").unwrap();
        assert!(!tmux.vt_live);

        let cases = [
            // Absent fields fall back to `auto` through `#[serde(default)]`.
            ("", (Auto, Auto, Auto)),
            (r#"status_bar = "enabled""#, (Enabled, Auto, Auto)),
            (r#"status_bar = "disabled""#, (Disabled, Auto, Auto)),
            (r#"status_bar = "auto""#, (Auto, Auto, Auto)),
            (r#"mouse = "enabled""#, (Auto, Enabled, Auto)),
            (r#"mouse = "disabled""#, (Auto, Disabled, Auto)),
            (r#"clipboard = "enabled""#, (Auto, Auto, Enabled)),
            (r#"clipboard = "disabled""#, (Auto, Auto, Disabled)),
            (
                "status_bar = \"enabled\"\nmouse = \"enabled\"\nclipboard = \"disabled\"",
                (Enabled, Enabled, Disabled),
            ),
        ];
        for (toml_src, expected) in cases {
            let tmux: TmuxConfig = toml::from_str(toml_src).unwrap();
            assert_eq!(modes(&tmux), expected, "{toml_src:?}");
            // Nested under `[tmux]` in a whole config, the path every real
            // config.toml takes.
            let config: Config = toml::from_str(&format!("[tmux]\n{toml_src}")).unwrap();
            assert_eq!(modes(&config.tmux), expected, "[tmux] {toml_src:?}");
            // And a round-trip through the serializer the settings surfaces use.
            let round_tripped: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(
                modes(&round_tripped.tmux),
                expected,
                "roundtrip {toml_src:?}"
            );
        }
    }

    #[test]
    fn shared_credential_is_an_elevated_repo_denied_select() {
        let field = settings_schema::descriptor("sandbox", "shared_credential")
            .expect("sandbox.shared_credential descriptor");
        assert_eq!(field.label, "Shared agent credential");
        assert!(!field.profile_overridable);
        assert_eq!(
            field.web_write,
            settings_schema::WebWritePolicy::RequiresElevation {
                reason: "sandbox credential handling affects host login isolation".to_string()
            }
        );
        let settings_schema::WidgetKind::Select { options } = &field.widget else {
            panic!("shared_credential must render as a select");
        };
        let options: Vec<(&str, &str)> = options
            .iter()
            .map(|o| (o.value.as_str(), o.label.as_str()))
            .collect();
        assert_eq!(
            options,
            [
                ("host_seed", "Seed from host login"),
                ("separate_login", "Separate sandbox login")
            ]
        );

        // (config.toml, parsed)
        for (toml_src, expected) in [
            ("", Some(SharedCredentialMode::HostSeed)),
            (
                "shared_credential = \"host_seed\"",
                Some(SharedCredentialMode::HostSeed),
            ),
            (
                "shared_credential = \"separate_login\"",
                Some(SharedCredentialMode::SeparateLogin),
            ),
            ("shared_credential = \"keychain\"", None),
        ] {
            let parsed = toml::from_str::<Config>(&format!("[sandbox]\n{toml_src}"))
                .ok()
                .map(|config| config.sandbox.shared_credential);
            assert_eq!(parsed, expected, "{toml_src:?}");
            let Some(mode) = parsed else { continue };
            let mut config = Config::default();
            config.sandbox.shared_credential = mode;
            let round_tripped: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(
                round_tripped.sandbox.shared_credential, mode,
                "{toml_src:?}"
            );
        }
    }

    /// Every accessor on `AcpAgentDefaults` treats a blank string as unset, and
    /// the per-model effort wins over the flat one only when it has a value.
    #[test]
    fn acp_defaults_read_blank_values_as_unset() {
        let mut defaults = AcpAgentDefaults::default();
        assert_eq!(defaults.mode(), None);
        assert_eq!(defaults.model(), None);
        for blank in [Some(String::new()), None] {
            defaults.mode.clone_from(&blank);
            defaults.model.clone_from(&blank);
            assert_eq!(defaults.mode(), None);
            assert_eq!(defaults.model(), None);
        }
        defaults.mode = Some("plan".to_string());
        defaults.model = Some("openai/gpt-5.5".to_string());
        assert_eq!(defaults.mode().as_deref(), Some("plan"));
        assert_eq!(defaults.model().as_deref(), Some("openai/gpt-5.5"));

        defaults.effort = Some("low".to_string());
        defaults
            .effort_by_model
            .insert("gpt-5".to_string(), "high".to_string());
        assert_eq!(
            defaults.effort_for_model(Some("gpt-5")).as_deref(),
            Some("high")
        );
        for model in [Some("other"), None] {
            assert_eq!(defaults.effort_for_model(model).as_deref(), Some("low"));
        }
        defaults
            .effort_by_model
            .insert("gpt-5".to_string(), String::new());
        assert_eq!(
            defaults.effort_for_model(Some("gpt-5")).as_deref(),
            Some("low")
        );
    }

    /// An Agent's own opt-in opens Structured view; every other Agent keeps the
    /// profile-wide setting, and `off` keeps Structured view hidden.
    #[test]
    fn acp_agent_default_view_outranks_the_profile_view() {
        use super::AutoView;
        let mut config = AcpConfig::default();
        assert!(
            !config.starts_structured_for("omp", AutoView::Terminal),
            "auto is terminal in the terminal app"
        );
        assert!(
            config.starts_structured_for("omp", AutoView::Structured),
            "auto is structured in the web dashboard"
        );
        config.structured_view_agents = vec![" omp ".to_string()];
        assert!(
            config.starts_structured_for("omp", AutoView::Terminal),
            "opted in"
        );
        assert!(
            !config.starts_structured_for("claude", AutoView::Terminal),
            "not opted in"
        );

        config.structured_view = StructuredView::Structured;
        assert!(
            config.starts_structured_for("claude", AutoView::Terminal),
            "profile-wide default"
        );
        config.structured_view = StructuredView::Terminal;
        assert!(
            config.starts_structured_for("omp", AutoView::Terminal),
            "the Agent still wins"
        );

        config.structured_view = StructuredView::Off;
        assert!(
            !config.starts_structured_for("omp", AutoView::Terminal),
            "off offers no view"
        );
    }

    /// A pin needs both the flag and a non-blank model; a plain default is not
    /// one, and an agent with no entry is not pinned either.
    #[test]
    fn acp_pinned_model_needs_the_flag_and_a_model() {
        let mut defaults = AcpAgentDefaults {
            model: Some("openai/gpt-5.5".to_string()),
            ..Default::default()
        };
        assert_eq!(defaults.pinned_model(), None);
        defaults.pin_model = true;
        assert_eq!(defaults.pinned_model().as_deref(), Some("openai/gpt-5.5"));
        for blank in [Some(String::new()), None] {
            defaults.model = blank;
            assert_eq!(defaults.pinned_model(), None);
        }

        let mut config = AcpConfig::default();
        config.acp_defaults.insert(
            "opencode".to_string(),
            AcpAgentDefaults {
                model: Some("openai/gpt-5.5".to_string()),
                ..Default::default()
            },
        );
        config.acp_defaults.insert(
            "claude".to_string(),
            AcpAgentDefaults {
                model: Some("claude-x".to_string()),
                pin_model: true,
                ..Default::default()
            },
        );
        assert_eq!(config.pinned_model_for("opencode"), None);
        assert_eq!(
            config.pinned_model_for("claude").as_deref(),
            Some("claude-x")
        );
        assert_eq!(config.pinned_model_for("gemini"), None);
    }

    /// The legacy `claude-code` key prefers its own non-empty entry and only
    /// falls back to `claude` when it has none.
    #[test]
    fn acp_defaults_claude_code_alias_prefers_its_own_entry() {
        let entry = |model: Option<&str>| AcpAgentDefaults {
            model: model.map(str::to_string),
            pin_model: model.is_some(),
            ..Default::default()
        };
        // The key is where a write for `claude-code` lands, so it reads back.
        type Entries<'a> = &'a [(&'a str, Option<&'a str>)];
        let cases: [(Entries, Option<&str>, &str); 5] = [
            (&[("claude", Some("canon"))], Some("canon"), "claude"),
            (
                &[("claude-code", Some("alias"))],
                Some("alias"),
                "claude-code",
            ),
            (
                &[("claude", Some("canon")), ("claude-code", Some("alias"))],
                Some("alias"),
                "claude-code",
            ),
            (
                &[("claude", Some("canon")), ("claude-code", None)],
                Some("canon"),
                "claude",
            ),
            (&[], None, "claude-code"),
        ];
        for (entries, want, key) in cases {
            let mut config = AcpConfig::default();
            for (key, model) in entries {
                config.acp_defaults.insert(key.to_string(), entry(*model));
            }
            assert_eq!(
                config
                    .acp_defaults_for("claude-code")
                    .and_then(|d| d.model.as_deref()),
                want,
                "{entries:?}"
            );
            assert_eq!(
                config.pinned_model_for("claude-code").as_deref(),
                want,
                "{entries:?}"
            );
            assert_eq!(
                config.acp_defaults_key_for("claude-code"),
                key,
                "{entries:?}"
            );
            assert_eq!(config.acp_defaults_key_for("codex"), "codex", "{entries:?}");
        }
    }

    /// Spawn resolution precedence: a pin replaces the request, an explicit
    /// request otherwise beats the configured default, blank values on either
    /// side are unset, and the per-model effort is keyed on the model that
    /// actually resolved (after trimming), not on the one that was asked for.
    #[test]
    fn resolve_spawn_model_effort_precedence() {
        fn defaults(
            model: Option<&str>,
            effort: Option<&str>,
            pin_model: bool,
            by_model: &[(&str, &str)],
        ) -> AcpAgentDefaults {
            AcpAgentDefaults {
                model: model.map(str::to_string),
                effort: effort.map(str::to_string),
                pin_model,
                effort_by_model: by_model
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                ..Default::default()
            }
        }

        let flat = defaults(Some("def"), Some("lo"), false, &[]);
        let keyed = defaults(Some("def"), Some("lo"), false, &[("def", "hi")]);
        let bare = defaults(None, Some("lo"), false, &[("def", "hi")]);
        let blank_pin = defaults(Some(" \t\n"), None, true, &[("req", "hi")]);
        let pinned = defaults(Some("def"), Some("lo"), true, &[("def", "hi")]);

        // (defaults, requested model, requested effort, resolved model, resolved effort)
        type Case<'a> = (
            Option<&'a AcpAgentDefaults>,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
        );
        let cases: &[Case] = &[
            (
                Some(&flat),
                Some("req"),
                Some("hi"),
                Some("req"),
                Some("hi"),
            ),
            (Some(&flat), None, None, Some("def"), Some("lo")),
            (Some(&flat), Some("  "), Some(""), Some("def"), Some("lo")),
            (Some(&keyed), None, None, Some("def"), Some("hi")),
            (Some(&keyed), Some("req"), None, Some("req"), Some("lo")),
            (Some(&keyed), None, Some("med"), Some("def"), Some("med")),
            (
                Some(&bare),
                Some(" def "),
                Some(" hi "),
                Some("def"),
                Some("hi"),
            ),
            (Some(&bare), Some(" def "), None, Some("def"), Some("hi")),
            (None, None, None, None, None),
            (Some(&blank_pin), Some("req"), None, Some("req"), Some("hi")),
            (Some(&blank_pin), None, None, None, None),
            (Some(&pinned), Some("req"), None, Some("def"), Some("hi")),
            (
                Some(&pinned),
                Some("req"),
                Some("med"),
                Some("def"),
                Some("med"),
            ),
            (Some(&pinned), None, None, Some("def"), Some("hi")),
        ];

        for (defaults, model, effort, want_model, want_effort) in cases {
            let resolved = resolve_spawn_model_effort(
                *defaults,
                model.map(str::to_string),
                effort.map(str::to_string),
            );
            assert_eq!(
                (resolved.0.as_deref(), resolved.1.as_deref()),
                (*want_model, *want_effort),
                "model={model:?} effort={effort:?}"
            );
        }
    }

    #[test]
    fn test_default_on_guards_absent_from_toml_default_on() {
        // An older config.toml with no key for a default-on guard must
        // deserialize to the enabled default, not false. A plain
        // `#[serde(default)]` would give `bool::default()` here and silently
        // strand every pre-existing config on the old behavior.
        let session: SessionConfig = toml::from_str("").unwrap();
        // Default-on so existing users get the accidental-exit guard (#1569).
        assert!(SessionConfig::default().confirm_before_quit);
        assert!(session.confirm_before_quit, "confirm_before_quit (#1569)");
        assert!(session.confirm_delete, "confirm_delete (#3364)");
        assert!(session.host_tab_title, "host_tab_title (#3444)");
    }

    #[test]
    fn narrow_breakpoint_defaults_to_80_when_omitted() {
        let session: SessionConfig = toml::from_str("").unwrap();
        assert_eq!(session.narrow_breakpoint, 80);
        assert_eq!(SessionConfig::default().narrow_breakpoint, 80);
    }

    /// A non-empty `agent_command_override` wins, an empty one falls through to
    /// `custom_agents`, and a tool neither names resolves to nothing.
    #[test]
    fn resolve_tool_command_precedence() {
        // (override, custom_agents entry, resolved command)
        let cases = [
            (Some("override-cmd"), Some("custom-cmd"), "override-cmd"),
            (None, Some("ssh -t host claude"), "ssh -t host claude"),
            (Some(""), Some("custom-cmd"), "custom-cmd"),
            (None, None, ""),
        ];
        for (override_cmd, custom, expected) in cases {
            let mut config = SessionConfig::default();
            if let Some(value) = override_cmd {
                config
                    .agent_command_override
                    .insert("my-agent".to_string(), value.to_string());
            }
            if let Some(value) = custom {
                config
                    .custom_agents
                    .insert("my-agent".to_string(), value.to_string());
            }
            assert_eq!(
                config.resolve_tool_command("my-agent"),
                expected,
                "override={override_cmd:?} custom={custom:?}"
            );
        }
    }

    #[test]
    fn test_agent_config_dir_for_resolves_only_usable_paths() {
        let home = std::path::Path::new("/home/me");
        let mut config = SessionConfig::default();
        for (value, expected) in [
            ("~/.claude-personal", Some("/home/me/.claude-personal")),
            ("~", Some("/home/me")),
            ("/opt/claude", Some("/opt/claude")),
            // A relative path would resolve against AoE's working directory,
            // and an empty one against nothing at all. `~bob` is another
            // user's home, which nothing here expands.
            (".claude-personal", None),
            ("~bob/.claude", None),
            ("", None),
        ] {
            config
                .agent_config_dir
                .insert("my-agent".to_string(), value.to_string());
            assert_eq!(
                config.agent_config_dir_for("my-agent", home),
                expected.map(PathBuf::from),
                "value: {value:?}"
            );
            // What the warning and the settings editor accept must be what
            // resolution keeps, or a value is dropped without a word.
            assert_eq!(
                is_resolvable_agent_config_dir(value),
                expected.is_some(),
                "value: {value:?}"
            );
        }
        assert_eq!(config.agent_config_dir_for("other-agent", home), None);
    }

    /// Both duration validators bound their input, and every snooze preset the
    /// TUI dialog offers (1-6h, 24h, 1 week) passes the one behind the API.
    #[test]
    fn duration_validators_bound_their_inputs() {
        assert_eq!(SessionConfig::default().snooze_duration_minutes, 30);

        for minutes in [1u64, 30, 60, 120, 180, 240, 300, 360, 1440, 7 * 1440] {
            assert!(validate_snooze_duration(minutes).is_ok(), "{minutes} min");
        }
        assert!(validate_snooze_duration(0).is_err());
        assert!(validate_snooze_duration(SNOOZE_MAX_MINUTES + 1).is_err());

        for secs in [0, 3600, u32::MAX as u64] {
            assert!(validate_auto_stop_idle_secs(secs).is_ok(), "{secs}s");
        }
        assert!(validate_auto_stop_idle_secs(u32::MAX as u64 + 1).is_err());
    }

    // Tests for the config.toml / state.toml split and update_config /
    // update_app_state (#2306-adjacent: long-running-process clobber fix).

    /// App state lives in state.toml alone: `update_config` never writes an
    /// `[app_state]` table into config.toml, and `Config::load` picks the
    /// state up from state.toml.
    /// With no state.toml, app state defaults rather than falling back to an
    /// `[app_state]` table an older build left in config.toml.
    /// config.toml and state.toml are each read fresh under a lock, so an
    /// external process's edit to an unrelated field survives (#2821).
    #[test]
    #[serial_test::serial]
    fn update_config_and_app_state_preserve_concurrent_external_edits() {
        let _guard = crate::session::test_support::isolate_app_dir();

        update_config(|c| c.default_profile = "a1".to_string()).unwrap();
        let mut external = Config::load().unwrap();
        external.session.confirm_delete = false;
        let table = toml::Table::try_from(&external).unwrap();
        super::super::atomic_write(
            &config_path().unwrap(),
            toml::to_string_pretty(&table).unwrap().as_bytes(),
        )
        .unwrap();
        update_config(|c| c.default_profile = "a2".to_string()).unwrap();
        let config = Config::load().unwrap();
        assert_eq!(config.default_profile, "a2");
        assert!(
            !config.session.confirm_delete,
            "config.toml external edit lost"
        );

        update_app_state(|s| s.has_seen_welcome = true).unwrap();
        let mut external = AppStateConfig::load().unwrap();
        external.last_seen_version = Some("1.0.0".to_string());
        let table = toml::Table::try_from(&external).unwrap();
        super::super::atomic_write(
            &state_path().unwrap(),
            toml::to_string_pretty(&table).unwrap().as_bytes(),
        )
        .unwrap();
        update_app_state(|s| s.has_seen_welcome = false).unwrap();
        let state = AppStateConfig::load().unwrap();
        assert!(!state.has_seen_welcome);
        assert_eq!(
            state.last_seen_version.as_deref(),
            Some("1.0.0"),
            "state.toml external edit lost"
        );
    }

    #[test]
    #[serial_test::serial]
    fn config_load_memoizes_each_file_and_never_caches_errors() {
        use crate::session::test_support::{isolate_app_dir, write_aged};
        type Read = fn(&Config) -> String;
        let files: [(fn() -> Result<PathBuf>, &str, Read); 2] = [
            (config_path, "default_profile", |c| {
                c.default_profile.clone()
            }),
            (state_path, "last_seen_version", |c| {
                c.app_state.last_seen_version.clone().unwrap_or_default()
            }),
        ];
        let parses = || LOAD_PARSES.with(|n| n.get());
        for (path, key, read) in files {
            let _home = isolate_app_dir();
            write_aged(&config_path().unwrap(), "default_profile = \"base\"\n", 60);
            write_aged(&state_path().unwrap(), "last_seen_version = \"base\"\n", 60);
            let target = path().unwrap();
            let value = |value: &str| format!("{key} = \"{value}\"\n");
            let loaded = || read(&Config::load().unwrap());

            write_aged(&target, &value("one"), 61);
            let before = parses();
            assert_eq!([loaded(), loaded()], ["one", "one"], "{key}");
            assert_eq!(parses() - before, 1, "{key}: unchanged files parse once");

            std::fs::write(&target, value("two")).unwrap();
            assert_eq!(loaded(), "two", "{key}: in-place edit right after a read");

            write_aged(&target, &format!("{key} = [broken\n"), 62);
            assert!(Config::load().is_err() && Config::load().is_err(), "{key}");
            write_aged(&target, &value("one"), 63);
            assert_eq!(loaded(), "one", "{key}: fix seen");

            write_aged(&target, &value("two"), -60);
            let before = parses();
            assert_eq!([loaded(), loaded()], ["two", "two"], "{key}");
            assert_eq!(
                parses() - before,
                2,
                "{key}: an unsettled file parses every call"
            );
        }
    }

    /// Missing Web entries mean enabled. Refuse effective state changes atomically,
    /// without blocking unrelated writes or writes that preserve that state.
    #[test]
    #[serial_test::serial]
    fn web_plugin_changes_do_not_cross_lifecycle_transactions() {
        let _home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _web = crate::plugin::registry::WebRegistered::register();
        crate::plugin::reload_registry();
        for initial in [None, Some(false)] {
            update_config(|config| match initial {
                Some(enabled) => {
                    config.plugins.entry("aoe.web".into()).or_default().enabled = enabled;
                }
                None => {
                    config.plugins.remove("aoe.web");
                }
            })
            .unwrap();
            let before = std::fs::read(config_path().unwrap()).unwrap();
            let transaction = crate::daemon::lifecycle::Transaction::acquire_blocking_for(
                std::time::Duration::ZERO,
            )
            .unwrap();
            let enabled = initial.unwrap_or(true);
            let result = update_config(|config| {
                config.plugins.entry("aoe.web".into()).or_default().enabled = !enabled;
                config.session.confirm_delete = !config.session.confirm_delete;
            });
            assert!(result.is_err());
            assert_eq!(std::fs::read(config_path().unwrap()).unwrap(), before);
            let minutes = if enabled { 47 } else { 48 };
            update_config(|config| {
                config.plugins.entry("aoe.web".into()).or_default().enabled = enabled;
                config.session.snooze_duration_minutes = minutes;
            })
            .unwrap();
            assert_eq!(
                Config::load().unwrap().session.snooze_duration_minutes,
                minutes,
            );
            drop(transaction);
            update_config(|config| {
                config.plugins.entry("aoe.web".into()).or_default().enabled = !enabled;
            })
            .unwrap();
            assert_eq!(Config::load().unwrap().plugins["aoe.web"].enabled, !enabled);
        }
    }

    #[test]
    #[serial_test::serial]
    fn update_config_and_app_state_concurrent_increments_lose_no_updates() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let n_threads = 16usize;
        update_config(|c| c.session.snooze_duration_minutes = 1).unwrap();
        update_app_state(|s| s.home_list_width = Some(0)).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..n_threads {
                scope.spawn(|| {
                    update_config(|c| c.session.snooze_duration_minutes += 1).unwrap();
                });
                scope.spawn(|| {
                    update_app_state(|s| {
                        s.home_list_width = Some(s.home_list_width.unwrap_or(0) + 1);
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(
            Config::load().unwrap().session.snooze_duration_minutes as usize,
            1 + n_threads,
            "config.toml increment lost"
        );
        assert_eq!(
            AppStateConfig::load().unwrap().home_list_width,
            Some(n_threads as u16),
            "state.toml increment lost"
        );
    }

    /// App state lives in state.toml alone: `update_config` never writes an
    /// `[app_state]` table into config.toml, and `Config::load` neither falls
    /// back to one an older build left there nor misses state.toml (#2821).
    #[test]
    #[serial_test::serial]
    fn app_state_lives_in_state_toml_not_config_toml() {
        let _guard = crate::session::test_support::isolate_app_dir();

        fs::create_dir_all(get_app_dir().unwrap()).unwrap();
        fs::write(
            config_path().unwrap(),
            "[app_state]\nhas_seen_welcome = true\n",
        )
        .unwrap();
        assert!(!Config::load().unwrap().app_state.has_seen_welcome);

        update_config(|config| {
            config.app_state.has_seen_welcome = true;
            config.default_profile = "x".to_string();
        })
        .unwrap();
        let raw = fs::read_to_string(config_path().unwrap()).unwrap();
        let table: toml::Table = raw.parse().unwrap();
        assert!(!table.contains_key("app_state"), "config.toml: {raw}");

        update_app_state(|state| state.has_seen_welcome = true).unwrap();
        assert!(Config::load().unwrap().app_state.has_seen_welcome);
    }

    /// Removed sorts and groupings read as unpicked, so Config loads before v068 rewrites them.
    #[test]
    fn removed_sort_and_grouping_values_load_as_unpicked() {
        for (sort, group) in [
            ("oldest", "manual"),
            ("oldest", "org"),
            ("attention", "status"),
            ("a_z", "org"),
            ("z_a", "status"),
        ] {
            let state: AppStateConfig = toml::from_str(&format!(
                "sort_order = \"{sort}\"\ngroup_by = \"{group}\"\nhas_seen_welcome = true\n"
            ))
            .unwrap();
            assert_eq!(
                (state.sort_order, state.group_by),
                (None, None),
                "{sort}/{group}"
            );
            assert!(state.has_seen_welcome);
        }
        let state: AppStateConfig =
            toml::from_str("sort_order = \"name\"\ngroup_by = \"group\"\n").unwrap();
        assert_eq!(state.sort_order, Some(SortOrder::Name));
        assert_eq!(state.group_by, Some(GroupByMode::Group));
        let state: AppStateConfig = toml::from_str("sort_order = \"newest\"\n").unwrap();
        assert_eq!(state.sort_order, Some(SortOrder::Newest));
        let state: AppStateConfig = toml::from_str("sort_order = \"last_activity\"\n").unwrap();
        assert_eq!(state.sort_order, Some(SortOrder::LastActivity));
    }

    /// A blank or absent `default_image` is the automatic image; a request
    /// (CLI flag, dialog, API) beats the config, and a profile value beats the
    /// global one. A profile's blank value opts back into automatic.
    #[test]
    fn sandbox_image_resolution_and_profile_precedence() {
        let automatic = crate::containers::sandbox_image::automatic_sandbox_image();
        let sandbox = |image: Option<&str>| SandboxConfig {
            default_image: image.map(str::to_string),
            ..SandboxConfig::default()
        };
        for (configured, requested, expected) in [
            (None, None, automatic),
            (Some(""), None, automatic),
            (Some("  "), None, automatic),
            (Some(" my/img:1 "), None, "my/img:1"),
            (Some("my/img:1"), Some("flag/img:2"), "flag/img:2"),
            (Some("my/img:1"), Some(" "), "my/img:1"),
            (None, Some(""), automatic),
        ] {
            assert_eq!(
                sandbox(configured).resolve_image(requested),
                expected,
                "{configured:?} {requested:?}"
            );
        }

        for (configured, image, expected) in [
            (None, automatic, true),
            (Some(" "), automatic, true),
            (Some(automatic), automatic, false),
            (None, "my/img:1", false),
        ] {
            assert_eq!(
                sandbox(configured).picks_automatic_image(image),
                expected,
                "{configured:?} {image:?}"
            );
        }

        for (global, profile, expected) in [
            (None, serde_json::json!({}), automatic),
            (Some("global/img:1"), serde_json::json!({}), "global/img:1"),
            (
                None,
                serde_json::json!({"sandbox": {"default_image": "profile/img:1"}}),
                "profile/img:1",
            ),
            (
                Some("global/img:1"),
                serde_json::json!({"sandbox": {"default_image": "profile/img:1"}}),
                "profile/img:1",
            ),
            (
                Some("global/img:1"),
                serde_json::json!({"sandbox": {"default_image": ""}}),
                automatic,
            ),
        ] {
            let config = Config {
                sandbox: sandbox(global),
                ..Config::default()
            };
            let overrides: profile_config::ProfileConfig =
                serde_json::from_value(profile.clone()).unwrap();
            assert_eq!(
                profile_config::merge_configs(config, &overrides)
                    .sandbox
                    .effective_image(),
                expected,
                "{global:?} {profile}"
            );
        }
    }

    /// The settings API, profile merge and `config.toml` all see an automatic
    /// image as an absent key, never as the tag or null.
    #[test]
    fn automatic_image_serializes_as_an_absent_key() {
        let json = serde_json::to_value(SandboxConfig::default()).unwrap();
        assert!(json.get("default_image").is_none(), "{json}");
        let toml = toml::Table::try_from(SandboxConfig::default()).unwrap();
        assert!(!toml.contains_key("default_image"), "{toml}");

        let custom = SandboxConfig {
            default_image: Some("my/img:1".into()),
            ..SandboxConfig::default()
        };
        assert_eq!(
            serde_json::to_value(custom).unwrap()["default_image"],
            serde_json::json!("my/img:1")
        );
    }

    /// Saving any setting must not write the automatic image back, or the
    /// first save would pin the tag of the build that wrote it.
    #[test]
    #[serial_test::serial]
    fn saving_config_leaves_the_automatic_image_unset() {
        let _guard = crate::session::test_support::isolate_app_dir();
        fs::create_dir_all(get_app_dir().unwrap()).unwrap();
        let saved_image = || {
            let raw = fs::read_to_string(config_path().unwrap()).unwrap();
            let table: toml::Table = raw.parse().unwrap();
            table
                .get("sandbox")
                .and_then(|sandbox| sandbox.get("default_image"))
                .map(|image| image.as_str().unwrap().to_string())
        };

        update_config(|config| config.default_profile = "x".to_string()).unwrap();
        assert_eq!(saved_image(), None);

        update_config(|config| config.sandbox.default_image = Some("my/img:1".into())).unwrap();
        assert_eq!(saved_image().as_deref(), Some("my/img:1"));
        update_config(|config| config.sandbox.default_image = None).unwrap();
        assert_eq!(saved_image(), None);
    }

    #[test]
    #[serial_test::serial]
    fn enforce_sandbox_reads_only_sandbox_required() {
        let _guard = crate::session::test_support::isolate_app_dir();
        fs::create_dir_all(get_app_dir().unwrap()).unwrap();
        fs::write(state_path().unwrap(), "not toml").unwrap();
        let broken_port = "[serve]\nport = \"x\"\n";
        for (config, expected) in [
            (broken_port.to_string(), Ok(())),
            (
                format!("{broken_port}[sandbox]\nrequired = true\n"),
                Err(true),
            ),
            ("[sandbox]\nrequired = \"yes\"\n".to_string(), Err(false)),
            ("not toml".to_string(), Err(false)),
        ] {
            fs::write(config_path().unwrap(), &config).unwrap();
            let refused = enforce_sandbox(false).map_err(|e| e.is::<SandboxRequired>());
            assert_eq!(refused, expected, "{config}");
            assert!(enforce_sandbox(true).is_ok(), "{config}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn mcp_toggles_survive_load_and_save() {
        let _guard = crate::session::test_support::isolate_app_dir();
        fs::create_dir_all(get_app_dir().unwrap()).unwrap();
        fs::write(
            config_path().unwrap(),
            "[mcp.toggles]\ndocs = false\n\"plugin:acme.tools/docs\" = false\n",
        )
        .unwrap();
        let expected: crate::session::mcp::mcp_toggle::McpToggles = [
            ("docs".to_string(), false),
            ("plugin:acme.tools/docs".to_string(), false),
        ]
        .into();

        update_config(|config| config.default_profile = "x".to_string()).unwrap();
        assert_eq!(Config::load().unwrap().mcp.toggles, expected);

        update_config(|config| config.mcp.toggles.clear()).unwrap();
        let raw: toml::Table = fs::read_to_string(config_path().unwrap())
            .unwrap()
            .parse()
            .unwrap();
        assert!(!raw["mcp"].as_table().unwrap().contains_key("toggles"));
    }

    #[test]
    #[serial_test::serial]
    fn config_revision_moves_when_state_loadability_changes() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let path = state_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        super::super::atomic_write(&path, b"last_seen_version = \"1\"\n").unwrap();
        let start = config_revision();
        super::super::atomic_write(&path, b"[broken\n").unwrap();
        assert!(config_revision() > start);
        let corrupt = config_revision();
        super::super::atomic_write(&path, b"last_seen_version = \"2\"\n").unwrap();
        assert!(config_revision() > corrupt);
        let repaired = config_revision();
        super::super::atomic_write(&path, b"last_seen_version = \"3\"\n").unwrap();
        assert_eq!(config_revision(), repaired);
    }

    #[test]
    fn systemd_settings_defaults() {
        let cfg = Config::default();
        assert!(cfg.systemd.enabled);
        assert_eq!(
            cfg.systemd.slice,
            "background-aoe-{profile}-{session}.slice"
        );
        assert!(cfg.systemd.survive_daemon_restart);
        assert_eq!(cfg.systemd.memory_max, None);
        assert_eq!(cfg.systemd.tasks_max, 0);
    }
}
