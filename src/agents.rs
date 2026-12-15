//! Registry of supported agent CLIs and their per-agent metadata.

use crate::session::Status;
use crate::tmux::status_detection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookStatus {
    Running,
    Waiting,
    Idle,
    Error,
}

impl HookStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            HookStatus::Running => "running",
            HookStatus::Waiting => "waiting",
            HookStatus::Idle => "idle",
            HookStatus::Error => "error",
        }
    }
}

impl std::fmt::Display for HookStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub enum DetectionMethod<'a> {
    Which(&'a str),
    RunWithArg(&'a str, &'a str),
}

pub enum YoloMode<'a> {
    CliFlag(&'a str),
    EnvVar(&'a str, &'a str),
    AlwaysYolo,
    /// Two generations, one contract: an agent spanning the rename declares
    /// both and `resolve` picks the one the installed build understands.
    EitherGeneration {
        legacy: &'a YoloMode<'a>,
        current: &'a YoloMode<'a>,
    },
}

/// Which generation of an agent's interface a launch resolves against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentGeneration {
    /// The interface the agent shipped before its 2.x rename.
    Legacy,
    /// The interface 2.x and later expose.
    Current,
    /// The build's help never answered, so nothing distinguishes the two. A
    /// launch that depends on the answer refuses rather than guess.
    Unknown,
}

impl<'a> YoloMode<'a> {
    /// The mechanism the installed build understands. A mode that spans two
    /// generations resolves to the matching arm; any other mode is itself.
    /// `None` means the generation is unknown, so neither arm can be claimed
    /// and the caller has to refuse rather than pick one for the user.
    pub fn resolve(&self, generation: AgentGeneration) -> Option<&YoloMode<'a>> {
        match self {
            YoloMode::EitherGeneration { legacy, current } => match generation {
                AgentGeneration::Legacy => Some(legacy),
                AgentGeneration::Current => Some(current),
                AgentGeneration::Unknown => None,
            },
            mode => Some(mode),
        }
    }

    /// Whether the agent runs in Yolo mode with no way to turn it off, whichever
    /// generation is installed.
    pub fn always_on(&self) -> bool {
        match self {
            YoloMode::AlwaysYolo => true,
            YoloMode::EitherGeneration { legacy, current } => {
                legacy.always_on() && current.always_on()
            }
            YoloMode::CliFlag(_) | YoloMode::EnvVar(..) => false,
        }
    }
}

/// Whether the built-in agent `name` always runs in Yolo mode. False for
/// unknown and custom agents.
pub fn is_always_yolo(name: &str) -> bool {
    get_agent(name)
        .and_then(|agent| agent.yolo.as_ref())
        .is_some_and(YoloMode::always_on)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeStrategy<'a> {
    Flag(&'a str),
    FlagPair {
        existing: &'a str,
        new_session: &'a str,
    },
    Subcommand(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCaptureBackend {
    Claude,
    OpenCode,
    Codex,
    Gemini,
    /// The agent's own plugin-installed extension publishes the conversation
    /// id into the hook sidecar; no core provider adapter is involved.
    ExtensionSidecar,
    HookSidecar,
    Pi,
    Hermes,
    Kimi,
    Omp,
    PrimeAgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionIdentityPublisher {
    Extension,
}

impl SessionCaptureBackend {
    pub(crate) const fn identity_publisher(self) -> Option<SessionIdentityPublisher> {
        match self {
            Self::Pi | Self::ExtensionSidecar => Some(SessionIdentityPublisher::Extension),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCaptureContext {
    Unsupported,
    PaneScoped,
    Preassigned,
    ManagedExclusiveStore,
}

impl SessionCaptureContext {
    /// Whether an id the agent mints after launch is captured authoritatively.
    /// `Preassigned` names an id fixed before launch, so it proves nothing here.
    const fn captures_minted_child(self) -> bool {
        matches!(self, Self::PaneScoped | Self::ManagedExclusiveStore)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCaptureSpec {
    pub backend: SessionCaptureBackend,
    pub host: SessionCaptureContext,
    pub sandbox: SessionCaptureContext,
}

impl SessionCaptureSpec {
    /// Whether, in `context`, the pane's conversation id is published into the AoE hook sidecar
    /// under this pane's own `AOE_INSTANCE_ID`.
    ///
    /// The single decision every sidecar consumer (poller, retroactive capture, reconciliation,
    /// sidecar cleanup, wrapper attribution) goes through, so none of them can disagree about
    /// where an id comes from. Codex and Hermes are context-dependent: a host pane publishes
    /// from its hooks at the first turn (not at launch), while a sandboxed one keeps the isolated
    /// managed-store scan, so they read the sidecar only when `PaneScoped`.
    pub(crate) fn reads_hook_sidecar(&self, context: SessionCaptureContext) -> bool {
        match self.backend {
            SessionCaptureBackend::Claude
            | SessionCaptureBackend::HookSidecar
            | SessionCaptureBackend::ExtensionSidecar => true,
            SessionCaptureBackend::Codex | SessionCaptureBackend::Hermes => {
                context == SessionCaptureContext::PaneScoped
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSupport<'a> {
    pub resume: ResumeStrategy<'a>,
    pub capture: Option<SessionCaptureSpec>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkStrategy {
    ClaudeFork,
    CodexFork,
    PiFork,
    Flag(&'static str),
    /// A root flag whose value is the parent id, with no resume flag; the agent
    /// mints the child, so AoE can fork only where it can capture that id.
    ValueFlag(&'static str),
    /// The agent's store mints the child over its own API before the launch, so
    /// the session that follows is still the interactive one.
    ServeFork,
    /// Two generations, one contract: no single spelling serves both, so an
    /// agent spanning the rename declares both and `resolve` picks the one the
    /// installed build accepts.
    EitherGeneration {
        legacy: &'static ForkStrategy,
        current: &'static ForkStrategy,
    },
    Unsupported,
}

impl ForkStrategy {
    /// Whether the launch itself produces the child id, which makes the id AoE
    /// pre-pinned for the fork a placeholder to drop. A root fork flag never
    /// carries that id, so the agent mints one of its own.
    pub(crate) const fn mints_child(self) -> bool {
        matches!(self, Self::CodexFork | Self::Flag(_) | Self::ValueFlag(_))
    }

    /// The mechanism the installed build understands. A strategy that spans two
    /// generations resolves to the matching arm; any other is itself. `None`
    /// means the generation is unknown, so the caller has to refuse rather than
    /// pick one for the user.
    pub fn resolve(&self, generation: AgentGeneration) -> Option<&ForkStrategy> {
        match self {
            ForkStrategy::EitherGeneration { legacy, current } => match generation {
                AgentGeneration::Legacy => Some(legacy),
                AgentGeneration::Current => Some(current),
                AgentGeneration::Unknown => None,
            },
            strategy => Some(strategy),
        }
    }
}

/// Data-only lifecycle state. A new variant needs an arm in `AgentDef::lifecycle_label`
/// and in the TS mirror (`web/src/lib/types.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentLifecycle {
    Active,
    Deprecated {
        since: &'static str,
        note: &'static str,
        replacement: Option<&'static str>,
    },
}

impl AgentLifecycle {
    pub fn is_active(&self) -> bool {
        matches!(self, AgentLifecycle::Active)
    }

    pub fn notice(&self) -> Option<String> {
        if self.is_active() {
            None
        } else {
            Some(self.to_string())
        }
    }
}

impl std::fmt::Display for AgentLifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentLifecycle::Active => write!(f, "active"),
            AgentLifecycle::Deprecated {
                since,
                note,
                replacement,
            } => {
                write!(f, "deprecated since {since}: {note}")?;
                match replacement {
                    Some(name) => write!(f, "; consider switching to {name}"),
                    None => Ok(()),
                }
            }
        }
    }
}

/// Hook payload field that names the pane's native conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HookIdentityField {
    SessionId,
    ConversationIdOrSessionId,
    /// Hermes's top-level `session_id`, accepted only from the CLI or TUI foreground agent.
    /// Delegated subagents (`platform: subagent`) and side tasks (`bg_`, `preview_` ids) fire
    /// the same hooks from the same process with their own ids.
    HermesForegroundSessionId,
}

/// Tool names borrowed from a built-in table or from a plugin declaration.
#[derive(Debug, Clone, Copy)]
pub enum ToolNames<'a> {
    Static(&'a [&'a str]),
    Declared(&'a [String]),
}

impl<'a> ToolNames<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a str> {
        let (builtin, declared): (&'a [&'a str], &'a [String]) = match *self {
            ToolNames::Static(names) => (names, &[]),
            ToolNames::Declared(names) => (&[], names),
        };
        builtin
            .iter()
            .copied()
            .chain(declared.iter().map(String::as_str))
    }
}

#[derive(Debug)]
pub struct HookEvent<'a> {
    pub name: &'a str,
    pub matcher: Option<&'a str>,
    pub status: Option<HookStatus>,
    pub identity_field: Option<HookIdentityField>,
    /// Tools that block on the user for their whole run; the hook writes `waiting` for them.
    pub waiting_tools: ToolNames<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHookEvent {
    pub name: String,
    pub matcher: Option<String>,
    pub status: Option<HookStatus>,
    pub identity_field: Option<HookIdentityField>,
    pub waiting_tools: Vec<String>,
    /// Binary of the agent whose config declares this event. The identity publisher carries it
    /// so a nested agent of another kind cannot publish into the pane's sidecar, and Claude's
    /// status writers use it to bind to the pane's `session_id`.
    pub publisher: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidecarHookEvent {
    pub name: &'static str,
    /// Native matcher limiting the event, for installers whose format has one.
    pub matcher: Option<&'static str>,
    pub status: HookStatus,
    pub identity_field: Option<HookIdentityField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookFormat {
    JsonSettings,
    CodexJson,
}

#[derive(Debug)]
pub struct AgentHookConfig<'a> {
    pub settings_rel_path: &'a str,
    pub config_dir_env_var: Option<&'a str>,
    pub events: &'a [HookEvent<'a>],
    pub format: HookFormat,
    /// Plugin-declared: the installer refuses a settings file that is not a JSON object
    /// instead of replacing it.
    pub strict: bool,
}

/// An agent has at most one of `hook_config` or `sidecar_hooks`.
#[derive(Debug)]
pub struct SidecarHooks {
    pub host_config_subpath: &'static str,
    pub sandbox_config_subpath: &'static str,
    pub install: fn(
        &std::path::Path,
        crate::hooks::HookInstallTarget,
        &[ResolvedHookEvent],
    ) -> anyhow::Result<()>,
    pub uninstall: fn(&std::path::Path) -> anyhow::Result<bool>,
    pub post_install_host: Option<fn()>,
    pub selected_agent_hooks: Option<SelectedAgentHooks>,
    pub format: SidecarFormat,
    pub events: &'static [SidecarHookEvent],
    /// Files this agent writes beside its host config, beyond `host_config_subpath`.
    pub sibling_settings: &'static [SiblingSettings],
    /// What [`Self::post_install_host`] does beyond the files, in the words of
    /// whoever wrote it. A post-install hook can change launcher state, which is
    /// not a file AoE resolves, so the consent surfaces have to name it.
    pub post_install_note: Option<&'static str>,
}

#[derive(Debug)]
pub struct SelectedAgentHooks {
    pub flag: &'static str,
    pub resolve_config_file: fn(&std::path::Path, &str) -> std::path::PathBuf,
}

/// A file an installer writes beside its host config. The consent disclosure
/// cannot derive these, so the installer names them.
#[derive(Debug)]
pub struct SiblingSettings {
    /// What the file holds, for the disclosure line.
    pub label: &'static str,
    /// File name, resolved against the config path's parent.
    pub file: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarFormat {
    HermesYaml,
    KiroJson,
    KimiToml,
    VibeToml,
}

pub struct AgentDef<'a> {
    pub name: &'a str,
    /// How copy names the agent; `name` is the tool id.
    pub display_name: &'a str,
    pub binary: &'a str,
    /// Alternative executable names accepted when `binary` is not installed.
    pub fallback_binaries: &'a [&'a str],
    /// Must not be combined with `ResumeStrategy::Subcommand`, which inserts after the binary.
    pub launch_subcommand: Option<&'a str>,
    pub aliases: &'a [&'a str],
    pub detection: DetectionMethod<'a>,
    pub yolo: Option<YoloMode<'a>>,
    /// Set when this agent's `yolo` and `fork_strategy` each declare a legacy
    /// and a current arm, so a launch resolves both against the installed
    /// binary. Declaring it once keeps the two from disagreeing.
    pub spans_agent_generations: bool,
    pub instruction_flag: Option<&'a str>,
    /// One argv token placed before the prompt; never contains a `{}` placeholder.
    pub oneshot_flag: Option<&'a str>,
    pub model_flag: Option<&'a str>,
    pub set_default_command: bool,
    pub detect_status: fn(&str) -> Status,
    pub container_env: &'a [(&'a str, &'a str)],
    pub hook_config: Option<AgentHookConfig<'a>>,
    /// Declared folder trust, written for plugin declarations only; native agents, the
    /// bundled Claude fallback included, write theirs through `trust_host_project`.
    pub trust: Option<&'a aoe_plugin_api::agent_integration::AgentTrustDeclaration>,
    pub sidecar_hooks: Option<SidecarHooks>,
    pub session_support: Option<SessionSupport<'a>>,
    pub fork_strategy: ForkStrategy,
    /// The fork reads the parent's transcript on the host, so a sandboxed parent cannot fork.
    pub fork_host_only: bool,
    pub host_only: bool,
    /// Delay before Enter, for agents whose paste-burst detection swallows a fast Enter.
    pub send_keys_enter_delay_ms: u64,
    /// Case-insensitive screen text that shows the agent's input box is up;
    /// any one suffices. Empty means readiness cannot be told from a dialog.
    pub ready_markers: &'a [&'a str],
    pub install_hint: &'a str,
    pub permission_response: Option<PermissionResponse<'a>>,
    pub lifecycle: AgentLifecycle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyToken<'a> {
    Literal(&'a str),
    Named(&'a str),
}

#[derive(Clone, Copy, Debug)]
pub struct PermissionResponse<'a> {
    pub allow: &'a [KeyToken<'a>],
    pub allow_always: Option<&'a [KeyToken<'a>]>,
    pub deny: &'a [KeyToken<'a>],
}

const fn hook(name: &'static str, status: HookStatus) -> HookEvent<'static> {
    HookEvent {
        name,
        matcher: None,
        status: Some(status),
        identity_field: None,
        waiting_tools: ToolNames::Static(&[]),
    }
}

const fn matched_hook(
    name: &'static str,
    matcher: &'static str,
    status: HookStatus,
) -> HookEvent<'static> {
    HookEvent {
        matcher: Some(matcher),
        ..hook(name, status)
    }
}

const fn sidecar(name: &'static str, status: HookStatus) -> SidecarHookEvent {
    SidecarHookEvent {
        name,
        matcher: None,
        status,
        identity_field: None,
    }
}

const fn matched_sidecar(
    name: &'static str,
    matcher: &'static str,
    status: HookStatus,
) -> SidecarHookEvent {
    SidecarHookEvent {
        matcher: Some(matcher),
        ..sidecar(name, status)
    }
}

/// generation_id is turn-scoped and must never be used as resume identity.
const CURSOR_HOOK_EVENTS: &[SidecarHookEvent] = &[
    SidecarHookEvent {
        identity_field: Some(HookIdentityField::ConversationIdOrSessionId),
        ..sidecar("beforeSubmitPrompt", HookStatus::Running)
    },
    sidecar("stop", HookStatus::Idle),
];

const QWEN_HOOK_EVENTS: &[HookEvent<'static>] = &[
    hook("PreToolUse", HookStatus::Running),
    hook("UserPromptSubmit", HookStatus::Running),
    hook("PostToolUse", HookStatus::Running),
    hook("Stop", HookStatus::Idle),
    matched_hook(
        "Notification",
        "permission_prompt|elicitation_dialog",
        HookStatus::Waiting,
    ),
];

const CODEX_HOOK_EVENTS: &[HookEvent<'static>] = &[
    // Codex's SessionStart payload carries a top-level string `session_id`
    // (alongside `transcript_path`, `cwd`, `hook_event_name`), so the pane can
    // publish its own conversation the way Claude's does instead of leaving
    // host capture to a shared-store scan. Codex fires it when the
    // conversation starts, at the first turn rather than at launch, so the id
    // appears once the user has sent a prompt. The existing idle status writer
    // on this event is kept alongside the publisher.
    HookEvent {
        identity_field: Some(HookIdentityField::SessionId),
        ..hook("SessionStart", HookStatus::Idle)
    },
    hook("UserPromptSubmit", HookStatus::Running),
    hook("PreToolUse", HookStatus::Running),
    hook("PermissionRequest", HookStatus::Waiting),
    hook("PostToolUse", HookStatus::Running),
    hook("Stop", HookStatus::Idle),
];

const GEMINI_HOOK_EVENTS: &[HookEvent<'static>] = &[
    hook("BeforeTool", HookStatus::Running),
    hook("BeforeAgent", HookStatus::Running),
    hook("AfterAgent", HookStatus::Idle),
    matched_hook("Notification", "ToolPermission", HookStatus::Waiting),
];

pub(crate) const HERMES_SIDECAR_EVENTS: &[SidecarHookEvent] = &[
    // Fires every foreground turn, so the id follows `/new`, `/resume` and compression rotation.
    // Tool events carry no `platform` and cannot tell a subagent apart.
    SidecarHookEvent {
        identity_field: Some(HookIdentityField::HermesForegroundSessionId),
        ..sidecar("pre_llm_call", HookStatus::Running)
    },
    sidecar("pre_tool_call", HookStatus::Running),
    sidecar("post_llm_call", HookStatus::Idle),
    sidecar("pre_approval_request", HookStatus::Waiting),
    sidecar("post_approval_response", HookStatus::Running),
    sidecar("on_session_end", HookStatus::Idle),
];

pub(crate) const KIRO_SIDECAR_EVENTS: &[SidecarHookEvent] = &[
    sidecar("preToolUse", HookStatus::Running),
    sidecar("userPromptSubmit", HookStatus::Running),
    sidecar("stop", HookStatus::Idle),
];

pub(crate) const KIMI_SIDECAR_EVENTS: &[SidecarHookEvent] = &[
    sidecar("UserPromptSubmit", HookStatus::Running),
    sidecar("PreToolUse", HookStatus::Running),
    sidecar("PermissionRequest", HookStatus::Waiting),
    sidecar("PermissionResult", HookStatus::Running),
    sidecar("Stop", HookStatus::Idle),
    sidecar("StopFailure", HookStatus::Idle),
];

/// Subagents fire `pre_agent` and `post_agent` with their own session; the `main` matcher
/// keeps only the pane's root agent. `session_start` never fires for a subagent and fires again
/// on `/clear`, resume and fork, so the identity follows the conversation the pane shows.
pub(crate) const VIBE_SIDECAR_EVENTS: &[SidecarHookEvent] = &[
    SidecarHookEvent {
        identity_field: Some(HookIdentityField::SessionId),
        ..sidecar("session_start", HookStatus::Idle)
    },
    matched_sidecar("pre_agent", "main", HookStatus::Running),
    sidecar("pre_tool", HookStatus::Running),
    sidecar("post_tool", HookStatus::Running),
    matched_sidecar(
        "notification",
        "re:approval_requested|question_asked",
        HookStatus::Waiting,
    ),
    matched_sidecar("post_agent", "main", HookStatus::Idle),
];

const fn session_support(
    resume: ResumeStrategy<'static>,
    backend: SessionCaptureBackend,
    host: SessionCaptureContext,
    sandbox: SessionCaptureContext,
) -> Option<SessionSupport<'static>> {
    Some(SessionSupport {
        resume,
        capture: Some(SessionCaptureSpec {
            backend,
            host,
            sandbox,
        }),
    })
}

