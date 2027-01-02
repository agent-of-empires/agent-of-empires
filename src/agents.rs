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

#[cfg_attr(test, derive(Clone))]
pub enum DetectionMethod<'a> {
    Which(&'a str),
    RunWithArg(&'a str, &'a str),
}

#[cfg_attr(test, derive(Clone))]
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

    /// Whether an installed generation can run in Yolo mode with no way to
    /// turn it off.
    pub fn always_on(&self) -> bool {
        match self {
            YoloMode::AlwaysYolo => true,
            YoloMode::EitherGeneration { legacy, current } => {
                legacy.always_on() || current.always_on()
            }
            YoloMode::CliFlag(_) | YoloMode::EnvVar(..) => false,
        }
    }

    /// Whether the installed generation always runs in Yolo mode. When the
    /// generation is unknown, only two always-on arms prove it.
    pub fn always_on_in(&self, generation: AgentGeneration) -> bool {
        match self {
            YoloMode::EitherGeneration { legacy, current } => match generation {
                AgentGeneration::Legacy => legacy.always_on(),
                AgentGeneration::Current => current.always_on(),
                AgentGeneration::Unknown => legacy.always_on() && current.always_on(),
            },
            mode => mode.always_on(),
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
    /// The host mints the conversation id and passes it on the launch line.
    /// Independent of `host` and `sandbox`, which say where the id is read.
    pub preassign: bool,
}

impl SessionCaptureSpec {
    /// Whether a fresh launch in this context mints its own id: `preassign` holds only where
    /// the id is read from the pane.
    pub(crate) fn preassigns_in(&self, sandboxed: bool) -> bool {
        let context = if sandboxed { self.sandbox } else { self.host };
        self.preassign && context == SessionCaptureContext::PaneScoped
    }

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
pub enum ForkStrategy<'a> {
    /// Root flags with a `{parent}` placeholder and, when AoE chooses the child
    /// id, a `{child}` one. Without `{child}` the agent mints the child, so AoE
    /// can fork only where it can capture that id.
    Template(&'a str),
    CodexFork,
    PiFork,
    Flag(&'a str),
    /// The agent's store mints the child over its own API before the launch, so
    /// the session that follows is still the interactive one.
    ServeFork,
    /// Two generations, one contract: no single spelling serves both, so an
    /// agent spanning the rename declares both and `resolve` picks the one the
    /// installed build accepts.
    EitherGeneration {
        legacy: &'a ForkStrategy<'a>,
        current: &'a ForkStrategy<'a>,
    },
    Unsupported,
}

impl<'a> ForkStrategy<'a> {
    /// Whether the launch itself produces the child id, which makes the id AoE
    /// pre-pinned for the fork a placeholder to drop. A root fork flag never
    /// carries that id, so the agent mints one of its own.
    pub(crate) fn mints_child(self) -> bool {
        match self {
            Self::CodexFork | Self::Flag(_) => true,
            Self::Template(args) => !args.contains("{child}"),
            _ => false,
        }
    }

    /// The mechanism the installed build understands. A strategy that spans two
    /// generations resolves to the matching arm; any other is itself. `None`
    /// means the generation is unknown, so the caller has to refuse rather than
    /// pick one for the user.
    pub fn resolve(&self, generation: AgentGeneration) -> Option<&ForkStrategy<'a>> {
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
    /// `rootConversationId`: a subagent's hooks name the top-level conversation with it.
    RootConversationId,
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
    /// Binary of the agent whose config declares this event. The hooks carry it so they write only
    /// in that agent's pane, and Claude's status writers also bind to the pane's `session_id`.
    pub publisher: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidecarHookEvent {
    pub name: &'static str,
    pub status: HookStatus,
    pub identity_field: Option<HookIdentityField>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookFormat {
    JsonSettings,
    CodexJson,
    /// Plugin-declared only: see `json_settings::install_named_group_hooks`.
    JsonNamedGroups,
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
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
#[cfg_attr(test, derive(Clone))]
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
#[cfg_attr(test, derive(Clone))]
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
}

/// How a built-in definition reads pane status, independent of the callback it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneDetection {
    /// `detect_status` parses the pane through a compiled manifest.
    Manifest,
    /// `detect_status` reads no pane; hooks alone report status.
    HookOnly,
    /// `detect_status` reads no pane; a plugin report alone owns status.
    NativeOnly,
}

/// The option tables that separate an agent's bare positional startup turns
/// from its options. Unknown long options fail open and consume a following
/// non-flag word.
#[derive(Clone, Copy, Debug)]
pub struct StartupTurns<'a> {
    pub value_options: &'a [&'a str],
    pub optional_value_options: &'a [&'a str],
    pub switches: &'a [&'a str],
}

/// The native argv a managed conversation may carry. Backend rules in
/// `validate_managed_arguments` still constrain what these lists admit.
#[derive(Clone, Copy, Debug)]
pub struct ManagedArgv<'a> {
    pub value_options: &'a [&'a str],
    pub switches: &'a [&'a str],
    /// Refused as the final word where the backend reads that word as a prompt.
    pub forbidden_subcommands: &'a [&'a str],
    /// Flags that pick a native conversation, in match order.
    pub selector_flags: &'a [&'a str],
    /// Flags whose presence disables the agent's user hooks.
    pub hook_disabling: &'a [&'a str],
    /// `(option, member)`: the option disables user hooks unless its comma list holds `member`.
    pub hook_disabling_unless: &'a [(&'a str, &'a str)],
}

impl ManagedArgv<'static> {
    pub const EMPTY: Self = Self {
        value_options: &[],
        switches: &[],
        forbidden_subcommands: &[],
        selector_flags: &[],
        hook_disabling: &[],
        hook_disabling_unless: &[],
    };
}

/// Prime Agent options that take a value; its launch parser reads the same list.
pub(crate) const PRIME_VALUE_OPTIONS: &[&str] = &[
    "--model",
    "--provider",
    "--api-key",
    "--models",
    "--thinking",
    "--system-prompt",
    "--append-system-prompt",
    "--goal",
    "--goal-token-budget",
    "--autonomous-gate",
    "--autonomous-gate-retries",
    "--autonomous-gate-timeout-ms",
    "--autonomous-max-continuations",
    "--autonomous-max-turns",
    "--autonomous-max-tokens",
    "--autonomous-timeout-ms",
    "--skill",
    "--prompt-template",
    "--theme",
    "--session-dir",
    "--cwd",
    "--mode",
];

