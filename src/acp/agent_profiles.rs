//! Server-side per-agent capability and naming profiles.

use aoe_daemon_client::{
    AgentProfileWire, FreeTextOptionsWire, SignInWire, SpecialTitlesWire, StartupErrorHintWire,
    WIRE_VERSION,
};
use aoe_plugin_api::agent_integration::{
    parse_tool_template, AgentStartupBannerDeclaration, AgentToolPresentationDeclaration,
    AgentToolRole, ToolTemplateFormat, ToolTemplatePart, TOOL_PRESENTATION_CHIPS_MAX,
    TOOL_PRESENTATION_CHIP_MAX, TOOL_PRESENTATION_PRIMARY_MAX,
};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::acp::resolved_agent::Provenance;

/// Option labels that ask for typed text, and the marker of the highlighted option.
#[derive(Debug, Clone, Default)]
pub struct FreeTextOptions {
    pub selected: String,
    pub labels: Vec<String>,
}

/// Tool names routed to each tool card when `tool.kind` does not indicate it.
#[derive(Debug, Clone, Default)]
pub struct CardAliases {
    pub execute: Vec<String>,
    pub read: Vec<String>,
    pub edit: Vec<String>,
    pub delete: Vec<String>,
    pub search: Vec<String>,
    pub fetch: Vec<String>,
    pub think: Vec<String>,
}

/// Exact titles that select the specialised cards.
#[derive(Debug, Clone, Default)]
pub struct SpecialTitles {
    pub skill_names: Vec<String>,
    pub workflow_names: Vec<String>,
}

/// Card headers by exact tool title.
pub type ToolPresentations = BTreeMap<String, AgentToolPresentationDeclaration>;

/// The header `presentations` declares for `title`: the primary text is the first template
/// that fully resolves, else the first string among `primary_args`, else the fallback.
/// Core's and a plugin's tables both go through here.
pub fn tool_presentation(
    presentations: &ToolPresentations,
    title: &str,
    raw_input: Option<&serde_json::Value>,
) -> Option<crate::acp::state::ToolPresentation> {
    let decl = presentations.get(title)?;
    let clean = |text: &str, max: usize| -> String {
        text.chars().filter(|c| !c.is_control()).take(max).collect()
    };
    let primary = decl
        .primary_templates
        .iter()
        .find_map(|t| render_template(t, raw_input))
        .or_else(|| {
            decl.primary_args.iter().find_map(|arg| {
                let text = raw_input?.get(arg)?.as_str()?.trim();
                (!text.is_empty()).then(|| text.to_string())
            })
        })
        .or_else(|| decl.fallback_primary.clone())
        .map(|text| clean(&text, TOOL_PRESENTATION_PRIMARY_MAX));
    let chips = decl
        .chips
        .iter()
        .cloned()
        .chain(
            decl.chip_templates
                .iter()
                .filter_map(|t| render_template(t, raw_input))
                .map(|chip| clean(&chip, TOOL_PRESENTATION_CHIP_MAX)),
        )
        .take(TOOL_PRESENTATION_CHIPS_MAX)
        .collect();
    Some(crate::acp::state::ToolPresentation {
        icon: decl.icon.clone(),
        label: decl.label.clone(),
        primary,
        chips,
        role: decl.role.map(Into::into),
        omit_args: decl.omit_args.clone(),
        synthesized: true,
    })
}

/// `template` filled from `input`, or `None` when it is malformed or a placeholder does not
/// resolve.
fn render_template(template: &str, input: Option<&serde_json::Value>) -> Option<String> {
    let mut out = String::new();
    for part in parse_tool_template(template)? {
        let (name, format) = match part {
            ToolTemplatePart::Text(text) => {
                out.push_str(text);
                continue;
            }
            ToolTemplatePart::Arg { name, format } => (name, format),
        };
        let value = input?.get(name)?;
        match format {
            ToolTemplateFormat::Text => {
                let text = value.as_str()?.trim();
                if text.is_empty() {
                    return None;
                }
                out.push_str(text);
            }
            ToolTemplateFormat::Duration => out.push_str(&format_duration(value.as_f64()?)),
            ToolTemplateFormat::DurationMs => {
                out.push_str(&format_duration(value.as_f64()? / 1000.0));
            }
            ToolTemplateFormat::Flag => {
                (value.as_bool() == Some(true)).then_some(())?;
                out.push_str(name);
            }
        }
    }
    Some(out)
}

/// Whole seconds as at most two units, such as `5m`, `3m 14s` or `2h 1m`.
fn format_duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let pair = |whole: u64, unit: &str, rem: u64, rem_unit: &str| {
        if rem == 0 {
            format!("{whole}{unit}")
        } else {
            format!("{whole}{unit} {rem}{rem_unit}")
        }
    };
    let (m, h) = (s / 60, s / 3600);
    if s < 60 {
        format!("{s}s")
    } else if m < 60 {
        pair(m, "m", s % 60, "s")
    } else if h < 24 {
        pair(h, "h", m % 60, "m")
    } else {
        pair(h / 24, "d", h % 24, "h")
    }
}

/// The fields the daemon executes prompts with, and that clients get with the same values.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Execution {
    /// Slash commands that reset the conversation.
    pub clear_aliases: Vec<String>,
    /// Slash commands that compact the conversation.
    pub compact_aliases: Vec<String>,
    pub clear_requires_driven_reset: bool,
    /// ACP session-mode id that means "bypass all permission prompts"
    /// (the wizard's "Auto-approve" / profile `yolo_mode_default`).
    pub yolo_mode_id: Option<String>,
    /// May fall back to Claude's mode taxonomy when the agent advertises no modes.
    pub legacy_mode_fallback: bool,
    /// Card headers for calls whose envelope carries none. Pinned with the worker, so a
    /// reattach draws the same headers.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_presentations: ToolPresentations,
    /// The worker was launched through the agent's own valid `agent_acp_cmd`. Not sent to
    /// clients; it decides whether `live_execution` reads the configured reset alias.
    pub own_command: bool,
    /// What the worker was launched as. Not sent to clients; unset except on a launch, and
    /// in records from before it was stored.
    /// Not `launched`: a record under that key can hold a bare row id, which this type
    /// cannot read, and the record must still load.
    #[serde(rename = "executor", skip_serializing_if = "Option::is_none")]
    pub launched: Option<Launched>,
    /// Immutable user-facing identity captured from the admitted launch. Older workers carry
    /// no presentation; current configuration cannot establish what they were called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<Presentation>,
}

/// The identity shown for a worker, independent of the adapter that executes its prompts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Presentation {
    pub agent: String,
    pub display_name: String,
}

impl Presentation {
    /// Capture the selected identity while its launch registry and configuration are admitted.
    pub fn of(
        registry: &crate::acp::AgentRegistry,
        session: &crate::session::config::SessionConfig,
        agent: &str,
    ) -> Self {
        Self {
            agent: agent.to_string(),
            display_name: registry.display_name(agent, session).into_owned(),
        }
    }
}