const fn resume_only(resume: ResumeStrategy<'static>) -> Option<SessionSupport<'static>> {
    Some(SessionSupport {
        resume,
        capture: None,
    })
}

const fn json_hooks(
    settings_rel_path: &'static str,
    events: &'static [HookEvent<'static>],
    format: HookFormat,
) -> Option<AgentHookConfig<'static>> {
    Some(AgentHookConfig {
        settings_rel_path,
        config_dir_env_var: None,
        events,
        format,
        strict: false,
    })
}

/// Defaults shared by every registry entry; each entry overrides what differs.
const fn agent(
    name: &'static str,
    binary: &'static str,
    install_hint: &'static str,
) -> AgentDef<'static> {
    AgentDef {
        name,
        display_name: name,
        binary,
        fallback_binaries: &[],
        launch_subcommand: None,
        aliases: &[],
        detection: DetectionMethod::Which(binary),
        yolo: None,
        spans_agent_generations: false,
        instruction_flag: None,
        oneshot_flag: None,
        model_flag: None,
        set_default_command: false,
        detect_status: status_detection::detect_hook_only_status,
        container_env: &[],
        hook_config: None,
        trust: None,
        sidecar_hooks: None,
        session_support: None,
        fork_strategy: ForkStrategy::Unsupported,
        fork_host_only: false,
        host_only: false,
        send_keys_enter_delay_ms: 0,
        ready_markers: &[],
        install_hint,
        permission_response: None,
        lifecycle: AgentLifecycle::Active,
    }
}