/// What an agent that declares no `managed_argv` may carry.
pub const GENERIC_MANAGED_ARGV: ManagedArgv<'static> = ManagedArgv {
    value_options: &[
        "--model",
        "-m",
        "--system-prompt",
        "--append-system-prompt",
        "--agent",
        "--session-dir",
    ],
    switches: &[
        "--yolo",
        "--dangerously-skip-permissions",
        "--allow-all-tools",
        "--trust-all-tools",
        "--verbose",
    ],
    ..ManagedArgv::EMPTY
};

#[cfg_attr(test, derive(Clone))]
pub struct AgentDef<'a> {
    pub name: &'a str,
    /// How copy names the agent; `name` is the tool id.
    pub display_name: &'a str,
    pub binary: &'a str,
    /// Must not be combined with `ResumeStrategy::Subcommand`, which inserts after the binary.
    pub launch_subcommand: Option<&'a str>,
    pub aliases: &'a [&'a str],
    /// Executable names an earlier release launched this agent as. They identify only a process
    /// or pane that release started, never detection or a new launch.
    pub retired_binaries: &'a [&'a str],
    pub detection: DetectionMethod<'a>,
    pub yolo: Option<YoloMode<'a>>,
    /// Set when the agent's `yolo` or `fork_strategy` spans a legacy and a
    /// current arm, so a launch resolves against the installed binary.
    pub spans_agent_generations: bool,
    /// The flag the legacy generation's `--help` lists and the current one does
    /// not; `None` uses `--fork`.
    pub legacy_help_flag: Option<&'a str>,
    pub instruction_flag: Option<&'a str>,
    /// One argv token placed before the prompt; never contains a `{}` placeholder.
    pub oneshot_flag: Option<&'a str>,
    /// A plugin's declaration that `oneshot_flag` takes the prompt as its value.
    pub oneshot_flag_takes_prompt: bool,
    pub model_flag: Option<&'a str>,
    pub session_name_flag: Option<&'a str>,
    pub oneshot_cheap_model: Option<&'a str>,
    /// In-session command template reopening a prior conversation, with one `{id}`.
    pub resume_command: Option<&'a str>,
    /// The native argv a managed conversation may carry; `None` means [`GENERIC_MANAGED_ARGV`].
    pub managed_argv: Option<ManagedArgv<'a>>,
    /// The option tables that find startup turns; `None` means the agent has no startup turns.
    pub startup_turns: Option<StartupTurns<'a>>,
    /// The capture backend whose argv rules managed validation applies; `None` means this
    /// agent's own. A takeover carries its bundled fallback's.
    pub argv_grammar: Option<SessionCaptureBackend>,
    pub set_default_command: bool,
    pub detect_status: fn(&str) -> Status,
    pub pane_detection: PaneDetection,
    pub container_env: &'a [(&'a str, &'a str)],
    /// Declared `launch.env` templates, rendered per launch.
    pub launch_env: &'a [(&'a str, &'a str)],
    pub hook_config: Option<AgentHookConfig<'a>>,
    /// Declared folder trust table, written by `ensure_host_folder_trust`.
    pub trust: Option<&'a aoe_plugin_api::agent_integration::AgentTrustDeclaration>,
    /// Declared native conversation store a launch routes.
    pub native_store: Option<&'a aoe_plugin_api::agent_integration::AgentStoreDeclaration>,
    pub sidecar_hooks: Option<SidecarHooks>,
    pub session_support: Option<SessionSupport<'a>>,
    pub fork_strategy: ForkStrategy<'a>,
    /// The fork reads the parent's transcript on the host, so a sandboxed parent cannot fork.
    pub fork_host_only: bool,
    /// The agent's ACP adapter supports `session/fork`.
    pub structured_fork: bool,
    pub host_only: bool,
    /// A declaration whose session hook directory is bind-mounted into the container.
    pub mounts_hook_dir: bool,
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
        status,
        identity_field: None,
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
            preassign: false,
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
pub(crate) const fn agent(
    name: &'static str,
    binary: &'static str,
    install_hint: &'static str,
) -> AgentDef<'static> {
    AgentDef {
        name,
        display_name: name,
        binary,
        launch_subcommand: None,
        aliases: &[],
        retired_binaries: &[],
        detection: DetectionMethod::Which(binary),
        yolo: None,
        spans_agent_generations: false,
        legacy_help_flag: None,
        instruction_flag: None,
        oneshot_flag: None,
        oneshot_flag_takes_prompt: false,
        model_flag: None,
        session_name_flag: None,
        oneshot_cheap_model: None,
        resume_command: None,
        managed_argv: None,
        startup_turns: None,
        argv_grammar: None,
        set_default_command: false,
        detect_status: status_detection::detect_hook_only_status,
        pane_detection: PaneDetection::HookOnly,
        container_env: &[],
        launch_env: &[],
        hook_config: None,
        trust: None,
        native_store: None,
        sidecar_hooks: None,
        session_support: None,
        fork_strategy: ForkStrategy::Unsupported,
        fork_host_only: false,
        structured_fork: false,
        host_only: false,
        mounts_hook_dir: false,
        send_keys_enter_delay_ms: 0,
        ready_markers: &[],
        install_hint,
        permission_response: None,
        lifecycle: AgentLifecycle::Active,
    }
}