/// What a worker runs: a registry row's adapter, or the user's own command or wrapper.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Launched {
    /// `source` tells a built-in adapter from a plugin row that later took over its id.
    Row {
        id: String,
        source: crate::acp::resolved_agent::AcpAgentSource,
        /// The name at launch. `None` in a record from before it was stored.
        display_name: Option<String>,
    },
    OwnCommand,
}

impl Launched {
    /// What a launch of `agent` runs under `session`.
    pub fn of(
        registry: &crate::acp::AgentRegistry,
        session: &crate::session::config::SessionConfig,
        agent: &str,
    ) -> Self {
        let wrapper = registry.builtin_row(agent).is_none()
            && registry
                .inherited_base(agent, &session.agent_detect_as)
                .is_some();
        registry
            .launched_row(agent, session)
            .filter(|_| !wrapper)
            .map_or(Self::OwnCommand, |row| Self::Row {
                id: row.id.clone(),
                source: row.source.clone(),
                display_name: Some(row.display_name.clone()),
            })
    }

    /// The name a row was launched under, which outlives the row.
    pub fn display_name(&self) -> Option<&str> {
        match self {
            Self::Row { display_name, .. } => display_name.as_deref(),
            Self::OwnCommand => None,
        }
    }

    /// Whether both run the same thing, whatever it was called.
    pub fn same_adapter(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Row { id, source, .. },
                Self::Row {
                    id: other_id,
                    source: other_source,
                    ..
                },
            ) => id == other_id && source == other_source,
            _ => self == other,
        }
    }
}

impl Execution {
    /// True when `text` matches any clear-conversation alias, tolerating surrounding whitespace
    /// and a trailing argument cluster.
    pub fn is_clear_command(&self, text: &str) -> bool {
        matches_alias(&self.clear_aliases, text)
    }

    pub fn drives_reset(&self, text: &str) -> bool {
        self.clear_requires_driven_reset && self.is_clear_command(text)
    }

    /// Same matching for the compact-conversation aliases.
    pub fn is_compact_command(&self, text: &str) -> bool {
        matches_alias(&self.compact_aliases, text)
    }

    /// Commands that must run as their own turn, never steered into a
    /// running one or batched with neighbouring prompts.
    pub fn is_solo_command(&self, text: &str) -> bool {
        self.is_clear_command(text) || self.is_compact_command(text)
    }

    /// This execution where a clear alias drives a reset only when `core` drives it too.
    pub fn resets_only_as(mut self, core: &Self) -> Self {
        if self.clear_requires_driven_reset {
            self.clear_aliases.retain(|alias| core.drives_reset(alias));
        }
        self
    }

    /// This execution with each field `decl` sets replaced, where an empty alias list keeps the
    /// current one; `None` when a command would then both clear and compact.
    pub(super) fn merged(
        &self,
        decl: &aoe_plugin_api::agent_integration::AgentProfileDeclaration,
    ) -> Option<Self> {
        let mut merged = self.clone();
        merged.apply(decl);
        (!merged
            .clear_aliases
            .iter()
            .any(|alias| merged.compact_aliases.contains(alias)))
        .then_some(merged)
    }

    fn apply(&mut self, decl: &aoe_plugin_api::agent_integration::AgentProfileDeclaration) {
        if !decl.clear_aliases.is_empty() {
            self.clear_aliases = decl.clear_aliases.clone();
        }
        if !decl.compact_aliases.is_empty() {
            self.compact_aliases = decl.compact_aliases.clone();
        }
        if let Some(driven) = decl.clear_requires_driven_reset {
            self.clear_requires_driven_reset = driven;
        }
        if let Some(mode) = &decl.yolo_mode_id {
            self.yolo_mode_id = Some(mode.clone());
        }
        if let Some(fallback) = decl.legacy_mode_fallback {
            self.legacy_mode_fallback = fallback;
        }
    }
}

/// Per-agent server-side profile.
#[derive(Debug, Clone)]
pub struct AgentProfile {
    /// Registry key.
    pub key: String,
    /// `_meta.<namespace>.parentToolUseId` lookup order for subagent
    /// linkage.
    pub parent_meta_namespaces: Vec<String>,
    pub execution: Execution,
    /// When true, a `switch_mode` approval carries its `raw_input.plan`
    /// markdown for the plan viewer (Claude's ExitPlanMode shape).
    pub supports_exit_plan_mode: bool,
    /// When true, the server synthesises a `WakeupScheduled` event from
    /// a tool call titled `"ScheduleWakeup"`.
    pub supports_wakeup_tools: bool,
    /// When true, the agent emits keepalive progress pings for
    /// long-running tools under a derived id `<baseToolId>-heartbeat-<N>`
    /// (see `acp_client::is_heartbeat_tool_call_id`).
    pub emits_heartbeat_keepalives: bool,
    /// Native agent whose on-disk configuration carries conversation state.
    pub native_config_agent: Option<&'static str>,
    /// When true, the agent implements the ACP subagents RFD, so aoe declares
    /// the client capability and each subagent arrives as a child session.
    pub supports_subagents: bool,
    /// How the agent takes a minted MCP credential from its own process environment, so aoe
    /// can pass credentials by reference and keep the values off the command line. Verified
    /// for `claude-agent-acp` and `omp acp`; other agents get no credentials.
    pub mcp_env_refs: Option<crate::acp::mcp_rewrite::McpEnvRefs>,
    /// The adapter accepts `mcpServers` but never connects them, so withholding plugin
    /// entries loses nothing and needs no notice.
    pub ignores_mcp_servers: bool,
    /// The adapter loads the agent's own MCP config and reports a forwarded server that
    /// config already defines as a failed startup.
    pub loads_native_mcp_servers: bool,
    /// The agent may answer `session/load` before it finishes the replay, so what it sends
    /// before the first prompt still counts as history. Never sent to clients.
    pub replays_after_load: bool,
    /// The agent's todo tool is trusted, so title heuristics may render a todo card.
    pub todos: bool,
    /// The agent has a Skill tool, so title heuristics may render a skill card.
    pub skills: bool,
    /// `raw_name`s that launch an off-protocol subagent, matched case-sensitively.
    pub subagent_tool_names: Vec<String>,
    pub mcp_prefixes: Vec<String>,
    /// Joins the server and the tool in an MCP call's title; `None` leaves titles unparsed.
    pub mcp_title_separator: Option<String>,
    pub card_aliases: CardAliases,
    pub special_titles: SpecialTitles,
    /// Regex a tool path must match to be a memory file op.
    pub memory_path_regex: Option<String>,
    /// Declared by a plugin rather than built in.
    pub from_plugin: bool,
    /// The mobile terminal shows only the Monitor view for this agent.
    pub mobile_monitor_only: bool,
    /// Options that ask for typed text, for Clients to recognise on screen.
    pub free_text_options: Option<FreeTextOptions>,
    /// Without a reset time, the usage-limit banner quotes the agent's own status.
    pub use_agent_wording: bool,
    pub sign_in: Option<SignInWire>,
    pub startup_error_hints: Vec<StartupErrorHintWire>,
    /// The banner dropped from a terminal capture before auto-naming. Never sent to clients.
    pub startup_banner: Option<AgentStartupBannerDeclaration>,
    /// Shortest silent-orphan grace, for an agent that can work for minutes without reporting
    /// anything. Zero leaves the configured grace alone. Never sent to clients.
    pub silent_orphan_grace_floor: Duration,
    /// Tool updates carry `rawOutput.details.async`, the state of a background job the agent
    /// holds `session/prompt` open for. Never sent to clients.
    pub reports_background_jobs: bool,
    /// Core has reviewed the agent's mode taxonomy. Read only through
    /// [`SessionProfile::reviewed`], which also requires a trusted provenance.
    taxonomy_reviewed: bool,
}