pub static AGENTS: &[AgentDef<'static>] = &[
    AgentDef {
        oneshot_flag: Some("run"),
        aliases: &["open-code"],
        // 2.x dropped the inlined permission object and the root fork flag, and
        // serves the fork endpoint under `/api` where 1.x used no prefix, so
        // both generations are declared and the launch resolves against the one
        // the installed build speaks.
        yolo: Some(YoloMode::EitherGeneration {
            legacy: &YoloMode::EnvVar("OPENCODE_PERMISSION", r#"{"*":"allow"}"#),
            current: &YoloMode::CliFlag("--auto"),
        }),
        set_default_command: true,
        detect_status: status_detection::detect_opencode_status,
        session_support: session_support(
            ResumeStrategy::Flag("--session"),
            SessionCaptureBackend::OpenCode,
            SessionCaptureContext::Preassigned,
            SessionCaptureContext::Unsupported,
        ),
        fork_strategy: ForkStrategy::EitherGeneration {
            legacy: &ForkStrategy::Flag("--fork"),
            current: &ForkStrategy::ServeFork,
        },
        spans_agent_generations: true,
        ready_markers: &["ask anything"],
        permission_response: Some(PermissionResponse {
            allow: &[KeyToken::Named("Enter")],
            allow_always: Some(&[
                KeyToken::Named("Right"),
                KeyToken::Named("Enter"),
                KeyToken::Named("Enter"),
            ]),
            deny: &[
                KeyToken::Named("Right"),
                KeyToken::Named("Right"),
                KeyToken::Named("Enter"),
            ],
        }),
        display_name: "OpenCode",
        ..agent(
            "opencode",
            "opencode",
            "curl -fsSL https://opencode.ai/install | bash",
        )
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        aliases: &["mistral-vibe"],
        detection: DetectionMethod::RunWithArg("vibe", "--version"),
        yolo: Some(YoloMode::CliFlag("--agent auto-approve")),
        detect_status: status_detection::detect_vibe_status,
        sidecar_hooks: Some(SidecarHooks {
            host_config_subpath: ".vibe/hooks.toml",
            sandbox_config_subpath: ".vibe/sandbox/hooks.toml",
            install: crate::hooks::install_vibe_hooks_with_events,
            uninstall: crate::hooks::uninstall_vibe_hooks,
            post_install_host: None,
            selected_agent_hooks: None,
            format: SidecarFormat::VibeToml,
            events: VIBE_SIDECAR_EVENTS,
            sibling_settings: &[],
            post_install_note: None,
        }),
        // A sandbox publishes its id too, but managed resume cannot attest a Vibe store
        // inside a container yet, so a captured id would only make the restart refuse.
        session_support: session_support(
            ResumeStrategy::Flag("--resume"),
            SessionCaptureBackend::HookSidecar,
            SessionCaptureContext::PaneScoped,
            SessionCaptureContext::Unsupported,
        ),
        display_name: "Mistral Vibe",
        ..agent("vibe", "vibe", "pip install mistral-vibe")
    },
    AgentDef {
        oneshot_flag: Some("exec"),
        yolo: Some(YoloMode::CliFlag(
            "--dangerously-bypass-approvals-and-sandbox",
        )),
        instruction_flag: Some("--config developer_instructions={}"),
        set_default_command: true,
        detect_status: status_detection::detect_codex_status,
        hook_config: json_hooks(
            ".codex/hooks.json",
            CODEX_HOOK_EVENTS,
            HookFormat::CodexJson,
        ),
        session_support: session_support(
            ResumeStrategy::Subcommand("resume"),
            SessionCaptureBackend::Codex,
            // Host: the `SessionStart` hook publishes into the pane's sidecar.
            // Sandbox: the isolated managed store, as before.
            SessionCaptureContext::PaneScoped,
            SessionCaptureContext::ManagedExclusiveStore,
        ),
        fork_strategy: ForkStrategy::CodexFork,
        // Codex's 120ms paste-burst window swallows an earlier Enter.
        send_keys_enter_delay_ms: 150,
        permission_response: Some(PermissionResponse {
            allow: &[KeyToken::Literal("y")],
            allow_always: Some(&[KeyToken::Literal("a")]),
            deny: &[KeyToken::Literal("d")],
        }),
        display_name: "Codex",
        ..agent("codex", "codex", "npm install -g @openai/codex")
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        yolo: Some(YoloMode::CliFlag("--approval-mode yolo")),
        detect_status: status_detection::detect_gemini_status,
        hook_config: json_hooks(
            ".gemini/settings.json",
            GEMINI_HOOK_EVENTS,
            HookFormat::JsonSettings,
        ),
        session_support: session_support(
            ResumeStrategy::Flag("--resume"),
            SessionCaptureBackend::Gemini,
            SessionCaptureContext::Unsupported,
            SessionCaptureContext::ManagedExclusiveStore,
        ),
        lifecycle: AgentLifecycle::Deprecated {
            since: "2026-06-18",
            note: "consumer accounts cut off by Google; enterprise/API-key remain valid",
            replacement: Some("antigravity"),
        },
        display_name: "Gemini CLI",
        ..agent("gemini", "gemini", "npm install -g @google/gemini-cli")
    },
    AgentDef {
        fallback_binaries: &["cursor-agent"],
        aliases: &["agent"],
        yolo: Some(YoloMode::CliFlag("--yolo")),
        detect_status: status_detection::detect_cursor_status,
        container_env: &[("CURSOR_CONFIG_DIR", "/root/.cursor")],
        sidecar_hooks: Some(SidecarHooks {
            host_config_subpath: ".cursor/hooks.json",
            sandbox_config_subpath: ".cursor/sandbox/hooks.json",
            install: crate::hooks::install_cursor_hooks_with_events,
            uninstall: crate::hooks::uninstall_cursor_hooks,
            post_install_host: None,
            selected_agent_hooks: None,
            format: SidecarFormat::KiroJson,
            events: CURSOR_HOOK_EVENTS,
            sibling_settings: &[],
            post_install_note: None,
        }),
        session_support: session_support(
            ResumeStrategy::Flag("--resume"),
            SessionCaptureBackend::HookSidecar,
            SessionCaptureContext::PaneScoped,
            SessionCaptureContext::PaneScoped,
        ),
        display_name: "Cursor",
        ..agent("cursor", "agent", "see https://docs.cursor.com/cli")
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        aliases: &["github-copilot"],
        yolo: Some(YoloMode::CliFlag("--yolo")),
        detect_status: status_detection::detect_copilot_status,
        container_env: &[("COPILOT_CONFIG_DIR", "/root/.copilot")],
        session_support: resume_only(ResumeStrategy::Flag("--session-id")),
        display_name: "Copilot CLI",
        ..agent(
            "copilot",
            "copilot",
            "see https://docs.github.com/en/copilot/github-copilot-in-the-cli",
        )
    },
    AgentDef {
        yolo: Some(YoloMode::AlwaysYolo),
        detect_status: status_detection::detect_pi_status,
        container_env: &[("PI_CODING_AGENT_DIR", "/root/.pi/agent")],
        // `--session-id` pins a new id; `--session` only resumes an existing one.
        session_support: session_support(
            ResumeStrategy::FlagPair {
                existing: "--session",
                new_session: "--session-id",
            },
            SessionCaptureBackend::Pi,
            SessionCaptureContext::PaneScoped,
            SessionCaptureContext::PaneScoped,
        ),
        fork_strategy: ForkStrategy::PiFork,
        display_name: "Pi",
        ..agent(
            "pi",
            "pi",
            "npm install -g @earendil-works/pi-coding-agent",
        )
    },
    AgentDef {
        aliases: &["factory-droid"],
        yolo: Some(YoloMode::CliFlag("--skip-permissions-unsafe")),
        detect_status: status_detection::detect_droid_status,
        display_name: "Factory Droid",
        ..agent("droid", "droid", "npm install -g droid")
    },
    AgentDef {
        yolo: Some(YoloMode::CliFlag("--yolo")),
        detect_status: status_detection::detect_hermes_status,
        container_env: &[("HERMES_ACCEPT_HOOKS", "1")],
        sidecar_hooks: Some(SidecarHooks {
            host_config_subpath: ".hermes/config.yaml",
            sandbox_config_subpath: ".hermes/sandbox/config.yaml",
            install: crate::hooks::install_hermes_hooks_with_events,
            uninstall: crate::hooks::uninstall_hermes_hooks,
            post_install_host: None,
            selected_agent_hooks: None,
            format: SidecarFormat::HermesYaml,
            events: HERMES_SIDECAR_EVENTS,
            sibling_settings: &[SiblingSettings {
                label: "Hermes shell-hook consent allowlist",
                file: crate::hooks::HERMES_ALLOWLIST_FILE,
            }],
            post_install_note: None,
        }),
        session_support: session_support(
            ResumeStrategy::Flag("--resume"),
            SessionCaptureBackend::Hermes,
            SessionCaptureContext::PaneScoped,
            SessionCaptureContext::ManagedExclusiveStore,
        ),
        display_name: "Hermes",
        ..agent(
            "hermes",
            "hermes",
            "curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh | bash",
        )
    },
    AgentDef {
        launch_subcommand: Some("chat"),
        aliases: &["kiro-cli"],
        yolo: Some(YoloMode::CliFlag("--trust-all-tools")),
        container_env: &[("KIRO_CONFIG_DIR", "/root/.kiro")],
        sidecar_hooks: Some(SidecarHooks {
            host_config_subpath: crate::hooks::KIRO_HOOKS_AGENT_FILE,
            sandbox_config_subpath: ".kiro/sandbox/agents/aoe-hooks.json",
            install: crate::hooks::install_kiro_hooks_with_events,
            uninstall: crate::hooks::uninstall_kiro_hooks,
            post_install_host: Some(crate::hooks::set_kiro_default_agent_if_builtin),
            selected_agent_hooks: Some(SelectedAgentHooks {
                flag: "--agent",
                resolve_config_file: crate::hooks::resolve_kiro_agent_file,
            }),
            format: SidecarFormat::KiroJson,
            events: KIRO_SIDECAR_EVENTS,
            sibling_settings: &[],
            post_install_note: Some(crate::hooks::KIRO_DEFAULT_AGENT_NOTE),
        }),
        display_name: "Kiro CLI",
        ..agent(
            "kiro",
            "kiro-cli",
            "curl -fsSL https://cli.kiro.dev/install | bash",
        )
    },
    AgentDef {
        yolo: Some(YoloMode::CliFlag("--yolo")),
        instruction_flag: Some("--append-system-prompt {}"),
        detect_status: status_detection::detect_qwen_status,
        hook_config: json_hooks(
            ".qwen/settings.json",
            QWEN_HOOK_EVENTS,
            HookFormat::JsonSettings,
        ),
        display_name: "Qwen Code",
        ..agent("qwen", "qwen", "npm install -g @qwen-code/qwen-code")
    },
    AgentDef {
        aliases: &["agy"],
        yolo: Some(YoloMode::CliFlag("--dangerously-skip-permissions")),
        detect_status: status_detection::detect_antigravity_status,
        display_name: "Antigravity CLI",
        ..agent(
            "antigravity",
            "agy",
            "curl -fsSL https://antigravity.google/cli/install.sh | bash",
        )
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        aliases: &["kimi-code"],
        yolo: Some(YoloMode::CliFlag("--yolo")),
        container_env: &[("KIMI_CODE_HOME", "/root/.kimi-code")],
        sidecar_hooks: Some(SidecarHooks {
            host_config_subpath: ".kimi-code/config.toml",
            sandbox_config_subpath: ".kimi-code/sandbox/config.toml",
            install: crate::hooks::install_kimi_hooks_with_events,
            uninstall: crate::hooks::uninstall_kimi_hooks,
            post_install_host: None,
            selected_agent_hooks: None,
            format: SidecarFormat::KimiToml,
            events: KIMI_SIDECAR_EVENTS,
            sibling_settings: &[],
            post_install_note: None,
        }),
        session_support: session_support(
            ResumeStrategy::Flag("--session"),
            SessionCaptureBackend::Kimi,
            SessionCaptureContext::Unsupported,
            SessionCaptureContext::ManagedExclusiveStore,
        ),
        display_name: "Kimi Code",
        ..agent(
            "kimi",
            "kimi",
            "curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash",
        )
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        detect_status: status_detection::detect_native_only_status,
        yolo: Some(YoloMode::AlwaysYolo),
        instruction_flag: Some("--append-system-prompt {}"),
        container_env: &[(
            "PRIME_AGENT_CODING_AGENT_DIR",
            crate::session::config::container_config::PRIME_AGENT_DIR_IN_CONTAINER,
        )],
        session_support: session_support(
            ResumeStrategy::Flag("--resume"),
            SessionCaptureBackend::PrimeAgent,
            SessionCaptureContext::Unsupported,
            SessionCaptureContext::ManagedExclusiveStore,
        ),
        fork_strategy: ForkStrategy::ValueFlag("--fork"),
        display_name: "Prime Agent",
        ..agent(
            "prime-agent",
            "prime-agent",
            "curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh | sh",
        )
    },
    // Neutral stand-in for core tests; keep last so settings indices stay stable.
    #[cfg(feature = "e2e-tests")]
    AgentDef {
        host_only: true,
        display_name: "Fake Agent",
        ..agent("fake-agent", "fake-agent", "test-only agent, nothing to install")
    },
];

impl<'a> AgentDef<'a> {
    /// Whether a fork can run in this context. A host-only fork needs a host
    /// parent, and a `ValueFlag` fork leaves the child id to the agent, so it
    /// needs a capture context that can read it.
    pub fn can_fork_in(&self, sandboxed: bool) -> bool {
        if sandboxed && self.fork_host_only {
            return false;
        }
        if !matches!(self.fork_strategy, ForkStrategy::ValueFlag(_)) {
            return true;
        }
        self.captures_minted_child_in(sandboxed)
    }

    /// Whether a child id this agent mints after launch can be captured in
    /// this context.
    pub fn captures_minted_child_in(&self, sandboxed: bool) -> bool {
        self.session_support
            .and_then(|support| support.capture)
            .is_some_and(|capture| {
                if sandboxed {
                    capture.sandbox
                } else {
                    capture.host
                }
                .captures_minted_child()
            })
    }

    pub fn lifecycle_label(&self) -> Option<&'static str> {
        match self.lifecycle {
            AgentLifecycle::Active => None,
            AgentLifecycle::Deprecated { .. } => Some("deprecated"),
        }
    }

    pub fn lifecycle_notice(&self) -> Option<String> {
        self.lifecycle.notice()
    }

    /// `codex exec` refuses to run outside a trusted git repo without `--skip-git-repo-check`.
    pub fn oneshot_extra_args(&self) -> &'static [&'static str] {
        match self.name {
            "codex" => &["--skip-git-repo-check"],
            _ => &[],
        }
    }

    pub fn oneshot_trailing_args(&self) -> &'static [&'static str] {
        match self.name {
            "copilot" => &["-s", "--allow-all-tools", "--no-ask-user"],
            // Programmatic mode inherits the configured agent, which may edit files unasked.
            "vibe" => &["--disabled-tools", "*"],
            _ => &[],
        }
    }

    pub fn oneshot_model_flag(&self) -> Option<&str> {
        self.model_flag.or(match self.name {
            "claude" | "copilot" | "prime-agent" | "vibe" => Some("--model"),
            "codex" | "gemini" | "opencode" | "kimi" => Some("-m"),
            _ => None,
        })
    }

    /// Stable, non-dated aliases only: AoE pins no CLI version.
    pub fn oneshot_cheap_model(&self) -> Option<&'static str> {
        match self.name {
            "claude" => Some("haiku"),
            _ => None,
        }
    }

    /// Value-binding `-p` (copilot, gemini, kimi, vibe) takes the prompt as its value, so model
    /// args must trail the prompt.
    pub fn oneshot_flag_binds_prompt(&self) -> bool {
        matches!(self.name, "copilot" | "gemini" | "kimi" | "vibe")
    }

    /// Documented flag naming the agent's own session at launch. Gated by
    /// [`Self::supported_session_name_flag`], since an older install rejects it and exits.
    fn session_name_flag(&self) -> Option<&'static str> {
        match self.name {
            "claude" => Some("--name"),
            _ => None,
        }
    }

    /// The launch's help must advertise a session-name flag before injection.
    pub(crate) fn supported_session_name_flag(
        &self,
        command: &std::process::Command,
    ) -> Option<&'static str> {
        let flag = self.session_name_flag()?;
        with_agent_help(command, false, |help| help_advertises_flag(help, flag)).then_some(flag)
    }

    /// Flag keeping the agent's app server inside the launched process. A shared daemon runs
    /// hooks under the env of the pane that spawned it, so every session's status lands on that
    /// pane's `AOE_INSTANCE_ID`. `command` is the launch's own executable and environment: older
    /// installs reject the flag. `options` are the arguments before any `--`; the flag is
    /// withheld when they name a subcommand that does not define it.
    pub(crate) fn supported_no_daemon_flag(
        &self,
        command: &std::process::Command,
        options: &[String],
    ) -> Option<&'static str> {
        let flag = match self.name {
            "codex" => "--no-daemon",
            _ => return None,
        };
        // After an explicit `resume` or `fork`, later positionals are operands (a session id or
        // prompt) that may spell a subcommand name. A root prompt does not shield a later
        // subcommand: Codex still dispatches it.
        let mut mode_known = false;
        let mut words = options.iter().peekable();
        while let Some(word) = words.next() {
            // A remote TUI has no local app server, and Codex rejects the combination.
            if word == "--remote" || word.starts_with("--remote=") {
                return None;
            } else if CODEX_VALUE_OPTIONS.contains(&word.as_str()) {
                words.next();
            } else if CODEX_VARIADIC_OPTIONS.contains(&word.as_str()) {
                while words.next_if(|next| !next.starts_with('-')).is_some() {}
            } else if !word.starts_with('-') && !mode_known {
                if CODEX_NON_TUI_SUBCOMMANDS.contains(&word.as_str()) {
                    return None;
                }
                mode_known = matches!(word.as_str(), "resume" | "fork");
            }
        }
        agent_help_advertises(command, flag).then_some(flag)
    }

    /// Primary binary followed by any fallback executable names.
    pub fn candidate_binaries(&self) -> impl Iterator<Item = &'a str> + '_ {
        std::iter::once(self.binary).chain(self.fallback_binaries.iter().copied())
    }

    /// Whether `program` matches the agent's primary binary or any fallback binary.
    pub fn matches_binary(&self, program: &str) -> bool {
        self.candidate_binaries().any(|bin| bin == program)
    }

    /// Executable name to launch on the host: prefers `binary`, falls back to
    /// the first entry in `fallback_binaries` found on `PATH` or discovered by
    /// the login-shell probe, or `binary` if none resolve.
    pub fn resolved_binary(&self) -> &'a str {
        if self.fallback_binaries.is_empty() || which::which(self.binary).is_ok() {
            return self.binary;
        }
        if let Some(found) = self
            .fallback_binaries
            .iter()
            .copied()
            .find(|bin| which::which(bin).is_ok())
        {
            return found;
        }
        if let Some(discovered) = crate::tmux::discovered_agent_binary(self.name) {
            if let Some(candidate) = self.candidate_binaries().find(|bin| *bin == discovered) {
                return candidate;
            }
        }
        self.binary
    }

    pub fn primary_launch_base_command(&self) -> String {
        match self.launch_subcommand {
            Some(sub) => format!("{} {}", self.binary, sub),
            None => self.binary.to_string(),
        }
    }

    pub fn launch_base_command(&self) -> String {
        let binary = self.resolved_binary();
        match self.launch_subcommand {
            Some(sub) => format!("{} {}", binary, sub),
            None => binary.to_string(),
        }
    }
}