static AGENTS: &[AgentDef<'static>] = &[
    AgentDef {
        oneshot_flag: Some("-p"),
        aliases: &["mistral-vibe"],
        detection: DetectionMethod::RunWithArg("vibe", "--version"),
        yolo: Some(YoloMode::CliFlag("--agent auto-approve")),
        detect_status: status_detection::detect_vibe_status,
        pane_detection: PaneDetection::Manifest,
        session_support: resume_only(ResumeStrategy::Flag("--resume")),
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
        pane_detection: PaneDetection::Manifest,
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
        managed_argv: Some(ManagedArgv {
            value_options: &[
                "--model",
                "-m",
                "--sandbox",
                "-s",
                "--ask-for-approval",
                "-a",
                "--config",
                "-c",
            ],
            switches: &[
                "--full-auto",
                "--dangerously-bypass-approvals-and-sandbox",
                "--yolo",
                "--search",
                "--no-alt-screen",
                "--no-daemon",
                "--verbose",
            ],
            forbidden_subcommands: &[
                "resume",
                "fork",
                "exec",
                "cloud",
                "app-server",
                "login",
                "logout",
                "mcp",
                "mcp-server",
                "completion",
                "debug",
                "apply",
                "sandbox",
                "review",
            ],
            ..ManagedArgv::EMPTY
        }),
        display_name: "Codex",
        resume_command: Some("/resume {id}"),
        ..agent("codex", "codex", "npm install -g @openai/codex")
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        yolo: Some(YoloMode::CliFlag("--approval-mode yolo")),
        detect_status: status_detection::detect_gemini_status,
        pane_detection: PaneDetection::Manifest,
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
        aliases: &["agent"],
        yolo: Some(YoloMode::CliFlag("--yolo")),
        detect_status: status_detection::detect_cursor_status,
        pane_detection: PaneDetection::Manifest,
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
        // Not `agent`, which Grok Build's installer can take over.
        retired_binaries: &["agent"],
        ..agent("cursor", "cursor-agent", "see https://docs.cursor.com/cli")
    },
    AgentDef {
        oneshot_flag: Some("-p"),
        aliases: &["github-copilot"],
        yolo: Some(YoloMode::CliFlag("--yolo")),
        detect_status: status_detection::detect_copilot_status,
        pane_detection: PaneDetection::Manifest,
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
        pane_detection: PaneDetection::Manifest,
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
        managed_argv: Some(ManagedArgv {
            value_options: &[
                "--model",
                "--thinking",
                "-m",
                "--system-prompt",
                "--append-system-prompt",
                "--agent",
                "--session-dir",
            ],
            switches: &[
                "--yolo",
                "--dangerously-skip-permissions",
                "--allow-all-tools",
                "--trust-all-tools",
                "--verbose",
            ],
            ..ManagedArgv::EMPTY
        }),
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
        pane_detection: PaneDetection::Manifest,
        display_name: "Factory Droid",
        ..agent("droid", "droid", "npm install -g droid")
    },
    AgentDef {
        yolo: Some(YoloMode::CliFlag("--yolo")),
        detect_status: status_detection::detect_hermes_status,
        pane_detection: PaneDetection::Manifest,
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
        pane_detection: PaneDetection::Manifest,
        hook_config: json_hooks(
            ".qwen/settings.json",
            QWEN_HOOK_EVENTS,
            HookFormat::JsonSettings,
        ),
        display_name: "Qwen Code",
        ..agent("qwen", "qwen", "npm install -g @qwen-code/qwen-code")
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
        pane_detection: PaneDetection::NativeOnly,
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
        fork_strategy: ForkStrategy::Template("--fork {parent}"),
        managed_argv: Some(ManagedArgv {
            value_options: PRIME_VALUE_OPTIONS,
            switches: &[
                "--offline",
                "--verbose",
                "--print",
                "-p",
                "--autonomous",
                "--no-skills",
                "-ns",
                "--no-prompt-templates",
                "-np",
                "--no-themes",
                "--no-context-files",
                "-nc",
            ],
            ..ManagedArgv::EMPTY
        }),
        display_name: "Prime Agent",
        ..agent(
            "prime-agent",
            "prime-agent",
            "curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh | sh",
        )
    },
    // Neutral stand-in for e2e tests. Keep it last: `builtin_agents` cuts it off there.
    #[cfg(debug_assertions)]
    AgentDef {
        host_only: true,
        fork_strategy: ForkStrategy::Template(
            "--resume {parent} --fork-session --session-id {child}",
        ),
        structured_fork: true,
        display_name: "Fake Agent",
        ..agent("fake-agent", "fake-agent", "test-only agent, nothing to install")
    },
];

impl AgentDef<'_> {
    /// A sandbox capture through the extension sidecar writes into the hook directory.
    pub(crate) fn publishes_sandbox_sidecar(&self) -> bool {
        self.session_support
            .and_then(|support| support.capture)
            .is_some_and(|capture| {
                capture.backend == SessionCaptureBackend::ExtensionSidecar
                    && capture.sandbox == SessionCaptureContext::PaneScoped
            })
    }

    /// Whether a fork can run in this context. A host-only fork needs a host
    /// parent, and a template without `{child}` leaves the child id to the agent,
    /// so it needs a capture context that can read it.
    pub fn can_fork_in(&self, sandboxed: bool) -> bool {
        if sandboxed && self.fork_host_only {
            return false;
        }
        let agent_mints_child = matches!(self.fork_strategy, ForkStrategy::Template(_))
            && self.fork_strategy.mints_child();
        !agent_mints_child || self.captures_minted_child_in(sandboxed)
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
            "copilot" | "prime-agent" | "vibe" => Some("--model"),
            "codex" | "gemini" | "kimi" | "opencode" => Some("-m"),
            _ => None,
        })
    }

    /// Stable, non-dated aliases only: AoE pins no CLI version.
    pub fn oneshot_cheap_model(&self) -> Option<&str> {
        self.oneshot_cheap_model
    }

    /// The declared managed argv, or the generic table.
    pub fn managed_argv_table(&self) -> ManagedArgv<'_> {
        self.managed_argv.unwrap_or(GENERIC_MANAGED_ARGV)
    }

    /// Whether the scanner consumes `next` as a value, independent of managed admission.
    fn takes_value(&self, option: &str, next: Option<&str>) -> bool {
        let argv = self.managed_argv_table();
        if argv.value_options.contains(&option) {
            return true;
        }
        if argv.switches.contains(&option) {
            return false;
        }
        let has_operand = next.is_some_and(|value| !value.starts_with('-') && !value.is_empty());
        if let Some(turns) = self.startup_turns {
            if turns.value_options.contains(&option) {
                return true;
            }
            if turns.optional_value_options.contains(&option) {
                return has_operand;
            }
            if turns.switches.contains(&option) {
                return false;
            }
        }
        let resume_operand = self
            .session_support
            .is_some_and(|support| match support.resume {
                ResumeStrategy::Flag(flag) => option == flag,
                ResumeStrategy::FlagPair {
                    existing,
                    new_session,
                } => option == existing || option == new_session,
                ResumeStrategy::Subcommand(_) => false,
            });
        if resume_operand {
            return has_operand;
        }
        argv.hook_disabling_unless
            .iter()
            .any(|(name, _)| *name == option)
            || [self.model_flag, self.session_name_flag].contains(&Some(option))
            || (self.oneshot_flag_takes_prompt && self.oneshot_flag == Some(option))
            || self.instruction_value_option() == Some(option)
    }

    /// The unbound option immediately before the instruction value, if it is separate.
    fn instruction_value_option(&self) -> Option<&str> {
        let (before, _) = self.instruction_flag?.split_once("{}")?;
        let (head, argument) = before.rsplit_once(' ')?;
        if argument.starts_with('-') {
            return None;
        }
        head.rsplit(' ').next().filter(|option| {
            option.starts_with('-') && !matches!(*option, "-" | "--") && !option.contains('=')
        })
    }

    /// Each non-value word of a command (program first), with its consumed separate value.
    pub(crate) fn option_words<'w>(
        &'w self,
        words: &'w [String],
    ) -> impl Iterator<Item = (&'w str, Option<&'w str>)> + Clone {
        let mut is_value = false;
        words
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(move |(index, word)| {
                if std::mem::take(&mut is_value) {
                    return None;
                }
                let next = words.get(index + 1).map(String::as_str);
                is_value = self.takes_value(word, next);
                Some((word.as_str(), next.filter(|_| is_value)))
            })
    }

    /// The backend whose argv rules managed validation applies.
    pub fn argv_grammar(&self) -> Option<SessionCaptureBackend> {
        self.argv_grammar.or_else(|| {
            self.session_support
                .and_then(|support| support.capture)
                .map(|capture| capture.backend)
        })
    }

    /// The declared resume command for `prior_session_id`, or `None` when the agent declares
    /// none or the id is not safe to show as a command.
    pub fn resume_command_for(&self, prior_session_id: &str) -> Option<String> {
        let safe = !prior_session_id.is_empty()
            && prior_session_id.len() <= 128
            && prior_session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'));
        let template = self.resume_command.filter(|_| safe)?;
        Some(template.replacen("{id}", prior_session_id, 1))
    }

    /// Value-binding `-p` (copilot, gemini, kimi, vibe, or as a plugin declares) takes the prompt as its
    /// value, so model args must trail the prompt.
    pub fn oneshot_flag_binds_prompt(&self) -> bool {
        self.oneshot_flag_takes_prompt
            || matches!(self.name, "copilot" | "gemini" | "kimi" | "vibe")
    }

    /// The declared flag naming the agent's own session, injected only when the launch's help
    /// advertises it: an older install rejects it and exits.
    pub(crate) fn supported_session_name_flag(
        &self,
        command: &std::process::Command,
    ) -> Option<&str> {
        let flag = self.session_name_flag?;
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

    pub fn launch_base_command(&self) -> String {
        match self.launch_subcommand {
            Some(sub) => format!("{} {}", self.binary, sub),
            None => self.binary.to_string(),
        }
    }
}