fn matches_alias(aliases: &[impl AsRef<str>], text: &str) -> bool {
    let trimmed = text.trim();
    aliases.iter().any(|alias| {
        let alias = alias.as_ref();
        trimmed == alias
            || trimmed
                .strip_prefix(alias)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    })
}

impl AgentProfile {
    /// Read a parent tool-call id from an ACP `_meta` blob, trying each
    /// namespace this profile knows about.
    pub fn parent_tool_use_id_from_meta(
        &self,
        meta: &Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Option<String> {
        let map = meta.as_ref()?;
        for namespace in &self.parent_meta_namespaces {
            if let Some(v) = map
                .get(namespace.as_str())
                .and_then(|ns| ns.get("parentToolUseId"))
                .and_then(|v| v.as_str())
            {
                return Some(v.to_string());
            }
        }
        None
    }

    /// True iff the agent surfaces session-start memory recall through
    /// the tool channel with the `_meta.claudeCode.toolName` namespace
    /// claude-agent-acp adopted in v0.37.0 (upstream).
    pub fn supports_memory_recall_tool(&self) -> bool {
        self.parent_meta_namespaces
            .iter()
            .any(|ns| ns == "claudeCode")
    }
}

pub fn to_wire(profile: &AgentProfile) -> AgentProfileWire {
    let cards = &profile.card_aliases;
    let titles = &profile.special_titles;
    let execution = &profile.execution;
    AgentProfileWire {
        v: WIRE_VERSION,
        key: profile.key.clone(),
        parent_meta_namespaces: profile.parent_meta_namespaces.clone(),
        clear_aliases: execution.clear_aliases.clone(),
        compact_aliases: execution.compact_aliases.clone(),
        clear_requires_driven_reset: execution.clear_requires_driven_reset,
        supports_exit_plan_mode: profile.supports_exit_plan_mode,
        supports_wakeup_tools: profile.supports_wakeup_tools,
        emits_heartbeat_keepalives: profile.emits_heartbeat_keepalives,
        yolo_mode_id: execution.yolo_mode_id.clone(),
        supports_subagents: profile.supports_subagents,
        todos: profile.todos,
        skills: profile.skills,
        legacy_mode_fallback: execution.legacy_mode_fallback,
        subagent_tool_names: profile.subagent_tool_names.clone(),
        mcp_prefixes: profile.mcp_prefixes.clone(),
        mcp_title_separator: profile.mcp_title_separator.clone(),
        card_aliases: [
            ("execute", &cards.execute),
            ("read", &cards.read),
            ("edit", &cards.edit),
            ("delete", &cards.delete),
            ("search", &cards.search),
            ("fetch", &cards.fetch),
            ("think", &cards.think),
        ]
        .into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(kind, names)| (kind.to_string(), names.clone()))
        .collect(),
        special_titles: SpecialTitlesWire {
            skill_names: titles.skill_names.clone(),
            workflow_names: titles.workflow_names.clone(),
        },
        memory_path_regex: profile.memory_path_regex.clone(),
        memory_path_bounded: profile.from_plugin,
        mobile_monitor_only: profile.mobile_monitor_only,
        free_text_options: profile
            .free_text_options
            .as_ref()
            .map(|options| FreeTextOptionsWire {
                selected: options.selected.clone(),
                labels: options.labels.clone(),
            }),
        use_agent_wording: profile.use_agent_wording,
        sign_in: profile.sign_in.clone(),
        startup_error_hints: profile.startup_error_hints.clone(),
    }
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn header(
    title: &str,
    icon: &str,
    label: &str,
    primary_args: &[&str],
    fallback_primary: &str,
) -> (String, AgentToolPresentationDeclaration) {
    let decl = AgentToolPresentationDeclaration {
        icon: Some(icon.into()),
        label: Some(label.into()),
        primary_args: strs(primary_args),
        fallback_primary: Some(fallback_primary.into()),
        ..Default::default()
    };
    (title.into(), decl)
}

fn with(
    mut entry: (String, AgentToolPresentationDeclaration),
    edit: impl FnOnce(&mut AgentToolPresentationDeclaration),
) -> (String, AgentToolPresentationDeclaration) {
    edit(&mut entry.1);
    entry
}

fn role(title: &str, role: AgentToolRole) -> (String, AgentToolPresentationDeclaration) {
    let decl = AgentToolPresentationDeclaration {
        role: Some(role),
        ..Default::default()
    };
    (title.into(), decl)
}

impl AgentProfile {
    /// Permissive base for unknown registry keys: no claude-specific gates fire,
    /// no clear aliases match, no parent-meta lookup. Every profile below states
    /// only what it changes.
    fn base() -> Self {
        Self {
            key: "default".into(),
            parent_meta_namespaces: Vec::new(),
            execution: Execution::default(),
            supports_exit_plan_mode: false,
            supports_wakeup_tools: false,
            emits_heartbeat_keepalives: false,
            native_config_agent: None,
            supports_subagents: false,
            mcp_env_refs: None,
            ignores_mcp_servers: false,
            loads_native_mcp_servers: false,
            replays_after_load: false,
            todos: false,
            skills: false,
            subagent_tool_names: Vec::new(),
            mcp_prefixes: strs(&["mcp__"]),
            mcp_title_separator: None,
            card_aliases: CardAliases::default(),
            special_titles: SpecialTitles::default(),
            memory_path_regex: None,
            from_plugin: false,
            mobile_monitor_only: false,
            free_text_options: None,
            use_agent_wording: true,
            sign_in: None,
            startup_error_hints: Vec::new(),
            startup_banner: None,
            silent_orphan_grace_floor: Duration::ZERO,
            reports_background_jobs: false,
            taxonomy_reviewed: false,
        }
    }