/// Resolve generations from help using the launch's explicit, complete environment.
pub fn agent_generation_for(agent: &AgentDef, command: &std::process::Command) -> AgentGeneration {
    if !agent.spans_agent_generations {
        return AgentGeneration::Current;
    }
    with_agent_help(command, false, agent_generation_from_help)
}

pub(crate) fn agent_generation_from_help(help: &str) -> AgentGeneration {
    // Late 1.x builds also advertise --auto; only --fork distinguishes them.
    if help_advertises_flag(help, LEGACY_GENERATION_MARKER) {
        return AgentGeneration::Legacy;
    }
    if help.trim().is_empty() {
        tracing::warn!(target: "session.create",
            "agent --help did not answer, so its generation cannot be established; \
             launch features that depend on it are refused");
        return AgentGeneration::Unknown;
    }
    AgentGeneration::Current
}

/// Inspect help under the executable's lock without copying its text.
fn with_agent_help<R>(
    command: &std::process::Command,
    cache_success: bool,
    inspect: impl FnOnce(&str) -> R,
) -> R {
    let Ok(program) = std::fs::canonicalize(command.get_program()) else {
        return inspect("");
    };
    let Ok(metadata) = std::fs::metadata(&program) else {
        return inspect("");
    };
    let key = (program, metadata.modified().ok(), metadata.len());
    let cache = HELP_PROBES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key)
        .or_default()
        .clone();
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let probe_cwd = command.get_current_dir().is_none().then(std::env::temp_dir);
    let launch_cwd = match command.get_current_dir() {
        Some(cwd) if cwd.is_absolute() => std::borrow::Cow::Borrowed(cwd),
        cwd => {
            let Ok(current) = std::env::current_dir() else {
                return inspect("");
            };
            std::borrow::Cow::Owned(match cwd {
                Some(cwd) => current.join(cwd),
                None => current,
            })
        }
    };
    cache.with_help(
        HelpContext {
            command,
            launch_cwd: &launch_cwd,
            probe_cwd: probe_cwd.as_deref(),
        },
        cache_success,
        std::time::Instant::now,
        |timeout| {
            run_agent_help(
                command,
                &launch_cwd,
                probe_cwd.as_deref().unwrap_or(&launch_cwd),
                timeout,
            )
        },
        inspect,
    )
}

/// Codex subcommands, and their aliases, outside the interactive TUI. `--no-daemon` is defined on
/// the TUI, `resume` and `fork` only; the others reject it.
const CODEX_NON_TUI_SUBCOMMANDS: &[&str] = &[
    "agents",
    "exec",
    "e",
    "review",
    "login",
    "logout",
    "mcp",
    "mcp-server",
    "plugin",
    "app-server",
    "remote-control",
    "app",
    "completion",
    "update",
    "doctor",
    "sandbox",
    "debug",
    "apply",
    "a",
    "queue",
    "archive",
    "delete",
    "migrate-rollouts",
    "unarchive",
    "cloud",
    "cloud-tasks",
    "execpolicy",
    "responses-api-proxy",
    "stdio-to-uds",
    "tcp-tunnel",
    "exec-server",
    "features",
    "help",
];

/// Codex options that take their value as the next word, which is not a subcommand.
const CODEX_VALUE_OPTIONS: &[&str] = &[
    "-c",
    "--config",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "-m",
    "--model",
    "--local-provider",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "--add-dir",
    "-a",
    "--ask-for-approval",
];

/// Codex options that take every following word up to the next flag.
const CODEX_VARIADIC_OPTIONS: &[&str] = &["-i", "--image"];

/// A flag the older generation's help lists and the current one's does not.
const LEGACY_GENERATION_MARKER: &str = "--fork";

impl AgentDef<'_> {
    /// Probe the executable and environment AoE itself would launch.
    pub fn detected_generation(&self) -> AgentGeneration {
        if !self.spans_agent_generations {
            return AgentGeneration::Current;
        }
        let program = which::which(self.binary).unwrap_or_else(|_| self.binary.into());
        agent_generation_for(self, &ambient_help_command(&program))
    }
}

fn help_advertises_flag(help: &str, flag: &str) -> bool {
    help.match_indices(flag).any(|(index, _)| {
        help[index + flag.len()..]
            .chars()
            .next()
            .is_none_or(|next| next.is_whitespace() || next == '=' || next == ',')
    })
}

fn ambient_help_command(program: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.env_clear().envs(std::env::vars_os());
    command
}

fn help_environment(
    command: &std::process::Command,
) -> impl Iterator<Item = (&std::ffi::OsStr, &std::ffi::OsStr)> {
    command
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
}

fn run_agent_help(
    command: &std::process::Command,
    launch_cwd: &std::path::Path,
    cwd: &std::path::Path,
    timeout: std::time::Duration,
) -> Option<String> {
    let mut cmd = std::process::Command::new(command.get_program());
    cmd.arg("--help")
        .env_clear()
        .envs(help_environment(command));
    if command.get_current_dir().is_none() {
        if let Some((_, path)) = help_environment(command).find(|(key, path)| {
            *key == "PATH" && std::env::split_paths(path).any(|entry| entry.is_relative())
        }) {
            let resolved = std::env::join_paths(std::env::split_paths(path).map(|entry| {
                if entry.is_absolute() {
                    entry
                } else {
                    launch_cwd.join(entry)
                }
            }))
            .ok()?;
            cmd.env("PATH", resolved);
        }
    }
    cmd.stdin(std::process::Stdio::null()).current_dir(cwd);
    crate::process::run_with_timeout(&mut cmd, timeout)
        .ok()
        .flatten()
        .filter(|output| output.status.success())
        .map(|output| {
            let bytes = if output.stdout.is_empty() {
                output.stderr
            } else if output.stderr.is_empty() {
                output.stdout
            } else {
                let mut bytes = output.stdout;
                bytes.reserve(output.stderr.len() + 1);
                bytes.push(b'\n');
                bytes.extend(output.stderr);
                bytes
            };
            String::from_utf8(bytes)
                .unwrap_or_else(|error| String::from_utf8_lossy(&error.into_bytes()).into_owned())
        })
}

#[derive(Clone, Copy)]
struct HelpContext<'a> {
    command: &'a std::process::Command,
    launch_cwd: &'a std::path::Path,
    probe_cwd: Option<&'a std::path::Path>,
}

struct CachedHelp {
    program: std::ffi::OsString,
    launch_cwd: std::path::PathBuf,
    // Unbound probes relocate to temp; explicit probes use launch_cwd.
    probe_cwd: Option<std::path::PathBuf>,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    answer: HelpAnswer,
}

enum HelpAnswer {
    Available(String),
    RetryAt(std::time::Instant),
}

#[derive(Default)]
struct ProgramHelpCache {
    contexts: Vec<CachedHelp>,
}