/// Resolve generations from help using the launch's explicit, complete environment.
pub fn agent_generation_for(agent: &AgentDef, command: &std::process::Command) -> AgentGeneration {
    if !agent.spans_agent_generations {
        return AgentGeneration::Current;
    }
    probe_agent_generation(command, agent.legacy_help_flag())
}

/// Probe the installed binary's help under its explicit launch environment.
pub fn probe_agent_generation(
    command: &std::process::Command,
    legacy_help_flag: &str,
) -> AgentGeneration {
    with_agent_help(command, false, |help| {
        agent_generation_from_help(help, legacy_help_flag)
    })
}

pub(crate) fn agent_generation_from_help(help: &str, legacy_help_flag: &str) -> AgentGeneration {
    // Late 1.x builds also advertise --auto; only --fork distinguishes them.
    if help_advertises_flag(help, legacy_help_flag) {
        return AgentGeneration::Legacy;
    }
    if help.trim().is_empty() {
        tracing::warn!(target: "session.create",
            "agent --help did not answer, so its generation cannot be established; \
             features that depend on it cannot be applied");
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
pub(crate) const LEGACY_GENERATION_MARKER: &str = "--fork";

impl AgentDef<'_> {
    /// The help marker that distinguishes this agent's generations.
    pub(crate) fn legacy_help_flag(&self) -> &str {
        self.legacy_help_flag.unwrap_or(LEGACY_GENERATION_MARKER)
    }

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
        let before_ok = help[..index]
            .chars()
            .next_back()
            .is_none_or(|prev| !prev.is_alphanumeric() && prev != '-');
        let after_ok = help[index + flag.len()..]
            .chars()
            .next()
            .is_none_or(|next| next.is_whitespace() || next == '=' || next == ',');
        before_ok && after_ok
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
/// directory, because a version-manager shim picks its install by directory. `env` is the
/// launch wrapper's environment, which the shim's own exec inherits.
pub(crate) fn opencode_supports_standalone(
    program: &std::path::Path,
    cwd: &std::path::Path,
    env: &[(String, String)],
) -> bool {
    let mut command = ambient_help_command(program);
    for (key, value) in env {
        command.env(key, value);
    }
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

/// Whether the e2e harness asked for the Fake Agent.
#[cfg(debug_assertions)]
pub(crate) fn fake_agent_enabled() -> bool {
    // Unit tests that share a process toggle the variable, so they read it each time.
    if cfg!(test) {
        return std::env::var_os("AOE_E2E_FAKE_AGENT").is_some();
    }
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("AOE_E2E_FAKE_AGENT").is_some());
    *ENABLED
}

/// The built-in table, without the Fake Agent unless the e2e harness asked for it.
fn builtin_agents() -> &'static [AgentDef<'static>] {
    #[cfg(debug_assertions)]
    if !fake_agent_enabled() {
        return &AGENTS[..AGENTS.len() - 1];
    }
    #[cfg(all(test, debug_assertions))]
    return &AGENTS_WITH_FAKE_STORE;
    #[cfg(not(all(test, debug_assertions)))]
    AGENTS
}

/// Core's unit tests give the Fake Agent a store. The binaries e2e runs do not.
#[cfg(all(test, debug_assertions))]
static AGENTS_WITH_FAKE_STORE: std::sync::LazyLock<Vec<AgentDef<'static>>> =
    std::sync::LazyLock::new(|| {
        let mut agents = AGENTS.to_vec();
        let fake = agents.last_mut().expect("the Fake Agent is last");
        fake.native_store = Some(Box::leak(Box::new(
            aoe_plugin_api::agent_integration::AgentStoreDeclaration {
                config_dir_env: "FAKE_AGENT_HOME".into(),
                default_dir: ".fake-agent".into(),
                export_default: false,
                pin_per_conversation: true,
                transcript: Some("state/threads/{cwd}/{id}.log".into()),
            },
        )));
        agents
    });

/// Every native definition in implicit selection order, including taken-over fallbacks.
pub fn native_agents() -> impl Iterator<Item = &'static AgentDef<'static>> {
    let mut bundled = crate::plugin::bundled_agents::definitions();
    let claude = bundled.next();
    let builtins = builtin_agents();
    let kimi = builtins
        .iter()
        .position(|agent| agent.name == "kimi")
        .unwrap_or(builtins.len());
    let (before_kimi, remaining) = builtins.split_at(kimi);
    claude
        .into_iter()
        .chain(crate::plugin::bundled_agents::definition("opencode"))
        .chain(before_kimi)
        .chain(crate::plugin::bundled_agents::definition("antigravity"))
        .chain(remaining)
        .chain(bundled.filter(|agent| agent.name != "antigravity" && agent.name != "opencode"))
}

/// Whether `agent` is a native definition, not one built from a plugin declaration.
pub(crate) fn is_native(agent: &AgentDef<'_>) -> bool {
    native_agents().any(|native| std::ptr::eq(native, agent))
}

/// Names of the built-in tools. Bundled fallbacks are deliberately excluded: a
/// reserved takeover would otherwise be dropped as a builtin collision.
pub fn builtin_tool_names() -> impl Iterator<Item = &'static str> {
    builtin_agents().iter().map(|agent| agent.name)
}