    /// A plugin's presentation fields and startup banner, which is core's for `key` when it
    /// declares none. The other fields keep the base values, so a plugin never inherits
    /// host-trust settings; [`client_profile`] adds the execution the session
    /// runs with.
    fn from_declaration(
        key: &str,
        decl: &aoe_plugin_api::agent_integration::AgentProfileDeclaration,
    ) -> Self {
        let cards = &decl.card_aliases;
        let titles = &decl.special_titles;
        Self {
            key: key.to_string(),
            parent_meta_namespaces: decl.parent_meta_namespaces.clone(),
            supports_exit_plan_mode: decl.supports_exit_plan_mode,
            supports_wakeup_tools: decl.supports_wakeup_tools,
            emits_heartbeat_keepalives: decl.emits_heartbeat_keepalives,
            supports_subagents: decl.supports_subagents,
            todos: decl.todos,
            skills: decl.skills,
            subagent_tool_names: decl.subagent_tool_names.clone(),
            mcp_prefixes: if decl.mcp_prefixes.is_empty() {
                Self::base().mcp_prefixes
            } else {
                decl.mcp_prefixes.clone()
            },
            mcp_title_separator: decl.mcp_title_separator.clone(),
            card_aliases: CardAliases {
                execute: cards.execute.clone(),
                read: cards.read.clone(),
                edit: cards.edit.clone(),
                delete: cards.delete.clone(),
                search: cards.search.clone(),
                fetch: cards.fetch.clone(),
                think: cards.think.clone(),
            },
            special_titles: SpecialTitles {
                skill_names: titles.skill_names.clone(),
                workflow_names: titles.workflow_names.clone(),
            },
            memory_path_regex: decl.memory_path_regex.clone(),
            from_plugin: true,
            mobile_monitor_only: decl.mobile_monitor_only,
            free_text_options: decl
                .free_text_options
                .as_ref()
                .map(|options| FreeTextOptions {
                    selected: options.selected.clone(),
                    labels: options.labels.clone(),
                }),
            use_agent_wording: decl.use_agent_wording.unwrap_or(true),
            sign_in: decl.sign_in.as_ref().map(|sign_in| SignInWire {
                command: sign_in.command.clone(),
                api_key_env: sign_in.api_key_env.clone(),
                sandbox_command: sign_in.sandbox_command.clone(),
            }),
            startup_error_hints: decl
                .startup_error_hints
                .iter()
                .map(|hint| StartupErrorHintWire {
                    pattern: hint.pattern.clone(),
                    title: hint.title.clone(),
                    body: hint.body.clone(),
                    docs_url: hint.docs_url.clone(),
                })
                .collect(),
            startup_banner: decl
                .startup_banner
                .clone()
                .or_else(|| core_profile(key)?.startup_banner.clone()),
            ..Self::base()
        }
    }
}

/// Build a core profile: the base with `change` applied.
fn core(change: impl FnOnce(&mut AgentProfile)) -> Arc<AgentProfile> {
    let mut profile = AgentProfile::base();
    change(&mut profile);
    Arc::new(profile)
}

type CoreProfile = LazyLock<Arc<AgentProfile>>;

pub static DEFAULT: CoreProfile = LazyLock::new(|| {
    core(|p| {
        // A custom command can run any agent, an old gemini-cli included.
        p.replays_after_load = true;
    })
});

/// Claude via `claude-agent-acp`.
pub static CLAUDE: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "claude".into();
        p.parent_meta_namespaces = strs(&["claudeCode"]);
        p.execution.clear_aliases = strs(&["/clear"]);
        p.execution.compact_aliases = strs(&["/compact"]);
        p.execution.clear_requires_driven_reset = true;
        p.supports_exit_plan_mode = true;
        p.supports_wakeup_tools = true;
        p.emits_heartbeat_keepalives = true;
        p.execution.yolo_mode_id = Some("bypassPermissions".into());
        p.native_config_agent = Some("claude");
        p.supports_subagents = true;
        p.mcp_env_refs = Some(crate::acp::mcp_rewrite::McpEnvRefs::Braced);
        p.todos = true;
        p.skills = true;
        p.execution.legacy_mode_fallback = true;
        p.mcp_title_separator = Some(": ".into());
        p.special_titles = SpecialTitles {
            skill_names: strs(&["skill", "claude-skill"]),
            workflow_names: strs(&["Workflow"]),
        };
        p.execution.tool_presentations = BTreeMap::from([
            with(
                header(
                    "ScheduleWakeup",
                    "clock",
                    "scheduled wakeup",
                    &["reason"],
                    "scheduled",
                ),
                |d| {
                    d.primary_templates = strs(&[
                        "in {delaySeconds:duration}: {reason}",
                        "in {delaySeconds:duration}",
                    ]);
                    d.omit_args = strs(&["prompt"]);
                },
            ),
            with(
                header(
                    "CronCreate",
                    "calendar-plus",
                    "cron schedule created",
                    &["schedule", "cron", "expression"],
                    "schedule created",
                ),
                |d| d.primary_templates = strs(&["{schedule}: {reason}", "{cron}: {reason}"]),
            ),
            header(
                "CronList",
                "calendar",
                "cron schedules",
                &[],
                "list active schedules",
            ),
            header(
                "CronDelete",
                "calendar-x",
                "cron schedule deleted",
                &["id", "name"],
                "deleted",
            ),
            header(
                "ToolSearch",
                "search",
                "tool search",
                &["query"],
                "search tools",
            ),
            with(
                header(
                    "Monitor",
                    "activity",
                    "monitor",
                    &["description"],
                    "background watch",
                ),
                |d| d.chip_templates = strs(&["{persistent:flag}", "{timeout_ms:duration_ms}"]),
            ),
            header(
                "TaskStop",
                "square",
                "task stop",
                &["task_id", "shell_id"],
                "stop task",
            ),
            with(
                header("SendMessage", "send", "send message", &["to"], "agent"),
                |d| d.primary_templates = strs(&["{to}: {summary}", "agent: {summary}"]),
            ),
            (
                "advisor".into(),
                AgentToolPresentationDeclaration {
                    icon: Some("sparkles".into()),
                    label: Some("Advisor".into()),
                    ..Default::default()
                },
            ),
            role("TodoWrite", AgentToolRole::TodoList),
            role("Workflow", AgentToolRole::Workflow),
        ]);
        p.memory_path_regex = Some(r"/\.claude/projects/[^/]+/memory/.*\.md$".into());
        p.mobile_monitor_only = true;
        // Claude Code 2.1.335 to 2.1.337's wording; a release that renames these needs its labels
        // here. An empty input option draws its placeholder, or its label then the field, so the plan
        // approval and the send-to-project dialog are listed both ways.
        p.free_text_options = Some(FreeTextOptions {
            selected: "❯".into(),
            labels: strs(&[
                "Type something",
                "No, and tell Claude what to do differently",
                "Deny, and tell Claude what to do differently",
                "Tell Claude what to change",
                "No, keep planning",
                "tell Claude what to change",
            ]),
        });
        p.use_agent_wording = false;
        p.sign_in = Some(SignInWire {
            command: "claude auth login".into(),
            api_key_env: "ANTHROPIC_API_KEY".into(),
            sandbox_command: None,
        });
        p.startup_error_hints = ["native binary failed to launch", "exists but failed to launch"]
            .map(|pattern| StartupErrorHintWire {
                pattern: pattern.into(),
                title: "Claude Code's native binary couldn't launch".into(),
                body: NATIVE_BINARY_HINT.into(),
                docs_url: Some(
                    "https://agent-of-empires.com/docs/structured-view/troubleshooting/#native-binary-launch-failure"
                        .into(),
                ),
            })
            .into();
        p.startup_banner = Some(AgentStartupBannerDeclaration {
            gate: Some("claude code".into()),
            lines: strs(CLAUDE_BANNER_PATTERNS),
        });
        // Some models send thinking only once it ends; the longest block timed took 444s (#7378).
        p.silent_orphan_grace_floor = Duration::from_secs(480);
        p.taxonomy_reviewed = true;
    })
});