impl ProgramHelpCache {
    fn with_help<R>(
        &mut self,
        context: HelpContext<'_>,
        cache_success: bool,
        clock: impl Fn() -> std::time::Instant,
        probe: impl FnOnce(std::time::Duration) -> Option<String>,
        inspect: impl FnOnce(&str) -> R,
    ) -> R {
        let HelpContext {
            command,
            launch_cwd,
            probe_cwd,
        } = context;
        let now = clock();
        self.contexts
            .retain(|cached| !matches!(cached.answer, HelpAnswer::RetryAt(at) if now >= at));
        let index = self.contexts.iter().position(|cached| {
            cached.program == command.get_program()
                && cached.launch_cwd == launch_cwd
                && cached.probe_cwd.as_deref() == probe_cwd
                && cached
                    .environment
                    .iter()
                    .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
                    .eq(help_environment(command))
        });
        if let Some(index) = index {
            match &self.contexts[index].answer {
                HelpAnswer::Available(help) if cache_success => return inspect(help),
                HelpAnswer::RetryAt(_) => return inspect(""),
                HelpAnswer::Available(_) => {}
            }
        }
        let help = probe(HELP_PROBE_TIMEOUT).filter(|help| !help.trim().is_empty());
        if !cache_success {
            if let Some(help) = &help {
                if let Some(index) = index {
                    self.contexts.swap_remove(index);
                }
                return inspect(help);
            }
        }
        let answer = match help {
            Some(help) => HelpAnswer::Available(help),
            None => {
                tracing::warn!(target: "session.create", timeout_secs = HELP_PROBE_TIMEOUT.as_secs(),
                    "agent --help did not answer; this launch context cools down before retrying");
                HelpAnswer::RetryAt(clock() + HELP_RETRY_COOLDOWN)
            }
        };
        let index = if let Some(index) = index {
            self.contexts[index].answer = answer;
            index
        } else {
            self.contexts.push(CachedHelp {
                program: command.get_program().to_owned(),
                launch_cwd: launch_cwd.to_owned(),
                probe_cwd: probe_cwd.map(std::path::Path::to_owned),
                environment: help_environment(command)
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
                answer,
            });
            self.contexts.len() - 1
        };
        match &self.contexts[index].answer {
            HelpAnswer::Available(help) => inspect(help),
            HelpAnswer::RetryAt(_) => inspect(""),
        }
    }
}

type SharedHelpProbe = std::sync::Arc<std::sync::Mutex<ProgramHelpCache>>;

/// The resolved executable plus its modification time and size, so an update that swaps the
/// binary behind a path, or a symlink to it, is probed afresh.
type HelpProbeKey = (std::path::PathBuf, Option<std::time::SystemTime>, u64);

static HELP_PROBES: std::sync::Mutex<BTreeMap<HelpProbeKey, SharedHelpProbe>> =
    std::sync::Mutex::new(BTreeMap::new());

/// The explicit launch environment is part of every cached answer.
fn agent_help_advertises(command: &std::process::Command, flag: &str) -> bool {
    with_agent_help(command, true, |help| help_advertises_flag(help, flag))
}

#[cfg(test)]
pub(crate) fn forget_agent_help_for_test() {
    HELP_PROBES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// Probes the `pi` that AoE's own `PATH` and working directory resolve, the executable
/// `runs_host_path_binary` compares a launch against.
fn pi_help_advertises(flag: &str) -> bool {
    get_agent("pi")
        .and_then(|agent| which::which(agent.binary).ok())
        .is_some_and(|program| agent_help_advertises(&ambient_help_command(&program), flag))
}

/// Whether the opencode at `program` has `--standalone` (2.x), which runs one command on a
/// private server instead of the shared background service. Asked from `cwd`, the launch
/// directory, because a version-manager shim picks its install by directory.
pub(crate) fn opencode_supports_standalone(
    program: &std::path::Path,
    cwd: &std::path::Path,
) -> bool {
    let mut command = ambient_help_command(program);
    command.current_dir(cwd);
    // Uncached on success, like the generation probe: a shim can change what it runs.
    with_agent_help(&command, false, |help| {
        help_advertises_flag(help, "--standalone")
    })
}

pub(crate) fn pi_supports_extension_flag() -> bool {
    pi_help_advertises("--extension")
}

pub(crate) fn pi_supports_session_id_flag() -> bool {
    pi_help_advertises("--session-id")
}

pub(crate) fn pi_supports_pinned_fork() -> bool {
    pi_help_advertises("--fork") && pi_supports_session_id_flag()
}

const HELP_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const HELP_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);

/// Every native definition, whether or not a plugin has taken it over. Bundled
/// Claude leads so pickers and defaults keep their order; the other bundled
/// fallbacks trail the table.
pub(crate) fn native_agents() -> impl Iterator<Item = &'static AgentDef<'static>> {
    let mut bundled = crate::plugin::bundled_agents::definitions();
    bundled.next().into_iter().chain(AGENTS).chain(bundled)
}

/// Whether `agent` is a native definition, not one built from a plugin declaration.
pub(crate) fn is_native(agent: &AgentDef<'_>) -> bool {
    native_agents().any(|native| std::ptr::eq(native, agent))
}

/// The trust table a plugin declaration writes. Native agents, the bundled Claude
/// fallback included, write theirs by name through `trust_host_project`.
pub(crate) fn declared_trust<'a>(
    agent: &AgentDef<'a>,
) -> Option<&'a aoe_plugin_api::agent_integration::AgentTrustDeclaration> {
    agent.trust.filter(|_| !is_native(agent))
}

/// Names of the built-in tools. Bundled fallbacks are deliberately excluded: a
/// reserved takeover would otherwise be dropped as a builtin collision.
pub(crate) fn builtin_tool_names() -> impl Iterator<Item = &'static str> {
    AGENTS.iter().map(|agent| agent.name)
}

/// `native_agents` minus the bundled fallbacks an active plugin has taken over.
pub(crate) fn listed_agents() -> impl Iterator<Item = &'static AgentDef<'static>> {
    let registry = crate::plugin::registry();
    native_agents()
        .filter(move |agent| !crate::plugin::bundled_agents::taken_over(&registry, agent.name))
}

/// Display name and install hint of `tool`: the listed native agent, else the
/// approved plugin declaration that provides it.
pub(crate) fn labels_for(tool: &str) -> Option<(String, String)> {
    if let Some(agent) = get_agent(tool) {
        return Some((agent.display_name.to_owned(), agent.install_hint.to_owned()));
    }
    crate::plugin::agent_integration::declared_agent(
        crate::plugin::registry(),
        tool,
        std::iter::empty(),
    )?
    .with_definition(|agent| (agent.display_name.to_owned(), agent.install_hint.to_owned()))
}

pub fn get_agent(name: &str) -> Option<&'static AgentDef<'static>> {
    listed_agents().find(|a| a.name == name)
}

/// The native identity for `name`, whether or not a declaration supersedes it
/// in listings. A tool keeps the identity its own contract names, so mounts,
/// stores and recovery do not depend on which plugin currently provides it.
pub(crate) fn native_definition(name: &str) -> Option<&'static AgentDef<'static>> {
    native_agents().find(|agent| agent.name == name)
}

/// The native definition a stored command runs, even while a declaration hides it.
pub(crate) fn execution_definition(
    tool: &str,
    command: &str,
) -> Option<&'static AgentDef<'static>> {
    get_agent(tool).or_else(|| {
        native_definition(tool).filter(|a| command.is_empty() || a.matches_binary(command))
    })
}

pub(crate) fn registry_lifecycle(name: &str) -> AgentLifecycle {
    get_agent(name)
        .map(|def| def.lifecycle)
        .unwrap_or(AgentLifecycle::Active)
}

/// The built-in terminal tool a structured view agent runs as; `None` for ACP-only agents.
pub fn terminal_tool_for_acp_agent(agent: &str) -> Option<&'static str> {
    let tool = if agent == "claude-code" {
        "claude"
    } else {
        agent
    };
    native_definition(tool).map(|def| def.name)
}

/// Only claude qualifies: claude-agent-acp's session id is the id `claude --resume` reads.
/// `execution_agent` is the native identity the session runs as, not its tool name.
pub fn acp_transcript_cli_resumable(execution_agent: &str, acp_agent: &str) -> bool {
    execution_agent == "claude" && matches!(acp_agent, "claude" | "claude-code")
}

fn configured_status_map<'a>(
    config: &'a crate::session::config::Config,
    agent_name: &str,
) -> Option<&'a BTreeMap<String, HookStatus>> {
    config
        .agents
        .get(agent_name)
        .map(|agent| &agent.status_map)
        .filter(|status_map| !status_map.is_empty())
}

// Duplicate events with different matchers collapse to the first default.
fn default_status_map_for_agent(agent: &AgentDef) -> BTreeMap<String, HookStatus> {
    let mut map = BTreeMap::new();
    if let Some(hook_cfg) = &agent.hook_config {
        for event in hook_cfg.events {
            if let Some(status) = event.status {
                map.entry(event.name.to_string()).or_insert(status);
            }
        }
    }
    if let Some(sidecar) = &agent.sidecar_hooks {
        for event in sidecar.events {
            map.entry(event.name.to_string()).or_insert(event.status);
        }
    }
    map
}

pub fn effective_status_map(
    config: &crate::session::config::Config,
    agent_name: &str,
) -> anyhow::Result<BTreeMap<String, HookStatus>> {
    let overrides = configured_status_map(config, agent_name);
    let Some(agent) = get_agent(agent_name).or_else(|| native_definition(agent_name)) else {
        if let Some(map) = overrides {
            return Ok(map.clone());
        }
        anyhow::bail!(
            "unknown agent '{}' has no configured status_map",
            agent_name
        );
    };

    let mut map = default_status_map_for_agent(agent);
    if let Some(overrides) = overrides {
        for (event, status) in overrides {
            map.insert(event.clone(), *status);
        }
    }

    if map.is_empty() {
        anyhow::bail!(
            "agent '{}' does not declare status-reporting agent hooks",
            agent.name
        );
    }
    Ok(map)
}

fn append_configured_status_events(
    events: &mut Vec<ResolvedHookEvent>,
    overrides: Option<&BTreeMap<String, HookStatus>>,
    publisher: &str,
) {
    let Some(overrides) = overrides else {
        return;
    };
    let mut existing: BTreeSet<String> = events.iter().map(|event| event.name.clone()).collect();
    for (name, status) in overrides {
        if existing.insert(name.clone()) {
            events.push(ResolvedHookEvent {
                name: name.clone(),
                matcher: None,
                status: Some(*status),
                identity_field: None,
                waiting_tools: Vec::new(),
                publisher: Some(publisher.to_string()),
            });
        }
    }
}

pub(crate) fn hook_install_required(agent: &AgentDef, agent_hooks_enabled: bool) -> bool {
    (agent_hooks_enabled && (agent.hook_config.is_some() || agent.sidecar_hooks.is_some()))
        || agent.hook_config.as_ref().is_some_and(|hooks| {
            hooks
                .events
                .iter()
                .any(|event| event.identity_field.is_some())
        })
        || agent.sidecar_hooks.as_ref().is_some_and(|hooks| {
            hooks
                .events
                .iter()
                .any(|event| event.identity_field.is_some())
        })
}

pub fn resolved_hook_events(
    agent: &AgentDef,
    config: &crate::session::config::Config,
) -> anyhow::Result<Vec<ResolvedHookEvent>> {
    let Some(hook_cfg) = &agent.hook_config else {
        return Ok(Vec::new());
    };
    let overrides = configured_status_map(config, agent.name);
    let mut events = hook_cfg
        .events
        .iter()
        .map(|event| ResolvedHookEvent {
            name: event.name.to_string(),
            matcher: event.matcher.map(str::to_string),
            status: overrides
                .and_then(|map| map.get(event.name).copied())
                .or(event.status),
            identity_field: event.identity_field,
            waiting_tools: event.waiting_tools.iter().map(str::to_string).collect(),
            publisher: Some(agent.binary.to_string()),
        })
        .collect();
    append_configured_status_events(&mut events, overrides, agent.binary);
    Ok(events)
}

pub fn resolved_sidecar_hook_events(
    agent: &AgentDef,
    config: &crate::session::config::Config,
) -> anyhow::Result<Vec<ResolvedHookEvent>> {
    let Some(sidecar) = &agent.sidecar_hooks else {
        return Ok(Vec::new());
    };
    let overrides = configured_status_map(config, agent.name);
    let mut events = sidecar
        .events
        .iter()
        .map(|event| ResolvedHookEvent {
            name: event.name.to_string(),
            matcher: event.matcher.map(str::to_string),
            status: Some(
                overrides
                    .and_then(|map| map.get(event.name).copied())
                    .unwrap_or(event.status),
            ),
            identity_field: event.identity_field,
            waiting_tools: Vec::new(),
            publisher: Some(agent.binary.to_string()),
        })
        .collect();
    append_configured_status_events(&mut events, overrides, agent.binary);
    Ok(events)
}