/// `native_agents` minus the bundled fallbacks an active plugin has taken over.
pub fn listed_agents() -> impl Iterator<Item = &'static AgentDef<'static>> {
    let registry = crate::plugin::registry();
    native_agents()
        .filter(move |agent| !crate::plugin::bundled_agents::taken_over(&registry, agent.name))
}

/// Display name and install hint of `tool`: the listed native agent, else the
/// approved plugin declaration that provides it.
pub fn labels_for(tool: &str) -> Option<(String, String)> {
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
pub fn native_definition(name: &str) -> Option<&'static AgentDef<'static>> {
    native_agents().find(|agent| agent.name == name)
}

/// The names earlier releases launched the native agent whose binary is `binary` as.
pub fn retired_binaries(binary: &str) -> &'static [&'static str] {
    native_agents()
        .find(|agent| agent.binary == binary)
        .map_or(&[], |agent| agent.retired_binaries)
}

/// Every name the native agent launched as `binary` runs as: its binary and its retired names, whichever
/// of them `binary` is. A name no agent retired stands alone.
pub fn binary_family(binary: &str) -> Vec<&str> {
    native_agents()
        .find(|agent| agent.binary == binary || agent.retired_binaries.contains(&binary))
        .map_or_else(
            || vec![binary],
            |agent| {
                std::iter::once(agent.binary)
                    .chain(agent.retired_binaries.iter().copied())
                    .collect()
            },
        )
}

/// The native definition a stored command runs, even while a declaration hides it.
pub fn execution_definition(tool: &str, command: &str) -> Option<&'static AgentDef<'static>> {
    get_agent(tool)
        .or_else(|| native_definition(tool).filter(|a| command.is_empty() || command == a.binary))
}