const NATIVE_BINARY_HINT: &str = "The adapter is installed but its bundled Claude Code native \
sub-binary couldn't launch: the binary exists on disk and the kernel rejected the execve, so \
reinstalling the adapter won't help. Likely causes: an architecture mismatch (an arm64 binary in an \
amd64 sandbox container, or the reverse), a container image missing the dynamic loader or with a \
glibc too old for the binary, or host node_modules bind-mounted into a container of a different \
arch. Open the agent log below for the verbatim adapter error.";

/// Line patterns of the Claude Code startup banner: a box whose borders and
/// edges are box-drawing glyphs and whose logo is block elements, the notices
/// printed under it, and numbered tips.
const CLAUDE_BANNER_PATTERNS: &[&str] = &[
    // Blank, or only box-drawing (U+2500..=U+257F) and block-element (U+2580..=U+259F) glyphs.
    r"^[\s\x{2500}-\x{259F}]*$",
    r"^\s*[\x{2500}-\x{259F}|]",
    r"claude code v|welcome to claude code|welcome back|tips for getting started|what's new|/release-notes|run /mcp|need authentication|/help for help",
    // Notice and tip callouts: U+26A0, U+203B, "tip:".
    r"^\s*(?:[\x{26A0}\x{203B}]|tip:)",
    // Numbered tip: "1." or "2)".
    r"^\s*[0-9][.)]",
];

/// Legacy alias key carried by older session records (`agent_name="claude-code"`).
pub static CLAUDE_CODE: CoreProfile = LazyLock::new(|| {
    let mut profile = (**CLAUDE).clone();
    profile.key = "claude-code".into();
    Arc::new(profile)
});

/// OpenAI Codex CLI via `@agentclientprotocol/codex-acp`.
pub static CODEX: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "codex".into();
        p.execution.clear_aliases = strs(&["/new"]);
        p.execution.clear_requires_driven_reset = true;
        p.execution.yolo_mode_id = Some("agent-full-access".into());
        p.native_config_agent = Some("codex");
        // Codex's browser sign-in calls back to localhost, which a container can't receive.
        p.sign_in = Some(SignInWire {
            command: "codex login".into(),
            api_key_env: "OPENAI_API_KEY".into(),
            sandbox_command: Some("codex login --device-auth".into()),
        });
        p.supports_subagents = true;
        p.loads_native_mcp_servers = true;
        p.card_aliases = CardAliases {
            execute: strs(&["shell", "bash"]),
            edit: strs(&["apply_patch"]),
            read: strs(&["view_file", "read_file", "read"]),
            ..CardAliases::default()
        };
        // Sends a tool call only once it is written; the longest wait for one was 194s (#7378).
        p.silent_orphan_grace_floor = Duration::from_secs(300);
        p.taxonomy_reviewed = true;
    })
});

/// SST OpenCode via native `opencode acp`. Its bypass-mode id over ACP is
/// unverified, so YOLO stays a no-op rather than guessing an id.
pub static OPENCODE: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "opencode".into();
        p.execution.clear_aliases = strs(&["/new"]);
        p.execution.clear_requires_driven_reset = true;
        p.native_config_agent = Some("opencode");
        p.todos = true;
        p.subagent_tool_names = strs(&["task"]);
        p.card_aliases = CardAliases {
            execute: strs(&["bash"]),
            read: strs(&["read"]),
            edit: strs(&["edit", "write"]),
            search: strs(&["grep", "glob"]),
            fetch: strs(&["webfetch"]),
            ..CardAliases::default()
        };
    })
});

/// Google Gemini CLI via native `gemini --acp`. It surfaces its YOLO approval
/// mode with the `yolo` id (see `acp_client/update_events.rs`).
pub static GEMINI: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "gemini".into();
        // Fixed in gemini-cli 0.68.0.
        p.replays_after_load = true;
        p.execution.yolo_mode_id = Some("yolo".into());
        p.native_config_agent = Some("gemini");
        p.card_aliases = CardAliases {
            execute: strs(&["run_shell_command"]),
            read: strs(&["read_file", "read_many_files"]),
            edit: strs(&["write_file", "edit"]),
            search: strs(&["grep", "glob"]),
            fetch: strs(&["web_fetch"]),
            ..CardAliases::default()
        };
        p.taxonomy_reviewed = true;
    })
});

/// Mistral Vibe via bundled `vibe-acp`.
pub static VIBE: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "vibe".into();
        p.native_config_agent = Some("vibe");
    })
});

/// Pi coding agent via `pi-acp`.
pub static PI: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "pi".into();
        p.native_config_agent = Some("pi");
        p.ignores_mcp_servers = true;
    })
});

/// Oh My Pi via native `omp acp`.
pub static OMP: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "omp".into();
        p.execution.clear_aliases = strs(&["/new"]);
        p.execution.clear_requires_driven_reset = true;
        p.native_config_agent = Some("omp");
        // `omp acp` replaces a header or `env` value that is exactly an environment variable
        // name with that variable's value; `Bearer ${NAME}` stays literal.
        p.mcp_env_refs = Some(crate::acp::mcp_rewrite::McpEnvRefs::WholeValue);
        // A model call can send nothing for a while; the longest timed took 201s (#8459).
        p.silent_orphan_grace_floor = Duration::from_secs(300);
        p.reports_background_jobs = true;
    })
});

/// Kimi Code (Moonshot AI) via native `kimi acp`.
pub static KIMI: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "kimi".into();
        p.execution.clear_aliases = strs(&["/new"]);
        p.execution.clear_requires_driven_reset = true;
        p.execution.yolo_mode_id = Some("yolo".into());
        p.native_config_agent = Some("kimi");
        p.taxonomy_reviewed = true;
    })
});

/// PrimeIntellect Prime Agent via native `prime-agent --mode acp`.
pub static PRIME_AGENT: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "prime-agent".into();
        p.native_config_agent = Some("prime-agent");
    })
});