/// The last occurrence wins even when its value is rejected, matching clap-based CLIs.
pub fn parse_selected_agent(args: &str, flag: &str) -> Option<String> {
    let eq_prefix = format!("{flag}=");
    let mut tokens = args.split_whitespace();
    let mut selected = None;
    while let Some(tok) = tokens.next() {
        let value = if let Some(rest) = tok.strip_prefix(&eq_prefix) {
            Some(rest)
        } else if tok == flag {
            tokens.next()
        } else {
            continue;
        };
        selected = value.filter(|&v| is_safe_agent_name(v)).map(str::to_string);
    }
    selected
}

fn is_safe_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains('/')
        && !name.contains('\\')
}

/// The built-in pause for `tool` between typing and Enter.
///
/// A declared integration paces through `Instance::send_keys_enter_delay`,
/// which keeps this table as the fallback for every program it does not own.
pub fn send_keys_enter_delay(tool: &str) -> u64 {
    native_definition(tool)
        .map(|a| a.send_keys_enter_delay_ms)
        .unwrap_or(0)
}

pub fn ready_markers(tool: &str) -> &'static [&'static str] {
    native_definition(tool).map_or(&[], |a| a.ready_markers)
}

pub fn agent_names() -> Vec<&'static str> {
    listed_agents().map(|a| a.name).collect()
}

/// The longest matching token wins: `prime-agent` contains cursor's `agent` alias.
/// OMP, unlike the rest, matches only its exact name: `prompt-helper` is not OMP.
pub(crate) fn resolve_builtin_tool_name(cmd: &str) -> Option<&'static str> {
    let cmd_lower = cmd.to_lowercase();
    if cmd_lower.is_empty() {
        return Some("claude");
    }
    let mut best: Option<(usize, &'static str)> = None;
    for agent in native_agents() {
        let exact_only = agent.name == "omp";
        for token in std::iter::once(agent.name).chain(agent.aliases.iter().copied()) {
            let matches = if exact_only {
                cmd_lower == token
            } else {
                cmd_lower.contains(token)
            };
            if matches && best.is_none_or(|(len, _)| token.len() > len) {
                best = Some((token.len(), agent.name));
            }
        }
    }
    best.map(|(_, name)| name)
}

pub(crate) fn canonical_agent_name(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    native_agents()
        .find(|agent| agent.name == lower || agent.aliases.contains(&lower.as_str()))
        .map(|agent| agent.name)
}

pub fn resolve_tool_name(cmd: &str) -> Option<&'static str> {
    let lower = cmd.to_lowercase();
    if lower.is_empty() {
        return Some("claude");
    }
    let mut best: Option<(usize, &'static str)> = None;
    for agent in listed_agents() {
        for token in std::iter::once(agent.name).chain(agent.aliases.iter().copied()) {
            if lower.contains(token) && best.is_none_or(|(len, _)| token.len() > len) {
                best = Some((token.len(), agent.name));
            }
        }
    }
    best.map(|(_, name)| name)
}

pub fn install_hint(name: &str) -> Option<&'static str> {
    get_agent(name).map(|a| a.install_hint)
}