pub fn registry_lifecycle(name: &str) -> AgentLifecycle {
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

/// Whether `acp_agent`'s session id is the one `execution_agent`'s CLI resumes.
/// `execution_agent` is the native identity the session runs as, not its tool name.
pub fn acp_transcript_cli_resumable(
    registry: &crate::acp::AgentRegistry,
    execution_agent: &str,
    acp_agent: &str,
) -> bool {
    registry.resolved(acp_agent).is_some_and(|agent| {
        agent.transcript_shared_with_cli && agent.paired_tool.as_deref() == Some(execution_agent)
    }) && crate::session::capture::store::transcript_layout(execution_agent).is_some()
        // The worker records a store under this key; an alias with none has nothing to resume.
        && crate::session::capture::store::transcript_layout(acp_agent).is_some()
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

pub fn hook_install_required(agent: &AgentDef, agent_hooks_enabled: bool) -> bool {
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
            matcher: None,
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

pub fn canonical_agent_name(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    native_agents()
        .find(|agent| agent.name == lower || agent.aliases.contains(&lower.as_str()))
        .map(|agent| agent.name)
}

/// The native agent whose name, alias or binary is the file name of `word`.
fn named_agent(word: &str) -> Option<&'static str> {
    let file = std::path::Path::new(word).file_name()?.to_str()?;
    canonical_agent_name(file).or_else(|| {
        native_agents()
            .find(|agent| agent.binary.eq_ignore_ascii_case(file))
            .map(|agent| agent.name)
    })
}

/// The agent `cmd` launches. In a list such as `cd dir && agent`, the last command that
/// names one decides. An unterminated quote, which `shell_words` refuses, names none, so the
/// longest agent name decides.
fn launched_agent(cmd: &str) -> Option<&'static str> {
    let tokens = command_tokens(cmd)?;
    tokens
        .split(|token| token.operator)
        .rev()
        .find_map(|command| {
            command_agent(
                &command
                    .iter()
                    .map(|token| token.text.clone())
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
}

#[derive(Debug)]
struct Token {
    text: String,
    operator: bool,
}

fn word_token(text: String) -> Token {
    Token {
        text,
        operator: false,
    }
}

/// `shell_words::split`'s words, with each unquoted `&&`, `||`, `;`, `|` or `&` cut out as an
/// operator, also when glued to a word. An `&` or `|` beside a redirection (`2>&1`, `&>`,
/// `>|`) is not an operator, and nothing splits inside `( )`, `${ }` or backticks.
fn command_tokens(cmd: &str) -> Option<Vec<Token>> {
    enum State {
        Delimiter,
        Backslash,
        Unquoted,
        UnquotedBackslash,
        Single,
        Double,
        DoubleBackslash,
        Comment,
    }
    use State::*;
    let (mut tokens, mut word, mut state) = (Vec::new(), String::new(), Delimiter);
    // `prev`: the last character added, if it was unquoted. Inside `${ }` a `(` or `)` is text,
    // as in `${X:-(}`; outside, each one opens or closes a group, whatever comes before it.
    let (mut parens, mut braces, mut prev, mut backtick) = (0usize, 0usize, None, false);
    let mut chars = cmd.chars().peekable();
    loop {
        let last = prev.take();
        state = match (state, chars.next()) {
            (Delimiter | Comment, None) => break,
            (Unquoted, None) => {
                tokens.push(word_token(word));
                break;
            }
            (Backslash | UnquotedBackslash, None) => {
                word.push('\\');
                tokens.push(word_token(word));
                break;
            }
            (Single | Double | DoubleBackslash, None) => return None,
            (Delimiter | Unquoted, Some('\'')) => Single,
            (Delimiter | Unquoted, Some('"')) => Double,
            (Delimiter, Some('\\')) => Backslash,
            (Unquoted, Some('\\')) => {
                prev = last;
                UnquotedBackslash
            }
            (Delimiter, Some(' ' | '\t' | '\n')) => Delimiter,
            (Unquoted, Some(' ' | '\t' | '\n')) => {
                tokens.push(word_token(std::mem::take(&mut word)));
                Delimiter
            }
            (Delimiter, Some('#')) => Comment,
            (Backslash, Some('\n')) => Delimiter,
            (UnquotedBackslash, Some('\n')) => {
                prev = last;
                Unquoted
            }
            (Backslash | UnquotedBackslash, Some(c)) => {
                word.push(c);
                Unquoted
            }
            (current @ (Delimiter | Unquoted), Some(c @ (';' | '&' | '|')))
                if parens == 0
                    && braces == 0
                    && !backtick
                    && !(c != ';' && matches!(last, Some('>' | '<')))
                    && !(c == '&' && chars.peek() == Some(&'>')) =>
            {
                if matches!(current, Unquoted) {
                    tokens.push(word_token(std::mem::take(&mut word)));
                }
                let doubled = c != ';' && chars.next_if_eq(&c).is_some();
                let operator = match (c, doubled) {
                    ('&', true) => "&&",
                    ('|', true) => "||",
                    ('&', false) => "&",
                    ('|', false) => "|",
                    _ => ";",
                };
                tokens.push(Token {
                    text: operator.into(),
                    operator: true,
                });
                Delimiter
            }
            (Delimiter | Unquoted, Some(c)) => {
                match c {
                    '{' if last == Some('$') => braces += 1,
                    '}' if braces > 0 => braces -= 1,
                    '(' if braces == 0 => parens += 1,
                    ')' if braces == 0 => parens = parens.saturating_sub(1),
                    '`' => backtick = !backtick,
                    _ => {}
                }
                prev = Some(c);
                word.push(c);
                Unquoted
            }
            (Single, Some('\'')) | (Double, Some('"')) => Unquoted,
            (Single, Some(c)) => {
                word.push(c);
                Single
            }
            (Double, Some('\\')) => DoubleBackslash,
            (Double, Some(c)) => {
                word.push(c);
                Double
            }
            (DoubleBackslash, Some('\n')) => Double,
            (DoubleBackslash, Some(c)) => {
                if !matches!(c, '$' | '`' | '"' | '\\') {
                    word.push('\\');
                }
                word.push(c);
                Double
            }
            (Comment, Some('\n')) => Delimiter,
            (Comment, Some(_)) => Comment,
        };
    }
    Some(tokens)
}

/// One command's agent: its program, after any variable assignments, when that names an
/// agent; else, when the program's file name contains no agent name, the first later word
/// naming one, skipping assignments and options. `Some(None)` leaves the command to the
/// search: its program contains an agent name, or the word naming one may be an option's
/// value. `None` names nothing.
fn command_agent(words: &[String]) -> Option<Option<&'static str>> {
    let is_assignment = |word: &str| {
        word.split_once('=')
            .is_some_and(|(key, _)| crate::session::environment::is_valid_env_key(key))
    };
    let mut words = words.iter().skip_while(|word| is_assignment(word));
    let program = words.next()?;
    if let Some(agent) = named_agent(program) {
        return Some(Some(agent));
    }
    let file = std::path::Path::new(program)
        .file_name()?
        .to_str()?
        .to_lowercase();
    if native_agents().any(|agent| file.contains(agent.name) || file.contains(agent.binary)) {
        return Some(None);
    }
    let mut after_option = false;
    for word in words {
        let option = word.starts_with('-');
        if !(option || is_assignment(word)) {
            if let Some(agent) = named_agent(word) {
                // It may be the option's value (`sudo -u claude`) or its program (`env -i omp`),
                // so the search decides.
                return Some((!after_option).then_some(agent));
            }
        }
        // A bare `--` ends the options and takes no value.
        after_option = option && !word.contains('=') && word != "--";
    }
    None
}

/// The agent `launched_agent` finds decides, as an argument may name another (a model, a path).
/// Otherwise the longest agent name in `cmd` wins.
/// `None` for an agent a plugin has taken over.
pub fn resolve_tool_name(cmd: &str) -> Option<&'static str> {
    if let Some(launched) = launched_agent(cmd) {
        return listed_agents()
            .map(|agent| agent.name)
            .find(|name| *name == launched);
    }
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

/// The tool a session launches when its caller named none. A configured tool is kept even
/// when it is not available; the host install check runs only for an explicit tool, so an
/// implicit one is not checked there. With none configured (or a blank one) the first
/// available tool wins, else the first listed agent (a sandbox image ships it).
pub fn resolve_default_tool(
    configured: Option<String>,
    available: &[String],
) -> anyhow::Result<String> {
    configured
        .filter(|name| !name.trim().is_empty())
        .or_else(|| available.first().cloned())
        .or_else(|| listed_agents().next().map(|agent| agent.name.to_owned()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No agent is available. Install one, or set session.default_tool to a configured agent"
            )
        })
}

#[derive(Debug)]
pub enum DefaultToolError {
    Unresolved { name: String, held: Option<String> },
    NoneAvailable(anyhow::Error),
}

/// The agent session create launches for the configured default. A name that matches no
/// agent comes back, trimmed, in the error, with the remote-hold reason when one applies.
pub fn resolve_session_default(
    session: &crate::session::config::SessionConfig,
    available: &[String],
) -> Result<String, DefaultToolError> {
    let named = session
        .default_tool
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| named_default(session, available, name))
        .transpose()?;
    let tool = resolve_default_tool(named, available).map_err(DefaultToolError::NoneAvailable)?;
    Ok(canonical_tool(session, tool))
}

fn named_default(
    session: &crate::session::config::SessionConfig,
    available: &[String],
    name: &str,
) -> Result<String, DefaultToolError> {
    let has_command = |command: &String| !command.trim().is_empty();
    if session.custom_agents.get(name).is_some_and(has_command)
        || available.iter().any(|tool| tool == name)
    {
        return Ok(name.to_owned());
    }
    // Exact names and aliases only: substring matching is for commands, so a default of
    // "retired-agent" must not launch Cursor.
    if let Some(agent) = canonical_agent_name(name).and_then(get_agent) {
        return Ok(agent.name.to_owned());
    }
    let custom_names = session
        .custom_agents
        .iter()
        .filter(|(_, command)| has_command(command))
        .map(|(custom, _)| custom.as_str());
    crate::plugin::agent_integration::resolve_declared_name(
        &crate::plugin::registry(),
        name,
        custom_names,
    )
    .map_err(|held| DefaultToolError::Unresolved {
        name: name.to_owned(),
        held,
    })
}

/// The agent a session inherits from its parent. Unlike a default, an unknown name is kept.
pub fn resolve_inherited_tool(
    session: &crate::session::config::SessionConfig,
    tool: String,
    available: &[String],
) -> anyhow::Result<String> {
    resolve_default_tool(Some(tool), available).map(|tool| canonical_tool(session, tool))
}

/// The bundled agent `tool` names exactly, by name or alias; any custom agent keeps its name.
fn canonical_tool(session: &crate::session::config::SessionConfig, tool: String) -> String {
    if session.custom_agents.contains_key(&tool) {
        return tool;
    }
    canonical_agent_name(tool.trim())
        .and_then(get_agent)
        .map_or(tool, |agent| agent.name.to_owned())
}

/// The default agent for a client that only shows it: an unresolved name stays as configured.
pub fn session_default_or_configured(session: &crate::session::config::SessionConfig) -> String {
    let available = crate::tmux::AvailableTools::detect_with_custom_agents(session);
    match resolve_session_default(session, available.available_list()) {
        Ok(tool) => tool,
        Err(DefaultToolError::Unresolved { name, .. }) => name,
        Err(DefaultToolError::NoneAvailable(_)) => String::new(),
    }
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

    /// A preassigning spec mints in the context in use, and only where that context is pane scoped.
    #[test]
    fn preassign_mints_only_in_a_pane_scoped_context_in_use() {
        use SessionCaptureContext::{ManagedExclusiveStore, PaneScoped, Preassigned, Unsupported};
        let spec = |host, sandbox, preassign| SessionCaptureSpec {
            backend: SessionCaptureBackend::ExtensionSidecar,
            host,
            sandbox,
            preassign,
        };
        for (host, sandbox, preassign, sandboxed, mints) in [
            (PaneScoped, Unsupported, true, false, true),
            (PaneScoped, Unsupported, true, true, false),
            (Unsupported, PaneScoped, true, true, true),
            (Unsupported, PaneScoped, true, false, false),
            (PaneScoped, PaneScoped, true, true, true),
            (Preassigned, ManagedExclusiveStore, true, false, false),
            (Preassigned, ManagedExclusiveStore, true, true, false),
            (PaneScoped, PaneScoped, false, false, false),
        ] {
            assert_eq!(
                spec(host, sandbox, preassign).preassigns_in(sandboxed),
                mints,
                "{host:?} {sandbox:?} preassign={preassign} sandboxed={sandboxed}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn default_tool_keeps_configured_else_first_available_else_first_listed() {
        let first_listed = listed_agents().next().map(|agent| agent.name);
        let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let cases = [
            (Some("x"), list(&["a", "b"]), Some("x")),
            (None, list(&["a", "b"]), Some("a")),
            (Some(" "), list(&["a", "b"]), Some("a")),
            (None, list(&[]), first_listed),
        ];
        for (configured, available, expected) in cases {
            let got = resolve_default_tool(configured.map(String::from), &available);
            assert_eq!(got.ok().as_deref(), expected);
        }
    }

    #[test]
    fn antigravity_precedes_kimi_for_an_implicit_default() {
        let available: Vec<_> = native_agents()
            .filter(|agent| matches!(agent.binary, "agy" | "kimi"))
            .map(|agent| agent.name.to_owned())
            .collect();
        assert_eq!(
            resolve_default_tool(None, &available).unwrap(),
            "antigravity"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_session_default_resolves_to_the_agent_session_create_picks() {
        let dir = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_agent_plugin(
            "acme.zz",
            "id = \"acme.zz\"\nname = \"Z\"\nversion = \"0.1.0\"\napi_version = 21\n\
             [[agent_integrations]]\ntool = \"zz\"\ncommand = \"zz\"\n\
             [agent_integrations.launch]\naliases = [\"zz-helper\"]\n",
        );
        let available = vec!["first".to_string(), "second".to_string()];
        let unresolved = |name: &str| Err((name.to_string(), None));
        let custom_claude = Some(("Claude", "my-claude"));
        let cases = [
            (Some("Claude"), None, Ok("claude".into())),
            (Some("open-code"), None, Ok("opencode".into())),
            (Some(" my-agent "), None, Ok("my-agent".into())),
            (Some("Claude"), custom_claude, Ok("Claude".into())),
            (Some("zz-helper"), None, Ok("zz".into())),
            (Some("second"), None, Ok("second".into())),
            (Some(" "), None, Ok("first".into())),
            (None, None, Ok("first".into())),
            (Some(" nope "), None, unresolved("nope")),
            (Some("empty-agent"), None, unresolved("empty-agent")),
        ];
        let mut mismatches = Vec::new();
        for (default, extra, expected) in cases {
            let mut session = crate::session::config::SessionConfig::default();
            let base = [("my-agent", "my-agent --run"), ("empty-agent", " ")];
            for (name, command) in base.into_iter().chain(extra) {
                session.custom_agents.insert(name.into(), command.into());
            }
            session.default_tool = default.map(String::from);
            let got = match resolve_session_default(&session, &available) {
                Ok(tool) => Ok(tool),
                Err(DefaultToolError::Unresolved { name, held }) => Err((name, held)),
                Err(DefaultToolError::NoneAvailable(err)) => Err((format!("none: {err}"), None)),
            };
            if got != expected {
                mismatches.push(format!("{default:?}: got {got:?}, want {expected:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    #[test]
    #[serial_test::serial]
    fn a_default_shown_to_clients_is_the_agent_session_create_picks() {
        let dir = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        let mut mismatches = Vec::new();
        for (default, expected) in [("Claude", "claude"), ("nope", "nope")] {
            let session = crate::session::config::SessionConfig {
                default_tool: Some(default.into()),
                ..Default::default()
            };
            let got = session_default_or_configured(&session);
            if got != expected {
                mismatches.push(format!("{default}: got {got:?}, want {expected:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    /// Debug builds contain the Fake Agent, but only the e2e harness may see it.
    #[test]
    #[serial_test::serial]
    fn fake_agent_stays_hidden_without_the_e2e_harness() {
        // A developer's shell may export the harness variable.
        let harness = cfg!(debug_assertions) && std::env::var_os("AOE_E2E_FAKE_AGENT").is_some();
        assert_eq!(
            builtin_tool_names().any(|name| name == "fake-agent"),
            harness
        );
        assert_eq!(native_definition("fake-agent").is_some(), harness);
        let plugins = crate::plugin::PluginRegistry::from_test_plugins(Vec::new());
        let registry = crate::acp::agent_registry::AgentRegistry::with_snapshot(&plugins);
        assert_eq!(registry.get("fake-agent").is_some(), harness);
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
        let plugins = crate::plugin::PluginRegistry::from_test_plugins(Vec::new());
        let registry = crate::acp::agent_registry::AgentRegistry::with_snapshot(&plugins);
        let resumable = |execution, acp| acp_transcript_cli_resumable(&registry, execution, acp);
        assert!(resumable("claude", "claude"));
        assert!(resumable("claude", "claude-code"));
        assert!(!resumable("claude", "codex"));
        assert!(!resumable("claude", "aoe-agent"));
        assert!(!resumable("codex", "codex"));
    }

    #[test]
    fn generation_marker_selects_the_legacy_arm() {
        assert_eq!(
            agent_generation_from_help("--legacy-auto", "--legacy-auto"),
            AgentGeneration::Legacy
        );
        assert_eq!(
            agent_generation_from_help("--auto", "--legacy-auto"),
            AgentGeneration::Current
        );
        assert_eq!(
            agent_generation_from_help("", "--legacy-auto"),
            AgentGeneration::Unknown
        );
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
        // A mode spanning two generations is always on when either arm is.
        static ON: YoloMode = YoloMode::AlwaysYolo;
        static FLAG: YoloMode = YoloMode::CliFlag("--yolo");
        for (legacy, current, expected) in [
            (&ON, &ON, true),
            (&ON, &FLAG, true),
            (&FLAG, &ON, true),
            (&FLAG, &FLAG, false),
        ] {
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
            assert_eq!(
                agent.oneshot_cheap_model(),
                (name == "claude").then_some("haiku")
            );

            let expected = match agent.name {
                "claude" | "codex" => Some(HookIdentityField::SessionId),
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
        assert!(opencode_supports_standalone(&shim, &v2, &[]));
        assert!(!opencode_supports_standalone(&shim, &v1, &[]));
        // The shim now dispatches to 2.x here: a cached answer must not outlive that.
        std::fs::write(v1.join(".v2"), "").unwrap();
        assert!(opencode_supports_standalone(&shim, &v1, &[]));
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
            ("  --name <title>\n", "--name", true),
            ("  --top-n <N>\n", "-n", false),
            ("  -n, --name <title>\n", "-n", true),
        ];
        for (help, flag, expected) in cases {
            assert_eq!(help_advertises_flag(help, flag), expected, "{help:?}");
        }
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
    #[serial_test::serial]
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
            // Longest token wins: prime-agent contains cursor's "agent" alias.
            ("prime-agent --mode acp", Some("prime-agent")),
            ("unknown-tool", None),
            // The program wins over an agent named in its path or arguments.
            ("omp --model anthropic/claude-sonnet-4-6", Some("omp")),
            ("/opt/claude/bin/omp", Some("omp")),
            ("HOME='/srv/my claude' omp", Some("omp")),
            ("PROJECT_ROOT=/tmp/.. omp --model claude", Some("omp")),
            ("/opt/a=b/omp --model claude", Some("omp")),
            (
                "claude --append-system-prompt 'use opencode'",
                Some("claude"),
            ),
            // Any other program falls back to the whole command.
            ("claude-wrapper --mode agent", Some("claude")),
            ("env -u claude opencode", Some("opencode")),
            ("npx -y @openai/codex", Some("codex")),
            ("cd /tmp && claude", Some("claude")),
            // A program naming no agent leaves the first later word naming one to decide.
            ("env FOO=1 omp --model claude-sonnet-4-6", Some("omp")),
            ("FOO=1 omp --model claude-sonnet-4-6", Some("omp")),
            ("cursor-agent --model claude-sonnet-4-6", Some("cursor")),
            // A program containing an agent name keeps the search.
            ("claude-wrapper omp", Some("claude")),
            ("env -- omp --model claude", Some("omp")),
            // The last command of a list decides, not a directory named like an agent.
            ("cd /tmp/claude && opencode", Some("opencode")),
            ("source ~/.env && omp --model claude", Some("omp")),
            // A quoted or escaped operator is an argument, not a list boundary.
            ("claude --append-system-prompt '|' opencode", Some("claude")),
            (r"claude --append-system-prompt \| opencode", Some("claude")),
            ("claude # note ; opencode", Some("claude")),
            (r"claude a\ #b ; opencode", Some("opencode")),
            ("claude $(x; opencode)", Some("claude")),
            ("claude `echo; opencode`", Some("claude")),
            (
                "opencode --prompt ${PROMPT:-hello(}; claude",
                Some("claude"),
            ),
            ("claude $(echo $((1)); opencode --version)", Some("claude")),
            ("claude $(a=(x); opencode --version)", Some("claude")),
            (
                "claude --append-system-prompt ${PROMPT:-hello(foo|opencode|bar)}",
                Some("claude"),
            ),
            ("claude @(foo|opencode|bar)", Some("claude")),
            ("claude ${X:-a;b}", Some("claude")),
            ("claude $(echo ${X:-)}; opencode)", Some("claude")),
            ("claude 2>\\\n&1 opencode", Some("claude")),
            ("claude path\u{00a0}#name ; opencode", Some("opencode")),
            ("claude # note\ntrue && opencode", Some("opencode")),
            ("claude # note\nopencode && codex", Some("codex")),
            ("claude 2>&1 opencode", Some("claude")),
            ("claude &>log opencode", Some("claude")),
            ("claude >|f opencode", Some("claude")),
            // An unquoted operator splits also when glued to a word.
            ("opencode; claude", Some("claude")),
            ("opencode ;claude", Some("claude")),
            ("opencode;claude", Some("claude")),
            ("claude;opencode", Some("opencode")),
            ("a;claude", Some("claude")),
            ("a&&claude", Some("claude")),
            ("cd dir&&claude", Some("claude")),
            ("cd /tmp/opencode;claude", Some("claude")),
            ("opencode&&claude", Some("claude")),
            ("opencode|claude", Some("claude")),
            ("opencode 2>&1|claude", Some("claude")),
            ("opencode ';'claude", Some("opencode")),
            // A group is one command whose program is `(cd`, so the search finds its one agent.
            ("(cd x; opencode)", Some("opencode")),
            // An agent named after an option may be its value, so the search decides.
            ("caffeinate -i opencode ~/src/codex", Some("opencode")),
            // An assignment's value is never the program.
            ("env X=/opt/claude omp", Some("omp")),
        ];
        for (cmd, expected) in cases {
            // The tokens are shell_words' words, cut further only beside an operator.
            match (command_tokens(cmd), shell_words::split(cmd).ok()) {
                (None, None) => {}
                (Some(tokens), Some(words)) => {
                    let mut tokens = tokens.iter();
                    for word in words {
                        let mut parts: Vec<&Token> = tokens.next().into_iter().collect();
                        while parts.iter().map(|t| t.text.len()).sum::<usize>() < word.len() {
                            let Some(token) = tokens.next() else { break };
                            parts.push(token);
                        }
                        let joined: String = parts.iter().map(|t| t.text.as_str()).collect();
                        let cut_at_operator =
                            parts.windows(2).all(|pair| pair.iter().any(|t| t.operator));
                        assert!(
                            joined == word && cut_at_operator,
                            "words differ from shell_words for {cmd:?} at {word:?}"
                        );
                    }
                    assert!(tokens.next().is_none(), "extra tokens for {cmd:?}");
                }
                (tokens, words) => panic!("{cmd:?}: {tokens:?} against {words:?}"),
            }
            assert_eq!(resolve_tool_name(cmd), expected, "{cmd:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_agent_a_plugin_took_over_is_not_replaced_by_one_in_its_arguments() {
        let dir = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_omp_takeover("omp-next");
        assert_eq!(resolve_tool_name("omp --model claude"), None);
        assert_eq!(resolve_tool_name("env FOO=1 omp --model claude"), None);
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