/// True when `text` could be a reset or compact alias, which is always one `/` token. A prompt
/// that is not never needs the session configuration to be read to classify it.
pub fn could_be_declared_alias(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

/// True when `key` names a built-in agent: one in the agent registry or with its own profile.
/// A built-in agent keeps its own reset command and ignores `session.agent_clear_alias`.
pub fn is_builtin(key: &str) -> bool {
    crate::agents::get_agent(key).is_some() || core_profile(key).is_some()
}

/// A custom agent that resets with `/clear`, declared by `session.agent_clear_alias`.
pub static CUSTOM_CLEAR: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "custom-clear".into();
        p.execution.clear_aliases = strs(&["/clear"]);
        p.execution.clear_requires_driven_reset = true;
    })
});

/// A custom agent that resets with `/new`, declared by `session.agent_clear_alias`.
pub static CUSTOM_NEW: CoreProfile = LazyLock::new(|| {
    core(|p| {
        p.key = "custom-new".into();
        p.execution.clear_aliases = strs(&["/new"]);
        p.execution.clear_requires_driven_reset = true;
    })
});

/// The profile a declared reset alias selects, or `None` for anything but `/clear` or `/new`.
pub fn alias_profile(alias: &str) -> Option<&'static AgentProfile> {
    match alias.trim() {
        "/clear" => Some(&CUSTOM_CLEAR),
        "/new" => Some(&CUSTOM_NEW),
        _ => None,
    }
}

/// The names of the session's custom agents that have a command.
pub fn custom_agent_names(
    session: &crate::session::config::SessionConfig,
) -> impl Iterator<Item = &str> {
    session
        .custom_agents
        .iter()
        .filter(|(_, command)| !command.trim().is_empty())
        .map(|(name, _)| name.as_str())
}

/// [`resolve`], except that a custom agent takes the reset alias `session` declares for it.
/// Plugin declarations never apply here: this decides how the daemon executes prompts.
pub fn resolve_with_config(
    key: &str,
    session: &crate::session::config::SessionConfig,
) -> &'static AgentProfile {
    session.clear_alias_profile(key).unwrap_or(resolve(key))
}

/// The profile clients are shown: [`resolve_for`] with the session's custom agents, carrying
/// the execution `resolve_session` gives `key`, so the reset alias and YOLO mode shown are
/// the ones the daemon runs.
pub fn client_profile(
    registry: Arc<crate::plugin::PluginRegistry>,
    agents: &crate::acp::AgentRegistry,
    key: &str,
    session: &crate::session::config::SessionConfig,
) -> Arc<AgentProfile> {
    let executed = resolve_session(agents, session, key);
    let resolved = resolve_for(registry, key, custom_agent_names(session));
    let mut profile = match resolved.source {
        ProfileSource::Plugin => Arc::unwrap_or_clone(resolved.profile),
        ProfileSource::Core | ProfileSource::Default => executed.profile.clone(),
    };
    profile.execution = executed.execution;
    Arc::new(profile)
}

fn core_profile(key: &str) -> Option<&'static Arc<AgentProfile>> {
    Some(match key {
        "claude" => &CLAUDE,
        "claude-code" => &CLAUDE_CODE,
        "codex" => &CODEX,
        "opencode" => &OPENCODE,
        "gemini" => &GEMINI,
        "vibe" => &VIBE,
        "pi" => &PI,
        "omp" => &OMP,
        "kimi" => &KIMI,
        "prime-agent" => &PRIME_AGENT,
        _ => return None,
    })
}

/// Resolve a core profile by registry key, the default for an unknown one. Ignores plugins,
/// so it is what decides how prompts execute; clients get [`resolve_for`].
pub fn resolve(key: &str) -> &'static AgentProfile {
    core_profile(key).unwrap_or(&DEFAULT)
}

/// The profile a session runs an ACP agent with, and how far the host trusts that agent.
#[derive(Debug, Clone)]
pub(crate) struct SessionProfile {
    /// Core's profile for the agent, under the session's reset alias.
    pub(crate) profile: &'static AgentProfile,
    /// What prompts execute with: the core execution, with a trusted launching plugin's
    /// declared fields applied.
    pub(crate) execution: Execution,
    pub(crate) provenance: Provenance,
}

impl SessionProfile {
    pub(super) fn trusted(provenance: Provenance) -> bool {
        matches!(provenance, Provenance::Builtin | Provenance::Featured)
    }

    /// Automation may trust the agent's mode taxonomy: core reviewed it, and core or a featured
    /// plugin runs the agent.
    pub(crate) fn reviewed(&self) -> bool {
        self.profile.taxonomy_reviewed && Self::trusted(self.provenance)
    }

    /// `mode` bypasses permission prompts: core's YOLO mode id for the agent, or the one the
    /// session executes with. A plugin can add a floor but never lift core's.
    pub(crate) fn is_yolo_mode(&self, mode: &str) -> bool {
        [&self.profile.execution, &self.execution]
            .iter()
            .any(|execution| execution.yolo_mode_id.as_deref() == Some(mode))
    }
}

/// The execution prompts run with, given the one `agent` was pinned with: a worker launched
/// through the custom agent's own `agent_acp_cmd` takes the reset alias `session` configures now, since the daemon drives
/// that reset itself and no adapter can disagree with it. Every other field, and every other
/// agent, keeps its pin.
pub fn live_execution(
    mut pinned: Execution,
    session: &crate::session::config::SessionConfig,
    agent: &str,
) -> Execution {
    if pinned.own_command && session.runs_own_acp_cmd(agent) {
        let live = &resolve_with_config(agent, session).execution;
        pinned.clear_aliases.clone_from(&live.clear_aliases);
        pinned.clear_requires_driven_reset = live.clear_requires_driven_reset;
    }
    pinned
}

/// Resolve the picked ACP agent name `agent` for admission and prompt execution: core's profile
/// for that name, and the provenance of the row that launches it, where the user's
/// `agent_acp_cmd` or a name no row serves is unverified. The execution takes the fields the
/// launching plugin's own profile declares only when that plugin is core or featured.
pub(crate) fn resolve_session(
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    agent: &str,
) -> SessionProfile {
    let profile = resolve_with_config(agent, session);
    let row = registry.launched_row(agent, session);
    let mut execution = profile.execution.clone();
    if let Some(declared) = row
        .filter(|row| SessionProfile::trusted(row.provenance))
        .and_then(|row| row.declared_profile.as_ref())
    {
        match execution.merged(declared) {
            Some(merged) => execution = merged,
            // Debug, not warn: this runs for every slash prompt.
            None => tracing::debug!(target: "plugin.agents", %agent,
                "declared aliases overlap the clear and compact commands; keeping core's execution"),
        }
    }
    // A header only changes what is drawn, so any launching plugin's table replaces core's.
    if let Some(declared) = row
        .and_then(|row| row.declared_profile.as_ref())
        .filter(|declared| !declared.tool_presentations.is_empty())
    {
        execution
            .tool_presentations
            .clone_from(&declared.tool_presentations);
    }
    execution.own_command = session.runs_own_acp_cmd(agent);
    SessionProfile {
        profile,
        execution,
        provenance: row.map_or(Provenance::Unverified, |row| row.provenance),
    }
}

/// Where a resolved profile came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSource {
    Core,
    Plugin,
    Default,
}