pub fn oneshot_capable_names() -> Vec<&'static str> {
    listed_agents()
        .filter(|a| a.oneshot_flag.is_some())
        .map(|a| a.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real Claude Code 2.1.326 footer as `capture-pane -e` returns it: every
    /// word carries its own color escape, so a raw substring match misses it.
    #[test]
    fn claude_ready_markers_match_a_colored_footer_once_escapes_are_stripped() {
        let capture = "\x1b[39m  \x1b[38;5;211m\u{23f5}\u{23f5}\x1b[39m \x1b[38;5;211mbypass\x1b[39m \x1b[38;5;211mpermissions\x1b[39m \x1b[38;5;211mon\x1b[38;5;246m (shift+tab\x1b[39m \x1b[38;5;246mto\x1b[39m \x1b[38;5;246mcycle)\x1b[39m \x1b[38;5;246m\u{b7}\x1b[39m \x1b[38;5;246mPR\x1b[39m\n";
        let shows = |screen: &str| {
            let screen = screen.to_lowercase();
            ready_markers("claude").iter().any(|m| screen.contains(m))
        };
        assert!(!shows(capture));
        assert!(shows(&crate::tmux::utils::strip_ansi(capture)));
    }

    /// A Terminal-view Claude session is only typed into once its input box is
    /// up, which shows a mode line that differs by permission mode, and never
    /// at the first-run trust dialog.
    #[test]
    fn claude_ready_markers_match_every_mode_line_but_not_the_trust_dialog() {
        let markers = ready_markers("claude");
        let matches = |screen: &str| {
            let screen = screen.to_lowercase();
            markers.iter().any(|m| screen.contains(m))
        };
        for footer in [
            "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} PR #1 \u{b7} \u{2190} for agents",
            "  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle) \u{b7} \u{2190} for agents",
            "  \u{23f8} manual mode on \u{b7} \u{2190} for agents",
            "  \u{23f8} plan mode on (shift+tab to cycle) \u{b7} \u{2190} for agents",
            "  \u{23f5}\u{23f5} accept edits on (shift+tab to cycle) \u{b7} \u{2190} for agents",
            "  ? for shortcuts",
        ] {
            assert!(matches(footer), "not ready on: {footer}");
        }
        assert!(!matches(
            " \u{276f} No, exit\n   Yes, I trust this folder\n Enter to confirm \u{b7} Esc to cancel"
        ));
    }

    #[test]
    #[serial_test::serial]
    fn canonical_agent_name_matches_whole_names_and_aliases_ignoring_case() {
        let dir = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        for (input, expected) in [
            ("claude", Some("claude")),
            ("open-code", Some("opencode")),
            ("Claude", Some("claude")),
            ("claude-code", None),
            ("", None),
        ] {
            assert_eq!(canonical_agent_name(input), expected, "{input:?}");
        }
    }

    /// A structured session on the host OMP adapter can return to its terminal
    /// while a declaration holds the listing; unknown identities still cannot.
    #[test]
    #[serial_test::serial]
    fn acp_terminal_tool_resolves_retained_identities_but_not_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_omp_takeover("omp-next");

        assert!(get_agent("omp").is_none());
        assert_eq!(terminal_tool_for_acp_agent("omp"), Some("omp"));
        assert_eq!(terminal_tool_for_acp_agent("not-a-tool"), None);
    }

    /// The native defaults and user overrides survive a plugin taking `claude` over.
    #[test]
    #[serial_test::serial]
    fn effective_status_map_keeps_native_defaults_after_takeover() {
        let dir = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\n\
             api_version = 28\n[[agent_integrations]]\ntool = \"claude\"\n\
             command = \"claude-next\"\n[agent_integrations.launch]\noneshot_flag = \"-p\"\n",
        );
        assert!(get_agent("claude").is_none());

        let defaults = default_status_map_for_agent(native_definition("claude").unwrap());
        let mut config = crate::session::config::Config::default();
        assert_eq!(effective_status_map(&config, "claude").unwrap(), defaults);

        let event = defaults.keys().next().unwrap().clone();
        config
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_map
            .insert(event.clone(), HookStatus::Waiting);
        let merged = effective_status_map(&config, "claude").unwrap();
        assert_eq!(merged[&event], HookStatus::Waiting);
        assert_eq!(merged.len(), defaults.len());
    }

    #[cfg(unix)]
    #[test]
    fn naming_reprobes_success_without_losing_context_failure_cooldown() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "AOE_NAMING_PROBE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").unwrap().1;
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    &format!(
                        "{module}::naming_reprobes_success_without_losing_context_failure_cooldown"
                    ),
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1");
            let output = crate::process::run_with_timeout_process_group(
                &mut command,
                std::time::Duration::from_secs(60),
            )
            .unwrap()
            .expect("naming probe test child timed out");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("claude");
        let response = directory.path().join("help");
        let probes = directory.path().join("probes");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\n' \"$AOE_SESSION_SOURCE\" >> \"$HELP_PROBES\"\ncat \"$HELP_RESPONSE\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent = get_agent("claude").unwrap();
        let mut command = std::process::Command::new(&program);
        command
            .current_dir(directory.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HELP_RESPONSE", &response)
            .env("HELP_PROBES", &probes)
            .env("AOE_SESSION_SOURCE", "failed-launch");
        std::fs::write(&response, "").unwrap();
        assert_eq!(agent.supported_session_name_flag(&command), None);
        std::fs::write(&response, "--name <name>\n").unwrap();
        assert_eq!(agent.supported_session_name_flag(&command), None);
        command.env("AOE_SESSION_SOURCE", "fresh-launch");
        assert_eq!(agent.supported_session_name_flag(&command), Some("--name"));
        std::fs::write(&response, "--other <value>\n").unwrap();
        assert_eq!(agent.supported_session_name_flag(&command), None);
        std::fs::write(&response, "--name <name>\n").unwrap();
        assert_eq!(agent.supported_session_name_flag(&command), Some("--name"));
        assert_eq!(
            std::fs::read_to_string(probes).unwrap(),
            "failed-launch\nfresh-launch\nfresh-launch\nfresh-launch\n"
        );
    }
    #[test]
    fn terminal_tool_for_acp_agent_maps_only_built_in_terminal_tools() {
        for (agent, tool) in [
            ("claude", Some("claude")),
            ("claude-code", Some("claude")),
            ("codex", Some("codex")),
            ("gemini", Some("gemini")),
            ("opencode", Some("opencode")),
            ("aoe-agent", None),
            ("my-custom-acp", None),
        ] {
            assert_eq!(terminal_tool_for_acp_agent(agent), tool, "{agent}");
        }
    }

    #[test]
    fn acp_transcript_cli_resumable_only_for_claude_pairings() {
        assert!(acp_transcript_cli_resumable("claude", "claude"));
        assert!(acp_transcript_cli_resumable("claude", "claude-code"));
        assert!(!acp_transcript_cli_resumable("claude", "codex"));
        assert!(!acp_transcript_cli_resumable("claude", "aoe-agent"));
        assert!(!acp_transcript_cli_resumable("codex", "codex"));
    }

    #[test]
    fn always_yolo_follows_each_agents_declaration() {
        for agent in native_agents() {
            let declared = agent.yolo.as_ref().is_some_and(YoloMode::always_on);
            assert_eq!(is_always_yolo(agent.name), declared, "{}", agent.name);
        }
        for name in ["pi", "prime-agent"] {
            assert!(is_always_yolo(name), "{name}");
        }
        assert!(!is_always_yolo("not-an-agent"));
        // A mode spanning two generations is always on only when both are.
        static ON: YoloMode = YoloMode::AlwaysYolo;
        static FLAG: YoloMode = YoloMode::CliFlag("--yolo");
        for (legacy, current, expected) in
            [(&ON, &ON, true), (&ON, &FLAG, false), (&FLAG, &ON, false)]
        {
            assert_eq!(
                YoloMode::EitherGeneration { legacy, current }.always_on(),
                expected
            );
        }
    }

    #[test]
    fn registry_invariants() {
        // OMP left this table, so its checks stay out.
        for agent in native_agents().filter(|agent| agent.name != "omp") {
            let name = agent.name;
            assert!(
                !(agent.hook_config.is_some() && agent.sidecar_hooks.is_some()),
                "{name} declares both hook_config and sidecar_hooks"
            );
            if agent.launch_subcommand.is_some() {
                assert!(
                    !matches!(
                        agent.session_support.map(|support| support.resume),
                        Some(ResumeStrategy::Subcommand(_))
                    ),
                    "{name}: a resume subcommand would land before the launch subcommand"
                );
            }

            let mut oneshot_tokens: Vec<&str> = agent.oneshot_flag.into_iter().collect();
            oneshot_tokens.extend(agent.oneshot_model_flag());
            oneshot_tokens.extend(agent.oneshot_cheap_model());
            oneshot_tokens.extend(agent.oneshot_extra_args());
            oneshot_tokens.extend(agent.oneshot_trailing_args());
            for token in oneshot_tokens {
                assert_eq!(token.split_whitespace().count(), 1, "{name}: {token:?}");
                assert_eq!(token, token.trim(), "{name}: {token:?}");
                assert!(!token.contains("{}"), "{name}: {token:?}");
            }

            assert_eq!(
                agent.oneshot_flag.is_some(),
                agent.oneshot_model_flag().is_some(),
                "{name}: a model flag exists exactly for one-shot agents"
            );
            if agent.oneshot_flag_binds_prompt() {
                assert!(agent.oneshot_extra_args().is_empty(), "{name}");
            }
            if agent.oneshot_flag == Some("-p") && !matches!(name, "claude" | "prime-agent") {
                assert!(agent.oneshot_flag_binds_prompt(), "{name}");
            }
            assert_eq!(agent.oneshot_cheap_model().is_some(), name == "claude");

            let expected = match agent.name {
                "claude" | "codex" | "vibe" => Some(HookIdentityField::SessionId),
                "cursor" => Some(HookIdentityField::ConversationIdOrSessionId),
                "hermes" => Some(HookIdentityField::HermesForegroundSessionId),
                _ => None,
            };
            let hook_fields = agent
                .hook_config
                .iter()
                .flat_map(|config| config.events.iter().filter_map(|e| e.identity_field));
            let sidecar_fields = agent
                .sidecar_hooks
                .iter()
                .flat_map(|config| config.events.iter().filter_map(|e| e.identity_field));
            let fields: Vec<_> = hook_fields.chain(sidecar_fields).collect();
            assert_eq!(!fields.is_empty(), expected.is_some(), "{}", agent.name);
            if let Some(expected) = expected {
                assert!(fields.iter().all(|f| *f == expected), "{}", agent.name);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_slow_help_probe_holds_only_its_own_binary() {
        let temp = tempfile::tempdir().unwrap();
        let started = temp.path().join("claude-started");
        let release = temp.path().join("claude-release");
        let _path = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "claude",
            &format!(
                "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nprintf '  --name <name>\\n'\n",
                started.display(),
                release.display()
            ),
        );
        let pi = temp.path().join("bin/pi");
        std::fs::write(&pi, "#!/bin/sh\nprintf '  --session-id <id>\\n'\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        forget_agent_help_for_test();

        let claude_program = temp.path().join("bin/claude");
        let claude = std::thread::spawn(move || {
            agent_help_advertises(&ambient_help_command(&claude_program), "--name")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "claude --help never ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            pi_help_advertises("--session-id"),
            "pi answered while claude's probe was still running"
        );
        assert!(!release.exists() && !claude.is_finished());
        std::fs::write(&release, "").unwrap();
        assert!(claude.join().unwrap());
        forget_agent_help_for_test();
    }

    /// The probe runs the absolute executable it is asked about. Run by bare name from its
    /// temporary working directory, a relative `PATH` entry would resolve there and probe a
    /// different install, and one cached answer would stand for every install.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_help_probe_answers_for_the_executable_it_is_given() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let install = |dir: &str, help: &str| {
            let bin = temp.path().join(dir).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let program = bin.join("claude");
            std::fs::write(&program, format!("#!/bin/sh\nprintf '%s\\n' '{help}'\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            program
        };
        let current = install("current", "  -n, --name <name>");
        let older = install("older", "  -r, --resume [value]");
        install("probe-cwd", "  -r, --resume [value]");
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("PATH", "bin"),
            ("TMPDIR", temp.path().join("probe-cwd").to_str().unwrap()),
        ]);
        forget_agent_help_for_test();

        assert!(
            agent_help_advertises(&ambient_help_command(&current), "--name"),
            "the probe ran another claude than the one given"
        );
        assert!(
            !agent_help_advertises(&ambient_help_command(&older), "--name"),
            "an answer cached for one install was reused for another"
        );
        forget_agent_help_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn standalone_support_is_probed_in_the_launch_cwd() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        // A version-manager shim: which opencode answers depends on the directory.
        let shim = temp.path().join("opencode");
        std::fs::write(
            &shim,
            "#!/bin/sh\nif [ -e .v2 ]; then echo '  --standalone  private server'; else echo '  --fork'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (v2, v1) = (temp.path().join("v2"), temp.path().join("v1"));
        for dir in [&v2, &v1] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(v2.join(".v2"), "").unwrap();
        forget_agent_help_for_test();
        assert!(opencode_supports_standalone(&shim, &v2));
        assert!(!opencode_supports_standalone(&shim, &v1));
        // The shim now dispatches to 2.x here: a cached answer must not outlive that.
        std::fs::write(v1.join(".v2"), "").unwrap();
        assert!(opencode_supports_standalone(&shim, &v1));
        forget_agent_help_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn wrapper_generation_tracks_the_complete_launch_environment() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let install = |directory: &str, flag: &str| {
            let directory = temp.path().join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            let program = directory.join("opencode");
            std::fs::write(
                &program,
                format!("#!/bin/sh\nprintf '%s\\n' 'FLAGS\n  {flag} enabled'\n"),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            program
        };
        let legacy = install("legacy", "--fork");
        let current = install("current", "--auto");
        let wrapper = temp.path().join("wrapper");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nexec \"${NATIVE_AGENT:-opencode}\" \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        forget_agent_help_for_test();
        let agent = get_agent("opencode").unwrap();
        for (path, override_program, expected) in [
            (legacy.parent().unwrap(), None, AgentGeneration::Legacy),
            (current.parent().unwrap(), None, AgentGeneration::Current),
            (
                legacy.parent().unwrap(),
                Some(current.as_path()),
                AgentGeneration::Current,
            ),
            (
                current.parent().unwrap(),
                Some(legacy.as_path()),
                AgentGeneration::Legacy,
            ),
            (legacy.parent().unwrap(), None, AgentGeneration::Legacy),
        ] {
            let mut command = std::process::Command::new(&wrapper);
            command.env_clear().env("PATH", path);
            if let Some(program) = override_program {
                command.env("NATIVE_AGENT", program);
            }
            assert_eq!(
                agent_generation_for(agent, &command),
                expected,
                "PATH={path:?}, override={override_program:?}"
            );
        }
        for cwd in [current.parent().unwrap(), legacy.parent().unwrap()] {
            let mut command = std::process::Command::new(&wrapper);
            command.env_clear().env("PATH", ".").current_dir(cwd);
            let expected = if cwd == current.parent().unwrap() {
                AgentGeneration::Current
            } else {
                AgentGeneration::Legacy
            };
            assert_eq!(
                agent_generation_for(agent, &command),
                expected,
                "cwd={cwd:?}"
            );
        }
        forget_agent_help_for_test();
    }
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn explicit_help_cwd_preserves_shim_dispatch_and_literal_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("legacy");
        let current = root.path().join("current");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(legacy.join(".use-legacy"), "").unwrap();
        let log = root.path().join("probes");
        let wrapper = root.path().join("opencode");
        std::fs::write(&wrapper, r#"#!/bin/sh
printf '%s|%s\n' "$PWD" "$PATH" >> "$PROBE_LOG"
if [ -f .use-legacy ]; then printf '%s\n' '  --fork branch'; else printf '%s\n' '  --auto approvals'; fi
"#).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        forget_agent_help_for_test();
        let agent = get_agent("opencode").unwrap();
        let command = |cwd: &std::path::Path| {
            let mut command = std::process::Command::new(&wrapper);
            command
                .env_clear()
                .env("PATH", ".")
                .env("PROBE_LOG", &log)
                .current_dir(cwd);
            command
        };
        for (cwd, expected) in [
            (legacy.as_path(), AgentGeneration::Legacy),
            (current.as_path(), AgentGeneration::Current),
        ] {
            assert_eq!(agent_generation_for(agent, &command(cwd)), expected);
        }
        let expected_log = format!(
            "{}|.\n{}|.\n",
            std::fs::canonicalize(&legacy).unwrap().display(),
            std::fs::canonicalize(&current).unwrap().display()
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap(), expected_log);

        std::fs::remove_file(legacy.join(".use-legacy")).unwrap();
        assert_eq!(
            agent_generation_for(agent, &command(&legacy)),
            AgentGeneration::Current,
            "a new launch must observe a changed selector in the same cwd"
        );
        std::fs::write(legacy.join(".use-legacy"), "").unwrap();
        assert_eq!(
            agent_generation_for(agent, &command(&legacy)),
            AgentGeneration::Legacy
        );
        let before_missing = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            agent_generation_for(agent, &command(&root.path().join("missing"))),
            AgentGeneration::Unknown
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            before_missing,
            "a missing explicit cwd must not fall back to a different directory"
        );
        forget_agent_help_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn failed_help_cools_down_only_the_exact_launch_context() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("opencode");
        let log = temp.path().join("probes");
        std::fs::write(
            &program,
            r#"#!/bin/sh
printf '%s:%s\n' "$AOE_SESSION_SOURCE" "$PROBE_MODE" >> "$PROBE_LOG"
if [ "$PROBE_MODE" = legacy ]; then printf '%s\n' 'FLAGS --fork fork session'; else exit 1; fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent = get_agent("opencode").unwrap();
        forget_agent_help_for_test();
        for (source, mode, expected) in [
            ("first", "fail", AgentGeneration::Unknown),
            ("first", "fail", AgentGeneration::Unknown),
            ("second", "legacy", AgentGeneration::Legacy),
            ("first", "fail", AgentGeneration::Unknown),
            ("first", "legacy", AgentGeneration::Legacy),
            ("third", "fail", AgentGeneration::Unknown),
            ("third", "fail", AgentGeneration::Unknown),
        ] {
            let mut command = std::process::Command::new(&program);
            command
                .env_clear()
                .env("AOE_SESSION_SOURCE", source)
                .env("PROBE_MODE", mode)
                .env("PROBE_LOG", &log)
                .current_dir(temp.path());
            assert_eq!(
                agent_generation_for(agent, &command),
                expected,
                "{source}:{mode}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "first:fail\nsecond:legacy\nfirst:legacy\nthird:fail\n"
        );
        forget_agent_help_for_test();
    }

    /// Replacing an executable or symlink invalidates its help.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_help_probe_reprobes_an_executable_replaced_behind_its_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let write = |path: &std::path::Path, help: &str| {
            std::fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' '{help}'\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        forget_agent_help_for_test();

        let in_place = temp.path().join("claude");
        write(&in_place, "  -r, --resume [value]");
        assert!(!agent_help_advertises(
            &ambient_help_command(&in_place),
            "--name"
        ));
        write(&in_place, "  -n, --name <name>  Set a display name");
        assert!(
            agent_help_advertises(&ambient_help_command(&in_place), "--name"),
            "an executable replaced in place kept its old answer"
        );

        let old = temp.path().join("claude-1");
        let new = temp.path().join("claude-2");
        write(&old, "  -r, --resume <id>");
        write(&new, "  -n, --name <name>");
        let same_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for version in [&old, &new] {
            std::fs::File::options()
                .write(true)
                .open(version)
                .unwrap()
                .set_modified(same_time)
                .unwrap();
        }
        assert_eq!(
            std::fs::metadata(&old).unwrap().len(),
            std::fs::metadata(&new).unwrap().len(),
            "the versions differ only by identity"
        );
        let link = temp.path().join("current");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        assert!(!agent_help_advertises(
            &ambient_help_command(&link),
            "--name"
        ));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&new, &link).unwrap();
        assert!(
            agent_help_advertises(&ambient_help_command(&link), "--name"),
            "a symlink moved to a new version kept the old version's answer"
        );
        forget_agent_help_for_test();
    }

    #[test]
    fn help_cooldown_starts_after_the_answer() {
        let help = "--fork fork session";
        let now = std::cell::Cell::new(std::time::Instant::now());
        let mut cache = ProgramHelpCache::default();
        let cwd = std::env::temp_dir();
        let mut slow = std::process::Command::new("opencode");
        slow.env_clear().env("MODE", "slow").current_dir(&cwd);
        let mut failed = std::process::Command::new("opencode");
        failed.env_clear().env("MODE", "failed").current_dir(&cwd);
        let mut healthy = std::process::Command::new("opencode");
        healthy.env_clear().env("MODE", "healthy").current_dir(&cwd);
        macro_rules! answer {
            ($command:expr, $cached:expr, $probe:expr) => {
                cache.with_help(
                    HelpContext {
                        command: $command,
                        launch_cwd: &cwd,
                        probe_cwd: None,
                    },
                    $cached,
                    || now.get(),
                    $probe,
                    str::to_owned,
                )
            };
        }
        let slow_answer_time = std::time::Duration::from_secs(6);
        assert_eq!(
            answer!(&slow, true, |timeout| (timeout >= slow_answer_time)
                .then(|| help.to_owned())),
            help,
            "the first probe gave up before a slow binary answered"
        );
        assert_eq!(
            answer!(&failed, true, |timeout| {
                now.set(now.get() + timeout);
                None
            }),
            ""
        );
        let failed_at = now.get();
        now.set(failed_at + HELP_RETRY_COOLDOWN - std::time::Duration::from_millis(1));
        assert_eq!(answer!(&healthy, false, |_| Some(help.into())), help);
        assert_eq!(
            answer!(&failed, true, |_| unreachable!("same-context cooldown")),
            ""
        );
        now.set(failed_at + HELP_RETRY_COOLDOWN);
        let reprobes = std::cell::Cell::new(0);
        assert_eq!(
            answer!(&failed, true, |_| {
                reprobes.set(reprobes.get() + 1);
                None
            }),
            ""
        );
        assert_eq!(reprobes.get(), 1, "the cooldown ended without a new probe");
        now.set(failed_at + HELP_RETRY_COOLDOWN * 2 - std::time::Duration::from_millis(1));
        assert_eq!(
            answer!(&failed, true, |_| unreachable!("renewed cooldown")),
            ""
        );
        now.set(failed_at + HELP_RETRY_COOLDOWN * 2);
        assert_eq!(answer!(&failed, true, |_| Some(help.into())), help);
        assert_eq!(
            answer!(&failed, true, |_| unreachable!("positive flag cache")),
            help
        );
        assert_eq!(answer!(&failed, false, |_| None), "");
        assert_eq!(
            answer!(&failed, true, |_| unreachable!("stale positive help")),
            ""
        );
        now.set(now.get() + HELP_RETRY_COOLDOWN);
        assert_eq!(
            answer!(&failed, false, |_| Some("--auto approvals".into())),
            "--auto approvals"
        );
    }

    #[test]
    fn pi_help_probe_matches_only_the_whole_flag() {
        let cases = [
            (
                "  --session-id <id>    Use exact project session ID\n",
                "--session-id",
                true,
            ),
            ("--session-id=<id>", "--session-id", true),
            ("--session-id", "--session-id", true),
            ("  --session-id-file <path>\n", "--session-id", false),
            ("  --extensions-dir <dir>\n", "--extension", false),
            (
                "  --session <path|id>    Use specific session file\n",
                "--session-id",
                false,
            ),
            (
                "  --extension, -e <path>   Load an extension file\n",
                "--extension",
                true,
            ),
        ];
        for (help, flag, expected) in cases {
            assert_eq!(help_advertises_flag(help, flag), expected, "{help:?}");
        }
    }

    #[test]
    fn lifecycle_notice_label_and_wire_shape() {
        assert!(native_agents().all(|a| a.lifecycle.is_active() == (a.name != "gemini")));
        let claude = get_agent("claude").unwrap();
        assert_eq!(claude.lifecycle_label(), None);
        assert_eq!(claude.lifecycle_notice(), None);

        let gemini = get_agent("gemini").unwrap();
        assert_eq!(gemini.lifecycle_label(), Some("deprecated"));
        assert_eq!(
            gemini.lifecycle_notice().as_deref(),
            Some(
                "deprecated since 2026-06-18: consumer accounts cut off by Google; \
                 enterprise/API-key remain valid; consider switching to antigravity"
            )
        );
        let no_replacement = AgentLifecycle::Deprecated {
            since: "2026-01-01",
            note: "upstream shut down",
            replacement: None,
        };
        assert_eq!(
            no_replacement.notice().as_deref(),
            Some("deprecated since 2026-01-01: upstream shut down")
        );

        assert_eq!(
            serde_json::to_string(&AgentLifecycle::Active).unwrap(),
            r#"{"state":"active"}"#
        );
        assert_eq!(
            serde_json::to_string(&gemini.lifecycle).unwrap(),
            concat!(
                r#"{"state":"deprecated","since":"2026-06-18","#,
                r#""note":"consumer accounts cut off by Google; enterprise/API-key remain valid","#,
                r#""replacement":"antigravity"}"#
            )
        );
    }

    fn config_with_status(
        agent: &str,
        event: &str,
        status: HookStatus,
    ) -> crate::session::config::Config {
        let mut config = crate::session::config::Config::default();
        config
            .agents
            .entry(agent.to_string())
            .or_default()
            .status_map
            .insert(event.to_string(), status);
        config
    }

    #[test]
    fn status_map_overrides_merge_into_defaults() {
        let claude = get_agent("claude").unwrap();
        let config = config_with_status("claude", "Stop", HookStatus::Error);
        let map = effective_status_map(&config, "claude").unwrap();
        assert_eq!(map.get("PreToolUse"), Some(&HookStatus::Running));
        assert_eq!(map.get("Stop"), Some(&HookStatus::Error));
        assert_eq!(map.get("Notification"), Some(&HookStatus::Waiting));

        let config = config_with_status("claude", "Notification", HookStatus::Running);
        let events = resolved_hook_events(claude, &config).unwrap();
        let notification_statuses: Vec<HookStatus> = events
            .iter()
            .filter(|event| event.name == "Notification")
            .filter_map(|event| event.status)
            .collect();
        assert_eq!(notification_statuses, vec![HookStatus::Running; 2]);

        let config = config_with_status("claude", "PreCompact", HookStatus::Running);
        let map = effective_status_map(&config, "claude").unwrap();
        assert_eq!(map.get("PreCompact"), Some(&HookStatus::Running));
        let events = resolved_hook_events(claude, &config).unwrap();
        let custom = events
            .iter()
            .find(|event| event.name == "PreCompact")
            .unwrap();
        assert_eq!(custom.status, Some(HookStatus::Running));
        assert!(custom.matcher.is_none() && custom.identity_field.is_none());
        assert_eq!(custom.publisher.as_deref(), Some("claude"));

        let config = config_with_status("vertex", "session.idle", HookStatus::Idle);
        let map = effective_status_map(&config, "vertex").unwrap();
        assert_eq!(map.get("session.idle"), Some(&HookStatus::Idle));
    }

    /// Codex publishes a top-level string `session_id` on `SessionStart`, so
    /// the pane can name its own conversation instead of leaving host capture
    /// to a shared-store scan. Adding the publisher must not drop the idle
    /// status writer the event already carried, unlike Claude's `SessionStart`,
    /// which is identity-only.
    #[test]
    fn codex_session_start_publishes_identity_and_still_writes_status() {
        let codex = get_agent("codex").unwrap();
        let events = resolved_hook_events(codex, &crate::session::config::Config::default())
            .expect("codex hook events resolve");
        let start = events
            .iter()
            .find(|event| event.name == "SessionStart")
            .expect("codex declares SessionStart");

        assert_eq!(
            start.identity_field,
            Some(HookIdentityField::SessionId),
            "host capture reads the payload's top-level session_id"
        );
        assert_eq!(
            start.status,
            Some(HookStatus::Idle),
            "dropping the status writer would leave a launched pane with no idle signal"
        );

        // Identity hooks are mandatory for a resume-capable agent, so turning
        // agent hooks off must not stop the install.
        assert!(hook_install_required(codex, false));
    }

    #[test]
    fn test_resolve_tool_name() {
        let cases = [
            ("claude", Some("claude")),
            ("open-code", Some("opencode")),
            ("mistral-vibe", Some("vibe")),
            ("github-copilot", Some("copilot")),
            ("factory-droid", Some("droid")),
            ("kiro-cli", Some("kiro")),
            ("agy", Some("antigravity")),
            ("kimi-code", Some("kimi")),
            ("", Some("claude")),
            ("agent", Some("cursor")),
            ("cursor-agent", Some("cursor")),
            // Longest token wins: prime-agent contains cursor's "agent" alias.
            ("prime-agent --mode acp", Some("prime-agent")),
            ("unknown-tool", None),
        ];
        for (cmd, expected) in cases {
            assert_eq!(resolve_tool_name(cmd), expected, "{cmd:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cursor_resolves_fallback_binary_when_only_cursor_agent_is_on_path() {
        if crate::tmux::tests::run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("PATH", bin.as_path())]);
        let cursor = get_agent("cursor").unwrap();

        // Neither installed: defaults to the primary binary.
        assert_eq!(cursor.resolved_binary(), "agent");
        assert_eq!(cursor.launch_base_command(), "agent");
        assert!(cursor.matches_binary("agent"));
        assert!(cursor.matches_binary("cursor-agent"));
        assert!(!cursor.matches_binary("claude"));

        // Only `cursor-agent` installed: resolves and launches `cursor-agent`.
        let cursor_agent = bin.join("cursor-agent");
        std::fs::write(&cursor_agent, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&cursor_agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(cursor.resolved_binary(), "cursor-agent");
        assert_eq!(cursor.launch_base_command(), "cursor-agent");

        let mut instance = crate::session::Instance::new("cursor-fallback", "/tmp");
        instance.tool = "cursor".to_string();
        assert_eq!(instance.get_tool_command(), "cursor-agent");
        instance.command = "cursor-agent".to_string();
        assert!(!instance.has_command_override());

        // Sandboxed launches must not adopt the host's fallback binary.
        let mut sandboxed = crate::session::Instance::new("cursor-sandbox", "/tmp");
        sandboxed.tool = "cursor".to_string();
        sandboxed.sandbox_info = Some(crate::session::SandboxInfo {
            enabled: true,
            container_id: None,
            image: "example:latest".to_string(),
            container_name: "aoe-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            container_workdir: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            provider: None,
            workspace_root_identity: None,
        });
        assert_eq!(sandboxed.get_tool_command(), "agent");

        // Both installed: primary `agent` takes precedence.
        let agent_bin = bin.join("agent");
        std::fs::write(&agent_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&agent_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(cursor.resolved_binary(), "agent");
        assert_eq!(cursor.launch_base_command(), "agent");

        // Only `agent` installed: resolves to `agent`.
        std::fs::remove_file(&cursor_agent).unwrap();
        assert_eq!(cursor.resolved_binary(), "agent");
        assert_eq!(cursor.launch_base_command(), "agent");
    }

    #[test]
    fn fake_agent_exists_only_in_e2e_builds_and_is_last() {
        assert_eq!(
            get_agent("fake-agent").is_some(),
            cfg!(feature = "e2e-tests")
        );
        if cfg!(feature = "e2e-tests") {
            assert_eq!(AGENTS.last().map(|a| a.name), Some("fake-agent"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn native_agents_keep_claude_first_and_the_bundled_fallbacks_around_the_table() {
        let names: Vec<_> = native_agents().map(|agent| agent.name).collect();
        assert_eq!(names.first(), Some(&"claude"));
        assert_eq!(names.last(), Some(&"omp"));
        assert_eq!(names.len(), AGENTS.len() + 2);
        assert_eq!(names.iter().filter(|name| **name == "claude").count(), 1);
        assert!(AGENTS.iter().all(|agent| agent.name != "claude"));
        assert_eq!(
            AGENTS.iter().map(|agent| agent.name).collect::<Vec<_>>(),
            names[1..names.len() - 1]
        );
    }

    #[test]
    fn test_parse_selected_agent() {
        let cases = [
            ("--agent custom-agent", Some("custom-agent")),
            (
                "--trust-all-tools --agent custom-agent --model x",
                Some("custom-agent"),
            ),
            ("--agent=custom-agent", Some("custom-agent")),
            ("--trust-all-tools", None),
            ("", None),
            ("--foo --agent", None),
            ("--agent --model x", None),
            ("--agent first --agent second", Some("second")),
            ("--agent good --agent ..", None),
            ("--agent good --agent", None),
            ("--agent=", None),
            ("--agent ../../etc/passwd", None),
            ("--agent=a/b", None),
            ("--agent .", None),
        ];
        for (args, expected) in cases {
            assert_eq!(
                parse_selected_agent(args, "--agent").as_deref(),
                expected,
                "{args:?}"
            );
        }
        assert_eq!(
            parse_selected_agent("--profile prod", "--profile").as_deref(),
            Some("prod")
        );
    }
}