#[derive(Debug, Clone)]
pub struct ResolvedProfile {
    pub profile: Arc<AgentProfile>,
    pub source: ProfileSource,
}

/// The client profile of a `key` no plugin declares a profile for, which needs no session
/// config. `None` when a plugin declaration carries a `profile`.
pub fn resolve_undeclared(key: &str) -> Option<Arc<AgentProfile>> {
    let resolved = resolve_for(crate::plugin::registry(), key, std::iter::empty());
    (!matches!(resolved.source, ProfileSource::Plugin)).then_some(resolved.profile)
}

/// The profile for `key` under `registry`: the declaration of the plugin that wins the tool,
/// else the core profile, else the default. A name in `custom_names` is a user's custom agent
/// and shadows a plugin's tool of that name.
pub fn resolve_for<'a>(
    registry: Arc<crate::plugin::PluginRegistry>,
    key: &str,
    custom_names: impl IntoIterator<Item = &'a str>,
) -> ResolvedProfile {
    if let Some(agent) =
        crate::plugin::agent_integration::declared_agent(registry, key, custom_names)
    {
        if let Some(declaration) = &agent.contribution().profile {
            return ResolvedProfile {
                profile: Arc::new(AgentProfile::from_declaration(key, declaration)),
                source: ProfileSource::Plugin,
            };
        }
    }
    match core_profile(key) {
        Some(profile) => ResolvedProfile {
            profile: profile.clone(),
            source: ProfileSource::Core,
        },
        None => ResolvedProfile {
            profile: DEFAULT.clone(),
            source: ProfileSource::Default,
        },
    }
}

/// True when `text` is a clear or compact command of the client profile `wire`.
pub fn wire_is_solo(wire: &AgentProfileWire, text: &str) -> bool {
    matches_alias(&wire.clear_aliases, text) || matches_alias(&wire.compact_aliases, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_registry() -> Arc<crate::plugin::PluginRegistry> {
        Arc::new(crate::plugin::PluginRegistry::from_test_plugins(Vec::new()))
    }

    fn client(key: &str, session: &crate::session::config::SessionConfig) -> Arc<AgentProfile> {
        let agents = crate::acp::AgentRegistry::with_snapshot(&empty_registry());
        client_profile(empty_registry(), &agents, key, session)
    }

    #[test]
    fn live_reset_alias_changes_keep_captured_presentation() {
        let mut session = crate::session::config::SessionConfig::default();
        session
            .agent_acp_cmd
            .insert("wrapped".into(), "wrapper acp".into());
        session
            .agent_clear_alias
            .insert("wrapped".into(), "/new".into());
        session
            .agent_detect_as
            .insert("wrapped".into(), "codex".into());
        let shown = Presentation {
            agent: "wrapped".into(),
            display_name: "Launch label".into(),
        };
        let pinned = Execution {
            own_command: true,
            clear_aliases: vec!["/clear".into()],
            clear_requires_driven_reset: true,
            presentation: Some(shown.clone()),
            ..Default::default()
        };
        let live = live_execution(pinned, &session, "wrapped");
        assert!(live.drives_reset("/new"));
        assert!(!live.is_clear_command("/clear"));
        assert_eq!(live.presentation, Some(shown));
        let old: Execution = serde_json::from_str("{}").unwrap();
        assert!(old.presentation.is_none());
        assert!(serde_json::to_value(old)
            .unwrap()
            .get("presentation")
            .is_none());
    }

    #[test]
    fn claude_headers_fill_templates_chips_and_fallbacks() {
        use serde_json::json;
        // (title, input, primary, chips)
        let cases = [
            (
                "ScheduleWakeup",
                json!({"delaySeconds": 300, "reason": "checking deploy", "prompt": "x"}),
                "in 5m: checking deploy",
                vec![],
            ),
            (
                "ScheduleWakeup",
                json!({"delaySeconds": 194}),
                "in 3m 14s",
                vec![],
            ),
            (
                "SendMessage",
                json!({"to": "a1", "summary": "Fix bug"}),
                "a1: Fix bug",
                vec![],
            ),
            (
                "SendMessage",
                json!({"summary": "Fix bug"}),
                "agent: Fix bug",
                vec![],
            ),
            ("SendMessage", json!({}), "agent", vec![]),
            (
                "Monitor",
                json!({"description": "ci", "persistent": true, "timeout_ms": 90000}),
                "ci",
                vec!["persistent", "1m 30s"],
            ),
            (
                "Monitor",
                json!({"persistent": false}),
                "background watch",
                vec![],
            ),
            ("CronList", json!({}), "list active schedules", vec![]),
        ];
        let table = &CLAUDE.execution.tool_presentations;
        for (title, input, primary, chips) in cases {
            let got = tool_presentation(table, title, Some(&input)).expect(title);
            assert_eq!(got.primary.as_deref(), Some(primary), "{title} {input}");
            assert_eq!(got.chips, chips, "{title} {input}");
        }
        let wakeup = tool_presentation(table, "ScheduleWakeup", None).unwrap();
        assert_eq!(wakeup.omit_args, ["prompt"]);
    }

    #[test]
    fn is_clear_command_matches_an_alias_and_its_argument_cluster() {
        // (profile, text, matches)
        let cases: [(&AgentProfile, &str, bool); 13] = [
            (&CLAUDE, "/clear", true),
            (&CLAUDE, "  /clear  ", true),
            (&CLAUDE, "/clear --hard", true),
            (&CLAUDE, "/new", false),
            (&CLAUDE, "clear", false),
            (&CLAUDE, "/cleart", false),
            (&CLAUDE, "hello /clear world", false),
            (&CLAUDE, "", false),
            (&CODEX, "/new", true),
            (&CODEX, "/clear", false),
            (&OMP, "/new", true),
            // gemini has no clear alias, so nothing matches.
            (&GEMINI, "/clear", false),
            (&GEMINI, "/new", false),
        ];
        for (profile, text, want) in cases {
            assert_eq!(
                profile.execution.is_clear_command(text),
                want,
                "{} {text:?}",
                profile.key
            );
        }
    }

    #[test]
    fn a_declared_alias_gives_a_custom_agent_a_reset_but_never_a_built_in() {
        let mut session = crate::session::config::SessionConfig::default();
        // `cursor` is a registry agent with no ACP profile of its own.
        for (agent, alias) in [
            ("my-claude", "/clear"),
            ("my-codex", " /new "),
            ("odd", "/compact"),
            ("claude", "/new"),
            ("cursor", "/clear"),
        ] {
            session.agent_clear_alias.insert(agent.into(), alias.into());
            session
                .agent_acp_cmd
                .insert(agent.into(), format!("{agent}-bridge acp"));
        }
        // (agent, text, resets)
        let cases = [
            ("my-claude", "/clear", true),
            ("my-claude", "/new", false),
            ("my-codex", "/new", true),
            ("my-codex", "/clear", false),
            ("odd", "/compact", false),
            ("unlisted", "/clear", false),
            ("claude", "/clear", true),
            ("claude", "/new", false),
            ("cursor", "/clear", false),
        ];
        for (agent, text, resets) in cases {
            let execution = &client(agent, &session).execution;
            assert_eq!(execution.drives_reset(text), resets, "{agent} {text:?}");
        }
    }

    #[test]
    fn only_a_slash_command_can_match_an_alias() {
        // (text, could match)
        let cases = [
            ("/clear", true),
            ("  /new  ", true),
            ("/clear --hard", true),
            ("/compact", true),
            ("clear the cache", false),
            ("please /clear", false),
            ("", false),
        ];
        for (text, expected) in cases {
            assert_eq!(could_be_declared_alias(text), expected, "{text:?}");
        }
    }

    #[test]
    fn parent_tool_use_id_reads_only_a_profiles_own_namespace() {
        let meta = |namespace: &str, value: serde_json::Value| {
            let mut map = serde_json::Map::new();
            map.insert(
                namespace.to_string(),
                serde_json::json!({ "parentToolUseId": value }),
            );
            Some(map)
        };
        assert_eq!(
            CLAUDE.parent_tool_use_id_from_meta(&meta("claudeCode", "tc-parent-7".into())),
            Some("tc-parent-7".to_string())
        );
        // (profile, meta) pairs that must not resolve a parent.
        let misses = [
            (&CLAUDE, meta("otherNamespace", "tc-x".into())),
            (&CLAUDE, meta("claudeCode", 42.into())),
            (&CLAUDE, None),
            (&OPENCODE, meta("opencode", "tc-9".into())),
            (&CODEX, meta("claudeCode", "tc-parent-7".into())),
        ];
        for (profile, meta) in misses {
            assert!(
                profile.parent_tool_use_id_from_meta(&meta).is_none(),
                "{}",
                profile.key
            );
        }
    }

    #[test]
    fn agent_profile_wire_shape_is_versioned() {
        const KEYS: [&str; 26] = [
            "card_aliases",
            "clear_aliases",
            "clear_requires_driven_reset",
            "compact_aliases",
            "emits_heartbeat_keepalives",
            "free_text_options",
            "key",
            "legacy_mode_fallback",
            "mcp_prefixes",
            "mcp_title_separator",
            "memory_path_bounded",
            "memory_path_regex",
            "mobile_monitor_only",
            "parent_meta_namespaces",
            "sign_in",
            "skills",
            "special_titles",
            "startup_error_hints",
            "subagent_tool_names",
            "supports_exit_plan_mode",
            "supports_subagents",
            "supports_wakeup_tools",
            "todos",
            "use_agent_wording",
            "v",
            "yolo_mode_id",
        ];
        let mut session = crate::session::config::SessionConfig::default();
        session
            .agent_clear_alias
            .insert("my-agent".into(), "/new".into());
        session
            .agent_acp_cmd
            .insert("my-agent".into(), "my-agent-bridge acp".into());
        for key in [
            "claude",
            "claude-code",
            "codex",
            "opencode",
            "gemini",
            "unknown",
            "my-agent",
        ] {
            let profile = client(key, &session);
            let value = serde_json::to_value(to_wire(&profile)).unwrap();
            let mut keys: Vec<&str> = value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            // Changing the shape needs a WIRE_VERSION bump and a new `v` here.
            assert_eq!(value["v"], 3, "{key}");
            assert_eq!(keys, KEYS, "{key}");
        }
        let claude = serde_json::to_value(to_wire(&CLAUDE)).unwrap();
        assert_eq!(claude["clear_aliases"], serde_json::json!(["/clear"]));
        assert!(claude["memory_path_regex"].is_string());
        assert_eq!(claude["memory_path_bounded"], false);
        assert_eq!(
            claude["free_text_options"],
            serde_json::json!({
                "selected": "❯",
                "labels": [
                    "Type something",
                    "No, and tell Claude what to do differently",
                    "Deny, and tell Claude what to do differently",
                    "Tell Claude what to change",
                    "No, keep planning",
                    "tell Claude what to change",
                ],
            })
        );
        let plain = serde_json::to_value(to_wire(&DEFAULT)).unwrap();
        assert!(plain["free_text_options"].is_null());
        let custom = client("my-agent", &session);
        assert_eq!(custom.execution.clear_aliases, ["/new"]);
    }

    /// Pins the values `web/src/lib/__tests__/agentProfileFixtures.ts` hardcodes.
    #[test]
    fn serialized_profile_values_match_the_web_fixtures() {
        use serde_json::{json, Value};
        let claude = json!({
            "todos": true, "skills": true, "legacy_mode_fallback": true,
            "subagent_tool_names": [], "card_aliases": {},
            "special_titles": {
                "skill_names": ["skill", "claude-skill"],
                "workflow_names": ["Workflow"],
            },
            "memory_path_regex": r"/\.claude/projects/[^/]+/memory/.*\.md$",
            "mobile_monitor_only": true,
            "clear_aliases": ["/clear"], "compact_aliases": ["/compact"],
            "mcp_prefixes": ["mcp__"],
            "mcp_title_separator": ": ",
        });
        let plain = |clear: &[&str], todos: bool, subagents: &[&str], cards: Value| {
            json!({
                "todos": todos, "skills": false, "legacy_mode_fallback": false,
                "subagent_tool_names": subagents, "card_aliases": cards,
                "special_titles": {
                    "skill_names": [], "workflow_names": [],
                },
                "memory_path_regex": null,
                "mobile_monitor_only": false,
                "clear_aliases": clear, "compact_aliases": [],
                "mcp_prefixes": ["mcp__"],
                "mcp_title_separator": null,
            })
        };
        let cases = [
            ("claude", claude.clone()),
            ("claude-code", claude),
            (
                "codex",
                plain(
                    &["/new"],
                    false,
                    &[],
                    json!({
                        "execute": ["shell", "bash"],
                        "edit": ["apply_patch"],
                        "read": ["view_file", "read_file", "read"],
                    }),
                ),
            ),
            (
                "opencode",
                plain(
                    &["/new"],
                    true,
                    &["task"],
                    json!({
                        "execute": ["bash"],
                        "read": ["read"],
                        "edit": ["edit", "write"],
                        "search": ["grep", "glob"],
                        "fetch": ["webfetch"],
                    }),
                ),
            ),
            (
                "gemini",
                plain(
                    &[],
                    false,
                    &[],
                    json!({
                        "execute": ["run_shell_command"],
                        "read": ["read_file", "read_many_files"],
                        "edit": ["write_file", "edit"],
                        "search": ["grep", "glob"],
                        "fetch": ["web_fetch"],
                    }),
                ),
            ),
            ("unknown", plain(&[], false, &[], json!({}))),
        ];
        for (key, expected) in cases {
            let wire = serde_json::to_value(to_wire(resolve(key))).unwrap();
            for (field, want) in expected.as_object().unwrap() {
                assert_eq!(&wire[field], want, "{key}.{field}");
            }
        }
    }
}
