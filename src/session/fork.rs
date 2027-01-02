//! Pure fork-eligibility logic for terminal sessions, plus the one-shot fork seed a new session
//! carries.

use crate::agents::{native_definition, AgentDef, ForkStrategy};
use crate::session::capture::store::transcript_layout;
use crate::session::ConversationProvenance;
use aoe_plugin_api::agent_integration::AgentStoreDeclaration;

/// The kind of one-shot fork a freshly-created session should perform on its first launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkSeed {
    /// Terminal fork: resume `parent_agent_session_id` with the agent's fork
    /// flag, writing to the pre-generated `child_session_id`.
    Terminal {
        parent: Box<crate::session::ConversationBinding>,
        child_session_id: String,
        /// The parent row's own native agent when the parent's binding is
        /// unattributed, so the surface building the child can hold the launch to
        /// the parent's identity: the launch-time check skips an unattributed
        /// binding, so nothing else would. `None` for a qualified binding, whose
        /// identity the launch already checks.
        unattributed_parent_agent: Option<String>,
        /// The source sandbox's image, or `None` when the source runs on the host.
        source_image: Option<String>,
    },
    /// Structured fork: send ACP `session/fork` against
    /// `parent_acp_session_id`; the adapter mints the child id.
    Structured {
        parent_acp_session_id: String,
        /// The sandboxed source's agent store, which only the Daemon sets.
        source_store: Option<std::path::PathBuf>,
    },
}

// Each sandbox has its own agent store, so a conversation is only copied from one into another.
pub const SANDBOXED_CHILD_STRUCTURED_FORK: &str = "A Structured view fork runs in a sandbox only when the session it forks does, because otherwise the new sandbox wouldn't have the conversation. Fork without a sandbox, or start a new session instead.";

pub const STRUCTURED_FORK_NEEDS_FORKING_AGENT: &str =
    "A structured fork requires an ACP agent that supports forking";

const SWITCHED_AGENT_SANDBOXED_FORK: &str = "This session was switched to another agent, and its sandbox has no folder for that agent's conversations, so it can't be forked. Nothing was created. Start a new session instead.";

/// Why `store`'s agent can't fork from a sandbox, if it can't.
pub fn sandbox_fork_refusal(store: Option<&AgentStoreDeclaration>) -> Option<&'static str> {
    store
        .and_then(AgentStoreDeclaration::transcript_layout)
        .is_none()
        .then_some("This agent doesn't say which file holds its conversation, so a sandboxed session of it can't be forked. Nothing was created. Start a new session instead.")
}

const REPLACED_ADAPTER_SANDBOXED_FORK: &str = "A plugin changes how this agent runs, so AoE can't tell where its conversation is kept and can't fork it from a sandbox. Nothing was created. Start a new session instead.";

const UNMOUNTED_SANDBOXED_FORK: &str = "This session's sandbox has no folder for this agent's conversations, so it can't be forked. Nothing was created. Start a new session instead.";

/// [`sandbox_fork_refusal`] for the store of the agent a structured fork of
/// `tool`/`agent_name` runs, which the sandbox only has when `tool` is that agent.
pub fn sandbox_fork_refusal_for(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static str> {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    // Only the bundled adapter or the user's own wrapper says which store a fork reads.
    if !session.agent_acp_cmd.contains_key(resolved) {
        if adapter_native_tool(registry, resolved, session).is_none() {
            return sandbox_fork_refusal(None);
        }
        if registry
            .launched_row(resolved, session)
            .is_some_and(|row| !row.runs_bundled_adapter())
        {
            return Some(REPLACED_ADAPTER_SANDBOXED_FORK);
        }
    }
    let agent = structured_fork_native_agent(registry, tool, agent_name, session);
    let mounted =
        crate::session::config::container_config::resolve_active_agent(tool, None, session);
    if agent.map(|agent| agent.name) != mounted.map(|agent| agent.name) {
        // An agent paired to `tool` is its own, so nothing was switched.
        let own = registry
            .resolved(resolved)
            .is_some_and(|row| row.paired_tool.as_deref() == Some(tool));
        return Some(if own {
            UNMOUNTED_SANDBOXED_FORK
        } else {
            SWITCHED_AGENT_SANDBOXED_FORK
        });
    }
    sandbox_fork_refusal(agent.and_then(|agent| agent.native_store))
}

/// [`sandbox_fork_refusal_for`] for `profile` and the project at `project_path`.
pub fn sandbox_fork_refusal_in(
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
) -> Option<&'static str> {
    sandbox_fork_refusal_for(
        &crate::acp::AgentRegistry::with_defaults(),
        tool,
        agent_name,
        &crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            profile,
            project_path,
        )
        .session,
    )
}

/// Why a fork was refused, for a user-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkDenied {
    /// The agent's CLI has no fork capability (terminal path).
    AgentCannotFork { agent: String },
    /// The agent mints the fork's child id, and AoE cannot capture it where the
    /// parent runs (or cannot tell where that is).
    ChildNotCapturable { agent: String },
    /// As `ChildNotCapturable` on the host, where a sandboxed parent could fork.
    ForksOnlyInSandbox { agent: String },
    /// The agent forks only on the host, and the parent runs in a sandbox.
    SandboxedParent { agent: String },
    /// The parent names no single conversation to fork: no row carries the id,
    /// or the rows that do name different conversations.
    NoParentSession,
    /// A conversation id is recorded, but no qualified record names the
    /// conversation it is, so it cannot be shown to name a conversation to fork.
    /// `preallocated` is true when the binding's provenance is `preallocated`:
    /// the launch reserved the id and no qualified binding was ever published
    /// for it, which is not the same as no conversation having run (the native
    /// command is launched before the binding is written), so the remedy is a
    /// message rather than an assertion about a conversation that does not
    /// exist. `recorded` is the id the parent carries, and it is the value a
    /// qualification re-asserts.
    /// `preallocated` is also true while the launching plugin reports the id unwritten.
    UnqualifiedParent {
        preallocated: bool,
        recorded: String,
    },
    /// The parent is a fork whose launch has not happened, so it holds no
    /// conversation of its own: the first launch is the fork.
    UnlaunchedFork,
}

impl ForkDenied {
    /// The refusal phrased for a user, so the wording and its remedy live in
    /// one place. `title` names the session as the user knows it; `id` is what
    /// the remedy carries, because `resolve_session` resolves a title to
    /// whichever row it meets first, so an id is the only session name a
    /// printed command can act on. `profile` is the store the parent lives in,
    /// which the remedy has to name: `set-session-id` opens only the store
    /// the profile names.
    pub fn user_message(&self, title: &str, id: &str, profile: &str) -> String {
        match self {
            Self::AgentCannotFork { agent } => format!(
                "Nothing to fork: session '{title}' runs agent '{agent}', which has no native fork capability."
            ),
            Self::ChildNotCapturable { agent } => format!(
                "Nothing to fork: session '{title}' runs agent '{agent}', which mints the forked conversation id, and AoE can't capture that id where the fork would run."
            ),
            Self::ForksOnlyInSandbox { agent } => format!(
                "Nothing to fork: session '{title}' runs agent '{agent}', which mints the forked conversation id, and that id can only be captured for sandboxed sessions."
            ),
            Self::SandboxedParent { agent } => format!(
                "Nothing to fork: session '{title}' runs agent '{agent}' in a sandbox, and AoE forks this agent only on the host."
            ),
            Self::NoParentSession => format!(
                "Nothing to fork: session '{title}' has no single captured conversation to fork from: it has captured none, or more than one session records this conversation id."
            ),
            Self::UnqualifiedParent { preallocated: false, recorded } => format!(
                "Nothing to fork: session '{title}' records conversation '{recorded}', which nothing qualifies, so which conversation it names is unknown. Qualify it with `{command}`.",
                command = qualify_command(id, recorded, profile)
            ),
            Self::UnqualifiedParent { preallocated: true, .. } => format!(
                "Nothing to fork: session '{title}' has no qualified conversation to fork from. Send it at least one message first."
            ),
            Self::UnlaunchedFork => format!(
                "Nothing to fork: session '{title}' is a fork that has not launched yet. Start it once, then fork from the child conversation."
            ),
        }
    }
}

/// The one command that re-asserts a recorded id. It names the profile,
/// because `set-session-id` opens only the store that profile names, and a
/// remedy run against the default profile would qualify nothing. It carries
/// the session id, not the title, because `resolve_session` resolves a title
/// to whichever row it meets first, and each value is quoted so one holding a
/// space stays one argument. Backticks delimit it in prose: the apostrophe
/// would be one more shell metacharacter to demangle, the backtick only marks
/// a span.
fn qualify_command(id: &str, recorded: &str, profile: &str) -> String {
    format!(
        "aoe -p {} session set-session-id {} {}",
        shell_words::quote(profile),
        shell_words::quote(id),
        shell_words::quote(recorded)
    )
}

/// The conversation an explicit fork would carry, with the evidence for it
/// spelled out: a binding proves which native conversation the id names, a
/// bare recorded id proves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkParentRef<'a> {
    /// The id has a binding whose provenance says how far it is trusted, so an
    /// unqualified one is still evidence of something.
    Bound(&'a crate::session::ConversationBinding),
    /// The row records an id a migration left unattributed: no binding
    /// qualifies it, so the store comes from the context this launch resolves.
    /// `agent` is the row's own native agent, which decides whether a fork
    /// can be dispatched at all.
    Unattributed {
        binding: &'a crate::session::ConversationBinding,
        agent: &'a str,
    },
    /// The id is recorded with no binding behind it, so no record names the
    /// agent, store or directory it belongs to.
    Recorded(&'a str),
    /// The row is a fork whose launch has not happened, so it holds no
    /// conversation of its own.
    Unlaunched,
}

impl<'a> ForkParentRef<'a> {
    /// The conversation the parent records, or `None` when the row holds none
    /// of its own, so it names no conversation a fork could name.
    pub fn session_id(self) -> Option<&'a str> {
        match self {
            Self::Bound(binding) | Self::Unattributed { binding, .. } => Some(&binding.session_id),
            Self::Recorded(session_id) => Some(session_id),
            Self::Unlaunched => None,
        }
    }

    /// The binding, when the parent still has one.
    pub fn binding(self) -> Option<&'a crate::session::ConversationBinding> {
        match self {
            Self::Bound(binding) | Self::Unattributed { binding, .. } => Some(binding),
            Self::Recorded(_) | Self::Unlaunched => None,
        }
    }

    /// The native agent the conversation belongs to, when a record names it.
    fn agent(self) -> Option<&'a str> {
        match self {
            Self::Unattributed { agent, .. } => Some(agent),
            _ => self
                .binding()
                .and_then(|binding| binding.execution.as_ref())
                .map(|execution| execution.agent.as_str()),
        }
    }

    /// Whether the binding is strong enough to fork on.
    pub fn is_known(self) -> bool {
        self.binding()
            .is_some_and(crate::session::ConversationBinding::is_known)
    }

    /// How admissible this parent is as a fork source: a qualified binding
    /// first, a row a migration left unattributed next, and a candidate
    /// nothing qualifies last. Several rows can record one id, so ranking by
    /// this before breaking ties on `id` keeps a refusal from being decided
    /// by which row the store happened to return first.
    pub fn admissibility(self) -> u8 {
        match self {
            Self::Bound(binding) if binding.is_known() => 0,
            Self::Unattributed { .. } => 1,
            _ => 2,
        }
    }
}

/// Process-wide default ACP registry, used only to answer "does this built-in tool have an ACP
/// adapter?" for capability checks that have no profile-resolved config handy.
pub(crate) fn builtin_acp_registry() -> &'static crate::acp::AgentRegistry {
    static REG: std::sync::OnceLock<crate::acp::AgentRegistry> = std::sync::OnceLock::new();
    REG.get_or_init(crate::acp::AgentRegistry::builtin)
}

/// True when the `registry` row that `tool`/`agent_name` launches has an adapter that supports
/// ACP `session/fork`. User config can replace any row but a built-in one, so for the others
/// [`configured_structured_fork_capable`] answers.
pub fn structured_fork_capable(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
) -> bool {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    registry
        .resolved(resolved)
        .is_some_and(|row| row.structured_fork)
}

/// Whether the native agent behind `agent` has a built-in ACP adapter that forks.
fn native_structured_fork(agent: &str) -> bool {
    crate::agents::terminal_tool_for_acp_agent(agent)
        .and_then(native_definition)
        .is_some_and(|def| def.structured_fork)
}

/// Whether `name` is a built-in ACP agent that forks, whatever config or a plugin says.
fn builtin_forks(name: &str) -> bool {
    builtin_acp_registry().get(name).is_some() && native_structured_fork(name)
}

/// Whether `agent_detect_as` sends `name` to another row than its own. Another spelling of
/// its own row launches the same adapter.
fn inherits_another_row(
    registry: &crate::acp::AgentRegistry,
    name: &str,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let row = |name: &str| registry.resolved(name).map(|row| &row.id);
    registry
        .inherited_base(name, &session.agent_detect_as)
        .is_some_and(|base| row(&base) != row(name))
}

/// The built-in tool behind adapter `name`: its own, or the one the registry row it launches
/// takes over under another id.
fn adapter_native_tool(
    registry: &crate::acp::AgentRegistry,
    name: &str,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static str> {
    use crate::agents::terminal_tool_for_acp_agent;
    terminal_tool_for_acp_agent(name).or_else(|| {
        // `agent_detect_as` proves nothing about what a custom agent runs.
        if inherits_another_row(registry, name, session) {
            return None;
        }
        let row = registry.launched_row(name, session)?;
        terminal_tool_for_acp_agent(row.paired_tool.as_deref()?)
    })
}

/// The native agent whose store a structured fork of `tool`/`agent_name` uses: the built-in
/// behind the adapter, the one a custom agent or the user's own wrapper declares it executes
/// as, or the one a takeover's own name took over. A plugin's own adapter borrows none.
pub fn structured_fork_native_agent(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    let own_cmd = session.agent_acp_cmd.contains_key(resolved);
    let execution_as = session
        .agent_execution_as
        .get(resolved)
        .filter(|_| own_cmd || registry.get(resolved).is_none());
    let native = if crate::agents::terminal_tool_for_acp_agent(resolved).is_some() {
        adapter_native_tool(registry, resolved, session)
    } else if let Some(base) = execution_as {
        crate::agents::terminal_tool_for_acp_agent(base)
    } else if own_cmd {
        None
    } else {
        adapter_native_tool(registry, resolved, session)
    };
    native.and_then(native_definition)
}

/// The bundled agent `name` stands for: a takeover's own id or alias names the tool it took
/// over, so fork checks judge that tool. Any other name stands for itself.
fn bundled_name<'a>(registry: &'a crate::acp::AgentRegistry, name: &'a str) -> &'a str {
    if builtin_acp_registry().get(name).is_some() {
        return name;
    }
    registry
        .resolved(name)
        .and_then(|row| row.paired_tool.as_deref())
        .filter(|tool| {
            builtin_acp_registry().get(tool).is_some() && registry.builtin_row(tool).is_none()
        })
        .unwrap_or(name)
}

/// The name whose config entries a spawn of this session reads: a tool redirected to another
/// name of its own row launches under that name.
fn spawn_name(
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    tool: &str,
    agent_name: Option<&str>,
) -> String {
    if let Some(name) = agent_name.filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    let row = |name: &str| registry.resolved(name).map(|row| &row.id);
    crate::acp::agent_registry::pick_own_acp_agent_name(registry, session, tool, None)
        .filter(|picked| row(picked) == row(tool))
        .unwrap_or_else(|| tool.to_string())
}

/// The structured fork capability of an agent with no built-in row, under the config its
/// session runs with. A plugin's row answers only while no `agent_acp_cmd` or
/// `agent_detect_as` entry replaces its adapter. The user's own `agent_acp_cmd` forks
/// when the wrapper declares the `agent_execution_as` and `agent_config_dir` contract for a
/// native agent whose adapter forks. `agent_detect_as` proves nothing about what the command
/// runs, so it does not qualify.
pub fn configured_structured_fork_capable(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let name = spawn_name(registry, session, tool, agent_name);
    let resolved = name.as_str();
    // A row that refuses to launch has nothing to fork with.
    if registry
        .launched_row(resolved, session)
        .is_some_and(|row| row.unavailable.is_some())
    {
        return false;
    }
    let row = |name: &str| registry.resolved(name);
    // A takeover adds no fork its built-in agent lacks unless it declares one.
    let native = bundled_name(registry, resolved);
    if builtin_acp_registry().get(native).is_some()
        && !builtin_forks(native)
        && !row(native).is_some_and(|row| row.structured_fork)
    {
        return false;
    }
    if !session.agent_acp_cmd.contains_key(resolved)
        && !inherits_another_row(registry, resolved, session)
    {
        return structured_fork_capable(registry, tool, Some(resolved));
    }
    session
        .agent_acp_cmd
        .get(resolved)
        .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(resolved, cmd).is_ok())
        && session
            .agent_config_dir
            .get(resolved)
            .is_some_and(|dir| crate::session::config::is_resolvable_agent_config_dir(dir))
        && session
            .agent_execution_as
            .get(resolved)
            .is_some_and(|base| native_structured_fork(base))
}

/// Whether a fork of `tool`/`agent_name`, launching as `name`, needs a store config can
/// name. The user's own command needs none unless `name` is a takeover's own; otherwise a
/// built-in name needs none.
fn needs_known_store(
    registry: &crate::acp::AgentRegistry,
    session: &crate::session::config::SessionConfig,
    tool: &str,
    agent_name: Option<&str>,
    name: &str,
) -> bool {
    if session.agent_acp_cmd.contains_key(name) {
        return bundled_name(registry, name) != name;
    }
    // A plugin's own agent reads no Claude store.
    let plugin_only = registry
        .resolved(name)
        .and_then(|row| row.paired_tool.as_deref())
        .is_some_and(|paired| builtin_acp_registry().get(paired).is_none());
    !builtin_forks(agent_name.filter(|s| !s.is_empty()).unwrap_or(tool)) && !plugin_only
}

/// The `tool`, `agent_name`, profile and project one side of a fork launches with.
pub type ForkLaunch<'a> = (&'a str, Option<&'a str>, &'a str, &'a std::path::Path);

/// Whether a structured fork of the `parent` launch may run as the `child` one. Both name
/// the same agent, but an omitted `agent_name` can launch another one than an explicit
/// name equal to the tool, so each side is judged by its own. Two spellings launch the same when they
/// run the same row and command over the same configured store. Across profiles only a
/// built-in, or a takeover launching its own row the same way in both, may go: a custom
/// agent launches what its profile declares. A takeover's own name, or any name that is no
/// built-in's and no own command, needs stores known from config when it uses Claude's: a
/// `before_session` hook picks one at launch, and a relative folder is read from a launch
/// directory not known here. A `sandboxed` source's own store is copied into the fork, so no
/// host folder or hook counts.
pub fn structured_fork_profile_compatible(
    parent: ForkLaunch,
    child: ForkLaunch,
    sandboxed: bool,
) -> bool {
    let (tool, agent_name, ..) = parent;
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    let same_profile = crate::session::config::effective_profile(parent.2)
        == crate::session::config::effective_profile(child.2);
    let registry = crate::acp::AgentRegistry::with_defaults();
    // A built-in row runs the same adapter wherever it is launched from.
    let builtin_row = registry.builtin_row(resolved).is_some();
    if builtin_row && builtin_forks(resolved) {
        return true;
    }
    let launch = |(tool, agent_name, profile, project_path): ForkLaunch| {
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            profile,
            project_path,
        );
        let name = spawn_name(&registry, &config.session, tool, agent_name);
        let launched = registry.launched_row(&name, &config.session);
        let row = launched.map(|row| row.id.clone());
        let command = config.session.agent_acp_cmd.get(&name).cloned();
        let (dir, unknown) = host_store(&registry, &config, tool, &name);
        let needs_store = needs_known_store(&registry, &config.session, tool, agent_name, &name);
        let store = (
            dir.map(|dir| {
                crate::session::path_identity::canonicalize_or_raw(project_path.join(dir))
            }),
            config.session.inherit_host_environment,
        );
        ((row, command), store, unknown, needs_store)
    };
    let (from, to) = (launch(parent), launch(child));
    let same_launch = from.0 == to.0 && (sandboxed || from.1 == to.1);
    let comparable = sandboxed || !from.3 || !(from.2 || to.2);
    if same_profile {
        return same_launch && comparable;
    }
    let row = registry.resolved(resolved).map(|row| row.id.clone());
    builtin_forks(bundled_name(&registry, resolved))
        && (builtin_row || (same_launch && to.0 .0 == row && comparable))
}

const STORE_UNKNOWN_FORK: &str = "AoE can't fork this session, because a before_session hook or a relative settings folder may change its Claude folder when the agent starts. Start a new session instead.";

/// The folder that stands for the store of a launch of `tool` under `name`, and whether it
/// is unknown until the agent starts. A Claude adapter's is the folder the launch reads,
/// else the one under its `HOME`; another adapter's is the `HOME` that `config` sets.
fn host_store(
    registry: &crate::acp::AgentRegistry,
    config: &crate::session::Config,
    tool: &str,
    name: &str,
) -> (Option<std::path::PathBuf>, bool) {
    // The user's own command under a takeover's name declares no agent: it stands in for
    // the one it took over.
    let claude = structured_fork_native_agent(registry, tool, Some(name), &config.session)
        .map_or_else(|| bundled_name(registry, name), |agent| agent.name)
        == "claude";
    let mut env = crate::session::environment::resolve_host_environment_pairs(&config.environment);
    crate::acp::supervisor::apply_declared_config_dir(&mut env, config, tool, name, name);
    let set = |key: &str| {
        env.iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    if !claude {
        // What it inherits underneath follows the row and `inherit_host_environment`, both
        // compared too.
        return (set("HOME").map(std::path::PathBuf::from), false);
    }
    // What the launch reads for `key`: config, else the Daemon's where it is passed on, else
    // the adapter's default.
    let spec = registry
        .launched_row(name, &config.session)
        .map(|row| &row.spec);
    let launched = |key: &str| {
        set(key)
            .or_else(|| {
                let passed_on = crate::session::environment::HOST_BASE_ENV_KEYS.contains(&key)
                    || spec
                        .and_then(|spec| spec.env_allowlist.as_ref())
                        .is_some_and(|keys| keys.iter().any(|allowed| allowed == key))
                    || crate::session::environment::inherited_host_env_for(config)
                        .iter()
                        .any(|(name, _)| name == key);
                passed_on.then(|| std::env::var(key).ok()).flatten()
            })
            .or_else(|| spec?.plugin_env.as_ref()?.defaults.get(key).cloned())
            .filter(|value| !value.is_empty())
    };
    // `HOME` names the folder only when no `CLAUDE_CONFIG_DIR` does.
    let dir = launched("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let store = crate::session::capture::store::declared_store("claude")?;
            Some(std::path::Path::new(&launched("HOME")?).join(&store.default_dir))
        });
    let unknown = !config.host_hooks.before_session.is_empty()
        || dir.as_deref().is_some_and(std::path::Path::is_relative);
    (dir, unknown)
}

/// Why no destination admits a fork of this source: a host session that needs a store
/// config can't name. The create guard refuses it everywhere, so Clients don't offer it.
pub fn structured_fork_source_refusal(
    registry: &crate::acp::AgentRegistry,
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
    sandboxed: bool,
) -> Option<&'static str> {
    source_refusal(registry, tool, agent_name, sandboxed, || {
        crate::session::config::repo_config::resolve_config_with_repo_or_warn(profile, project_path)
    })
}

/// [`structured_fork_source_refusal`] from the source's resolved config, asked for only
/// where the refusal can apply.
fn source_refusal<C: std::borrow::Borrow<crate::session::Config>>(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
    sandboxed: bool,
    config: impl FnOnce() -> C,
) -> Option<&'static str> {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    if sandboxed || registry.builtin_row(resolved).is_some() {
        return None;
    }
    let config = config();
    let config = config.borrow();
    let name = spawn_name(registry, &config.session, tool, agent_name);
    (needs_known_store(registry, &config.session, tool, agent_name, &name)
        && host_store(registry, config, tool, &name).1)
        .then_some(STORE_UNKNOWN_FORK)
}

/// [`configured_structured_fork_capable`], except that config cannot replace a built-in row.
pub(crate) fn row_structured_fork_capable(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    if registry.builtin_row(resolved).is_some() {
        structured_fork_capable(registry, tool, agent_name)
    } else {
        configured_structured_fork_capable(registry, tool, agent_name, session)
    }
}

/// Whether Fork is offered on the Structured `instance`, on the terms the create guard sets.
/// `config` is the one resolved for its profile and repository; nothing is read here.
pub fn offers_structured_fork(
    registry: &crate::acp::AgentRegistry,
    instance: &crate::session::Instance,
    config: &crate::session::Config,
) -> bool {
    let (tool, agent_name) = (instance.tool.as_str(), instance.agent_name.as_deref());
    let session = &config.session;
    instance.is_structured()
        && row_structured_fork_capable(registry, tool, agent_name, session)
        && (!instance.is_sandboxed()
            || sandbox_fork_refusal_for(registry, tool, agent_name, session).is_none())
        && source_refusal(registry, tool, agent_name, instance.is_sandboxed(), || {
            config
        })
        .is_none()
}

/// Whether the agent can run a structured fork for `profile` and the project at
/// `project_path`, reading config only when the launch can follow it. It merges the
/// registry, so ask once per action, not per row or render.
pub fn structured_fork_capable_in(
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
) -> bool {
    let registry = crate::acp::AgentRegistry::with_defaults();
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    if registry.builtin_row(resolved).is_some() {
        return structured_fork_capable(&registry, tool, agent_name);
    }
    configured_structured_fork_capable(
        &registry,
        tool,
        agent_name,
        &crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            profile,
            project_path,
        )
        .session,
    )
}

/// What to tell the user when the refusal is their own command standing in for a built-in
/// agent that forks. `None` for every other refusal.
pub fn own_command_fork_hint(
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
) -> Option<String> {
    let session = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        profile,
        project_path,
    )
    .session;
    let registry = crate::acp::AgentRegistry::with_defaults();
    let name = spawn_name(&registry, &session, tool, agent_name);
    let resolved = name.as_str();
    let cmd = session
        .agent_acp_cmd
        .get(resolved)
        .filter(|_| builtin_forks(bundled_name(&registry, resolved)))?;
    Some(
        if crate::acp::AgentSpec::from_acp_cmd(resolved, cmd).is_err() {
            format!(
            "Your Structured view command for {resolved} is empty or has an unclosed quote. In Settings, under Agents, fix Use in Structured view, then try again."
        )
        } else {
            format!(
            "This session runs your own Structured view command for {resolved}, so AoE can't tell whether it can fork. In Settings, under Agents, set Run as to claude and Settings folder to the folder that command uses, then try again."
        )
        },
    )
}

/// Whether a fork can launch in a sandbox: each sandbox has its own store, so only Prime's
/// conversation and one whose file the agent names are handed off into it.
fn forks_into_sandbox(def: &AgentDef<'_>) -> bool {
    def.session_support
        .and_then(|support| support.capture)
        .is_some_and(|capture| capture.backend == crate::agents::SessionCaptureBackend::PrimeAgent)
        || transcript_layout(def.name).is_some()
}

/// What `source` records for the conversation it would fork, when its agent names that
/// conversation's file, so it can be copied into a sandboxed fork.
pub fn named_conversation_execution(
    source: &crate::session::Instance,
) -> Option<&crate::session::ExecutionBinding> {
    let execution = source
        .fork_parent_ref()
        .ok()
        .flatten()?
        .binding()?
        .execution
        .as_ref()?;
    transcript_layout(&execution.agent)
        .is_some()
        .then_some(execution)
}

/// Whether a child of `source` can fork a conversation `agent` recorded, judged on the
/// definition the launch picks: the declaration that answers for `source`, unless its
/// conversation keeps the bundled agent's route, else the native definition of `agent`.
fn check_fork(
    source: &crate::session::Instance,
    binding: Option<&crate::session::ConversationBinding>,
    agent: &str,
) -> Result<(), ForkDenied> {
    use crate::agents::SessionCaptureBackend::Omp;
    let check = |def: &AgentDef<'_>| {
        let agent = agent.to_owned();
        if !forks(def) {
            Err(ForkDenied::AgentCannotFork { agent })
        } else if source.is_sandboxed() && def.fork_host_only {
            Err(ForkDenied::SandboxedParent { agent })
        } else if !def.can_fork_in(source.is_sandboxed() && forks_into_sandbox(def)) {
            let sandbox_would_fork = !source.is_sandboxed()
                && forks_into_sandbox(def)
                && !def.fork_host_only
                && def.can_fork_in(true);
            Err(if sandbox_would_fork {
                ForkDenied::ForksOnlyInSandbox { agent }
            } else {
                ForkDenied::ChildNotCapturable { agent }
            })
        } else {
            Ok(())
        }
    };
    let retained = source.retains_bundled_execution(binding);
    source
        .declared_agent()
        .filter(|_| source.tool == agent)
        .and_then(|declared| {
            declared.with_definition(|def| {
                let capture = def.session_support.and_then(|support| support.capture);
                let records_a_store = def.native_store.is_some()
                    || capture.is_some_and(|capture| capture.backend == Omp);
                (records_a_store || !retained).then(|| check(def))
            })
        })
        .flatten()
        .or_else(|| native_definition(agent).map(check))
        .unwrap_or_else(|| {
            Err(ForkDenied::AgentCannotFork {
                agent: agent.to_owned(),
            })
        })
}

/// Whether an agent supports terminal forking. An agent that declares two generations is
/// forkable when either arm is, since the installed binary sits on one side or the other and
/// refusing on the strength of the arm that does not apply would hide a capability the user has.
fn forks(def: &AgentDef<'_>) -> bool {
    match def.fork_strategy {
        ForkStrategy::EitherGeneration { legacy, current } => {
            !matches!(legacy, ForkStrategy::Unsupported)
                || !matches!(current, ForkStrategy::Unsupported)
        }
        strategy => !matches!(strategy, ForkStrategy::Unsupported),
    }
}

/// Whether the terminal session `source` can fork the conversation it records.
pub fn terminal_session_can_fork(source: &crate::session::Instance) -> bool {
    source
        .fork_parent_ref()
        .ok()
        .flatten()
        .is_some_and(|parent| {
            parent
                .agent()
                .is_some_and(|agent| check_fork(source, parent.binding(), agent).is_ok())
        })
}

/// The child of an unattributed parent would launch another agent than the parent's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Nothing to fork: the new session would launch agent '{launched}', but the parent session \
     runs agent '{parent}', and a fork can only carry a conversation from the agent that recorded \
     it."
)]
pub struct ForkAgentMismatch {
    pub parent: String,
    pub launched: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Nothing to fork: the new session would run in a sandbox, and AoE can't copy a conversation \
     from agent '{agent}' into one yet."
)]
pub struct ForkIntoSandboxUnsupported {
    pub agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Nothing to fork: the new session would run in a sandbox, but the source session runs on \
     the host, and AoE can't copy its conversation into a sandbox. Turn the sandbox off and fork \
     again."
)]
pub struct ForkHostSourceIntoSandbox;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Nothing to fork: the new session would run in a sandbox, but AoE has no record of where the \
     source session keeps its {agent} conversation, so it can't copy it. Start the source session, \
     send it a message, then fork again."
)]
pub struct ForkUnrecordedSourceIntoSandbox {
    pub agent: String,
}

/// Hold a fork child to the parent's identity when the parent is an
/// unattributed id, which the launch cannot identity-check. `launched` is the
/// agent the child's own command and profile actually resolve to, not the
/// tool label it was asked for: a declared wrapper or a direct native command
/// names another agent, and only the resolution proves which. `Ok` for a
/// qualified parent, whose identity the launch already checks.
pub fn ensure_child_matches_parent_agent(
    parent_agent: Option<&str>,
    launched: &str,
) -> Result<(), ForkAgentMismatch> {
    let Some(parent_agent) = parent_agent else {
        return Ok(());
    };
    if parent_agent == launched {
        return Ok(());
    }
    Err(ForkAgentMismatch {
        parent: parent_agent.to_owned(),
        launched: launched.to_owned(),
    })
}

/// Apply a terminal fork seed to the freshly built child row, for every entry
/// point that builds one. `profile` is the one the child is built for: the
/// carry resolves the child's store under it.
pub(crate) fn apply_terminal_fork_seed(
    instance: &mut crate::session::Instance,
    session: &crate::session::config::SessionConfig,
    profile: &str,
    parent: crate::session::ConversationBinding,
    child_session_id: String,
    unattributed_parent_agent: Option<&str>,
    source_image: Option<&str>,
) -> anyhow::Result<()> {
    if instance.is_sandboxed() {
        let recorded = parent
            .execution
            .as_ref()
            .map(|execution| execution.agent.as_str());
        let agent = unattributed_parent_agent
            .or(recorded)
            .unwrap_or("unknown")
            .to_owned();
        if source_image.is_none() && transcript_layout(&agent).is_some() {
            return Err(ForkHostSourceIntoSandbox.into());
        }
        if recorded
            .and_then(native_definition)
            .filter(|def| forks_into_sandbox(def))
            .is_none()
        {
            if recorded.is_none() && transcript_layout(&agent).is_some() {
                return Err(ForkUnrecordedSourceIntoSandbox { agent }.into());
            }
            return Err(ForkIntoSandboxUnsupported { agent }.into());
        }
    }
    // Only an unattributed parent needs this: the launch identity-checks a
    // qualified one itself. The parent's capability came from its own row's
    // agent, so the child must actually launch that same agent.
    if let Some(parent_agent) = unattributed_parent_agent {
        let launched = crate::session::Instance::execution_agent_for(
            &instance.tool,
            &instance.get_tool_command(),
            session,
        )?;
        ensure_child_matches_parent_agent(Some(parent_agent), launched.name)?;
    }
    instance.agent_session_id = Some(child_session_id);
    instance.resume_intent = crate::session::ResumeIntent::Fork {
        from: parent.session_id.clone(),
    };
    instance.resume_binding = Some(parent);
    instance.source_profile = profile.to_string();
    // A sandboxed source is copied later: by provisioning for a host child, by its launch otherwise.
    if source_image.is_some() {
        return Ok(());
    }
    crate::session::conversation_carry::carry_fork_parent(instance)
}

/// Decide whether the terminal session `source` can be forked, and produce its one-shot seed.
pub fn terminal_fork_seed(
    parent: Option<ForkParentRef<'_>>,
    child_session_id: String,
    source: &crate::session::Instance,
) -> Result<ForkSeed, ForkDenied> {
    // One refusal for every id nothing qualifies: only a binding can prove the
    // id was reserved and never published, and a row with no binding proves
    // nothing at all.
    let unqualified = |binding: Option<&crate::session::ConversationBinding>, recorded: &str| {
        ForkDenied::UnqualifiedParent {
            preallocated: binding.is_some_and(|binding| {
                matches!(binding.provenance, ConversationProvenance::Preallocated)
            }),
            recorded: recorded.to_string(),
        }
    };
    // A qualified binding is the whole gate, and so is a binding a migration
    // left unattributed, which the resume path also accepts.
    let (parent, agent, unattributed_parent_agent) = match parent {
        Some(ForkParentRef::Bound(parent)) if parent.is_known() => (
            parent,
            parent
                .execution
                .as_ref()
                .map(|execution| execution.agent.as_str()),
            None,
        ),
        Some(ForkParentRef::Unattributed { binding, agent }) => {
            (binding, Some(agent), Some(agent.to_owned()))
        }
        Some(ForkParentRef::Bound(parent)) => {
            return Err(unqualified(Some(parent), &parent.session_id));
        }
        Some(ForkParentRef::Recorded(recorded)) => return Err(unqualified(None, recorded)),
        Some(ForkParentRef::Unlaunched) => return Err(ForkDenied::UnlaunchedFork),
        None => return Err(ForkDenied::NoParentSession),
    };
    // A known binding always records an execution, so both admitted arms name
    // an agent; one that does not proves nothing and stays refused.
    let Some(agent) = agent else {
        return Err(unqualified(Some(parent), &parent.session_id));
    };
    // An absence report leaves the binding known. An id pinned since is the user's assertion.
    if !matches!(source.resume_intent, crate::session::ResumeIntent::Use(_))
        && source
            .launch_reported_unwritten(&parent.session_id)
            .is_some()
    {
        return Err(ForkDenied::UnqualifiedParent {
            preallocated: true,
            recorded: parent.session_id.clone(),
        });
    }
    check_fork(source, Some(parent), agent)?;
    Ok(ForkSeed::Terminal {
        parent: Box::new(parent.clone()),
        child_session_id,
        unattributed_parent_agent,
        source_image: source
            .sandbox_info
            .as_ref()
            .filter(|sandbox| sandbox.enabled)
            .map(|sandbox| sandbox.image.clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ConversationBinding, ExecutionBinding};

    fn bound(provenance: ConversationProvenance) -> ConversationBinding {
        ConversationBinding {
            session_id: "parent-uuid".into(),
            execution: Some(ExecutionBinding {
                agent: "claude".into(),
                stores: vec!["/store".into()],
                configuration: Vec::new(),
                cwd: "/work".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance,
            transcript_path: None,
        }
    }

    fn source(tool: &str, sandboxed: bool) -> crate::session::Instance {
        let mut source = crate::session::Instance::new("source", "/work");
        source.tool = tool.into();
        source.sandbox_info = sandboxed.then(|| {
            serde_json::from_value(
                serde_json::json!({"enabled": true, "image": "i", "container_name": "c"}),
            )
            .unwrap()
        });
        source
    }

    /// A recorded id is refused as unqualified whatever the evidence behind it,
    /// and only a preallocated one is told to send a message, while a fork whose
    /// launch has not happened is refused as itself.
    #[test]
    fn fork_reports_a_recorded_but_unqualified_parent_separately() {
        for (provenance, preallocated) in [
            (ConversationProvenance::Preallocated, true),
            (ConversationProvenance::Unknown, false),
        ] {
            let parent = bound(provenance.clone());
            assert_eq!(
                terminal_fork_seed(
                    Some(ForkParentRef::Bound(&parent)),
                    "child-uuid".into(),
                    &source("claude", false)
                ),
                Err(ForkDenied::UnqualifiedParent {
                    preallocated,
                    recorded: "parent-uuid".into(),
                }),
                "{provenance:?}"
            );
        }
        // A binding nothing qualified and no binding at all are one refusal:
        // neither proves a qualified conversation was ever published for the id.
        assert_eq!(
            terminal_fork_seed(
                Some(ForkParentRef::Recorded("legacy-uuid")),
                "child-uuid".into(),
                &source("claude", false)
            ),
            Err(ForkDenied::UnqualifiedParent {
                preallocated: false,
                recorded: "legacy-uuid".into(),
            })
        );
        assert_eq!(
            terminal_fork_seed(
                Some(ForkParentRef::Unlaunched),
                "child-uuid".into(),
                &source("claude", false)
            ),
            Err(ForkDenied::UnlaunchedFork)
        );
        assert_eq!(
            terminal_fork_seed(None, "child-uuid".into(), &source("claude", false)),
            Err(ForkDenied::NoParentSession)
        );
    }

    #[test]
    fn fork_requires_a_qualified_parent_and_matching_native_capability() {
        let mut parent = bound(ConversationProvenance::Observed);
        assert!(matches!(
            terminal_fork_seed(
                Some(ForkParentRef::Bound(&parent)),
                "child-uuid".into(),
                &source("claude", false)
            ),
            Ok(ForkSeed::Terminal { .. })
        ));
        parent.execution.as_mut().unwrap().agent = "gemini".into();
        assert_eq!(
            terminal_fork_seed(
                Some(ForkParentRef::Bound(&parent)),
                "child-uuid".into(),
                &source("claude", false)
            ),
            Err(ForkDenied::AgentCannotFork {
                agent: "gemini".into()
            })
        );
    }

    #[test]
    fn a_store_that_names_no_conversation_file_refuses_a_sandboxed_fork() {
        let mut session = crate::session::config::SessionConfig::default();
        session
            .agent_execution_as
            .insert("from-plugin".into(), "claude".into());
        let registry = crate::acp::AgentRegistry::with_defaults();
        assert!(sandbox_fork_refusal_for(&registry, "from-plugin", None, &session).is_some());
        let silent = serde_json::json!({"config_dir_env": "X_HOME", "default_dir": ".x"});
        let silent: AgentStoreDeclaration = serde_json::from_value(silent).unwrap();
        let claude = crate::session::capture::store::declared_store("claude");
        for (store, refused) in [(claude, false), (Some(&silent), true)] {
            let reason = sandbox_fork_refusal(store);
            assert_eq!(reason.is_some(), refused, "{store:?}: {reason:?}");
            assert!(reason.is_none_or(|reason| reason.contains("conversation")));
        }
    }

    #[test]
    fn a_sandboxed_fork_needs_the_bundled_adapter_or_the_users_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("proxy"), "").unwrap();
        let registry = |tool: &str, extra: &str| {
            let namespace = if tool == "claude" { "aoe" } else { "acme" };
            let manifest = format!(
                "id = \"{namespace}.{tool}\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 capabilities = [\"acp.agent.provide\"]\n[[agent_integrations]]\ntool = \"{tool}\"\n\
                 [agent_integrations.acp]\nid = \"{tool}\"\ndisplay_name = \"P\"\n\
                 failure_policy = \"refuse\"\nstructured_fork = true\n{extra}\
                 [agent_integrations.acp.proxy]\ncommand = \"proxy\"\n\
                 protocol_version = 2\nprimitive_schema_version = 4\n"
            );
            let plugin = crate::plugin::LoadedPlugin {
                manifest: toml::from_str(&manifest).unwrap(),
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: Some(dir.path().into()),
                manifest_hash: String::new(),
                granted: true,
            };
            crate::acp::AgentRegistry::with_snapshot(
                &crate::plugin::PluginRegistry::from_test_plugins(vec![plugin]),
            )
        };
        let adapter = "[agent_integrations.acp.adapter]\nupstream_package = \"other-acp\"\n\
            upstream_pin = \"1.0.0\"\npackage_dir = \"adapter\"\n";
        let plain = Default::default();
        let mut wrapped = crate::session::config::SessionConfig::default();
        let mut lent = crate::session::config::SessionConfig::default();
        for name in ["claude", "zzzeta"] {
            wrapped.agent_acp_cmd.insert(name.into(), "wrapper".into());
        }
        for session in [&mut wrapped, &mut lent] {
            for name in ["claude", "zzzeta"] {
                session
                    .agent_execution_as
                    .insert(name.into(), "claude".into());
                session
                    .agent_config_dir
                    .insert(name.into(), "~/.claude-zeta".into());
            }
        }
        let zeta = registry("zzzeta", "");
        for (session, native) in [(&lent, None), (&wrapped, Some("claude"))] {
            let agent = structured_fork_native_agent(&zeta, "zzzeta", None, session);
            assert_eq!(agent.map(|agent| agent.name), native);
        }
        for (tool, extra, session, forks) in [
            ("claude", "", &plain, true),
            ("claude", "adapter_args = [\"--x\"]\n", &plain, false),
            ("claude", adapter, &plain, false),
            ("claude", adapter, &wrapped, true),
            ("zzzeta", "", &plain, false),
            ("zzzeta", "", &lent, false),
            ("zzzeta", "", &wrapped, true),
        ] {
            let reason = sandbox_fork_refusal_for(&registry(tool, extra), tool, None, session);
            assert_eq!(reason.is_none(), forks, "{tool} {extra}: {reason:?}");
        }
        // An id that differs from its tool: the sandbox is mounted for the tool.
        let rename = |registry: crate::acp::AgentRegistry, from: &str, to: &str| {
            let agents = registry.agents.into_values().map(|mut row| {
                if row.id == from {
                    row.id = to.into();
                }
                (row.id.clone(), row)
            });
            crate::acp::AgentRegistry {
                agents: agents.collect(),
            }
        };
        for (tool, extra, forks) in [
            ("claude", "", true),
            ("claude", adapter, false),
            ("codex", "", false),
        ] {
            let aliased = rename(registry("claude", extra), "claude", "claude-acp");
            let reason = sandbox_fork_refusal_for(&aliased, tool, Some("claude-acp"), &plain);
            assert_eq!(reason.is_none(), forks, "{tool} {extra}: {reason:?}");
        }
        // A takeover's alias that inherits a base is judged by the row that base launches.
        let takeover = registry("claude", "aliases = [\"claude-work\"]\n");
        for (base, forks) in [("claude", true), ("codex", false)] {
            let mut inherited = crate::session::config::SessionConfig::default();
            inherited
                .agent_detect_as
                .insert("claude-work".into(), base.into());
            for (tool, agent_name) in [("claude", Some("claude-work")), ("claude-work", None)] {
                let reason = sandbox_fork_refusal_for(&takeover, tool, agent_name, &inherited);
                assert_eq!(reason.is_none(), forks, "{tool} as {base}: {reason:?}");
            }
        }
        let renamed = rename(registry("zzzeta", ""), "zzzeta", "zeta-acp");
        let mut by_id = crate::session::config::SessionConfig::default();
        by_id
            .agent_acp_cmd
            .insert("zeta-acp".into(), "wrapper".into());
        by_id
            .agent_execution_as
            .insert("zeta-acp".into(), "claude".into());
        for (tool, reason) in [
            ("zzzeta", UNMOUNTED_SANDBOXED_FORK),
            ("codex", SWITCHED_AGENT_SANDBOXED_FORK),
        ] {
            let got = sandbox_fork_refusal_for(&renamed, tool, Some("zeta-acp"), &by_id);
            assert_eq!(got, Some(reason), "{tool}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn structured_fork_capable_in_reads_the_custom_agent_from_config() {
        let _home = crate::session::test_support::isolate_app_dir();
        let path = std::path::Path::new("/nonexistent");
        assert!(structured_fork_capable_in("default", path, "claude", None));
        assert!(!structured_fork_capable_in("default", path, "pi", None));
        assert!(!structured_fork_capable_in(
            "default",
            path,
            "claude-acct",
            None
        ));
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            session
                .agent_acp_cmd
                .insert("claude-acct".into(), "/state/wrappers/acct-acp.sh".into());
            session
                .agent_execution_as
                .insert("claude-acct".into(), "claude".into());
            session
                .agent_config_dir
                .insert("claude-acct".into(), "~/.claude-acct".into());
        })
        .unwrap();
        assert!(structured_fork_capable_in(
            "default",
            path,
            "claude-acct",
            None
        ));
    }

    #[test]
    #[serial_test::serial]
    fn a_plugin_agent_does_not_hide_the_fork_of_a_same_named_custom_agent() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        // Installed before the first predicate call, so a cached plugin row would show.
        crate::session::test_support::install_acp_agent_plugin("aoe.zzacct", "zzacct");
        assert!(crate::acp::AgentRegistry::with_defaults()
            .get("zzacct")
            .is_some());
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            session
                .agent_acp_cmd
                .insert("zzacct".into(), "/state/wrappers/acct-acp.sh".into());
            session
                .agent_execution_as
                .insert("zzacct".into(), "claude".into());
            session
                .agent_config_dir
                .insert("zzacct".into(), "~/.claude-acct".into());
        })
        .unwrap();
        let path = std::path::Path::new("/nonexistent");
        assert!(structured_fork_capable_in("default", path, "zzacct", None));
    }

    #[test]
    #[serial_test::serial]
    fn the_claude_folder_gate_follows_the_launch_and_its_adapter() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let path = std::path::Path::new("/nonexistent");
        let in_place = |tool: &str, name: &str| {
            let side = (tool, Some(name), "default", path);
            structured_fork_profile_compatible(side, side, false)
        };
        // Takes `tool` over under the alias `taken`, with `extra` in its ACP table.
        let take_over = |tool: &str, extra: &str| {
            crate::session::test_support::install_acp_agent_plugin("aoe.takeover", tool);
            let manifest = crate::plugin::plugins_dir()
                .unwrap()
                .join("aoe.takeover/aoe-plugin.toml");
            let declared = std::fs::read_to_string(manifest)
                .unwrap()
                .replace("api_version = 37", "api_version = 75")
                .replace(
                    "display_name",
                    "aliases = [\"taken\"]\nstructured_fork = true\ndisplay_name",
                );
            crate::session::test_support::install_agent_plugin(
                "aoe.takeover",
                &format!("{declared}{extra}"),
            );
        };

        take_over(
            "claude",
            "[agent_integrations.acp.env.defaults]\nCLAUDE_CONFIG_DIR = \"accounts\"\n",
        );
        assert!(!in_place("claude", "taken"));
        // The profile's folder is what the launch reads, so the default is shadowed.
        crate::session::config::update_config(|config| {
            config.environment = vec!["CLAUDE_CONFIG_DIR=/accounts/a".into()];
        })
        .unwrap();
        assert!(in_place("claude", "taken"));

        // The configured folder is the store, whatever each profile's `HOME`. Without
        // one, each `HOME` names its own.
        take_over("claude", "");
        crate::session::config::update_config(|config| config.environment.clear()).unwrap();
        for (root, forks) in [("\"CLAUDE_CONFIG_DIR=/accounts/a\", ", true), ("", false)] {
            for profile in ["a", "b"] {
                let toml = format!("environment = [{root}\"HOME=/home/{profile}\"]\n");
                crate::session::config::profile_config::save_profile_config(
                    profile,
                    &toml::from_str(&toml).unwrap(),
                )
                .unwrap();
            }
            let side = |profile| ("claude", Some("taken"), profile, path);
            let across = structured_fork_profile_compatible(side("a"), side("b"), false);
            assert_eq!(across, forks, "{root}");
        }

        // Another agent's adapter reads no Claude folder, so a hook hides none from it.
        take_over("omp", "");
        crate::session::config::update_config(|config| {
            config.environment = vec!["CLAUDE_CONFIG_DIR=accounts".into()];
            config.host_hooks.before_session = vec!["true".into()];
        })
        .unwrap();
        assert!(structured_fork_capable_in(
            "default",
            path,
            "omp",
            Some("taken")
        ));
        assert!(in_place("omp", "taken"));
    }

    #[test]
    #[serial_test::serial]
    fn a_takeover_offers_no_fork_for_the_users_undeclared_command() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::test_support::install_acp_agent_plugin("aoe.takeover", "claude");
        let path = std::path::Path::new("/nonexistent");
        let forks = || structured_fork_capable_in("default", path, "claude", None);
        let forks_elsewhere = || {
            structured_fork_profile_compatible(
                ("claude", None, "default", path),
                ("claude", None, "other", path),
                false,
            )
        };
        assert!(forks() && forks_elsewhere());
        // Reached through its own alias, the takeover still launches the same adapter.
        let manifest = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.takeover/aoe-plugin.toml");
        let aliased = std::fs::read_to_string(manifest)
            .unwrap()
            .replace("display_name", "aliases = [\"claude-alias\"]\ndisplay_name");
        crate::session::test_support::install_agent_plugin("aoe.takeover", &aliased);
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_detect_as
                .insert("claude".into(), "claude-alias".into());
        })
        .unwrap();
        assert!(crate::acp::AgentRegistry::with_defaults()
            .builtin_row("claude")
            .is_none());
        assert!(forks() && forks_elsewhere());
        // A session that stored the alias itself is the same takeover.
        let alias = Some("claude-alias");
        assert!(structured_fork_capable_in("default", path, "claude", alias));
        assert_eq!(
            sandbox_fork_refusal_in("default", path, "claude", alias),
            None
        );
        assert!(structured_fork_profile_compatible(
            ("claude", alias, "default", path),
            ("claude", alias, "other", path),
            false
        ));
        // A fail-closed takeover whose proxy is gone refuses every launch, so no Fork.
        let proxy = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.takeover/bin/proxy");
        std::fs::remove_file(&proxy).unwrap();
        let mut row = crate::session::Instance::new("t", "/nonexistent");
        row.tool = "claude".into();
        row.agent_name = alias.map(str::to_string);
        row.runtime = crate::session::View::Structured;
        assert!(!offers_structured_fork(
            &crate::acp::AgentRegistry::with_defaults(),
            &row,
            &Default::default(),
        ));
        assert!(!structured_fork_capable_in(
            "default", path, "claude", alias
        ));
        assert!(!forks());
        std::fs::write(&proxy, "").unwrap();

        // Only the destination's repository names the alias: the same adapter and store.
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".agent-of-empires")).unwrap();
        std::fs::write(
            repo.path().join(".agent-of-empires/config.toml"),
            "[session.agent_detect_as]\nclaude = \"claude-alias\"\n",
        )
        .unwrap();
        crate::session::config::update_config(|config| {
            config.session.agent_detect_as.clear();
        })
        .unwrap();
        let into_repo = |profile| {
            structured_fork_profile_compatible(
                ("claude", None, "default", path),
                ("claude", None, profile, repo.path()),
                false,
            )
        };
        assert!(into_repo("default") && into_repo("other"));
        // A settings folder only one spelling reads is another store.
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_config_dir
                .insert("claude".into(), "/accounts/a".into());
        })
        .unwrap();
        assert!(!into_repo("default") && !into_repo("other"));
        // Two spellings of one folder are one store.
        let accounts = tempfile::tempdir().unwrap();
        let (real, link) = (accounts.path().join("real"), accounts.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            session
                .agent_execution_as
                .insert("claude-alias".into(), "claude".into());
            for (name, dir) in [("claude", &real), ("claude-alias", &link)] {
                let dir = dir.to_string_lossy().into_owned();
                session.agent_config_dir.insert(name.into(), dir);
            }
        })
        .unwrap();
        assert!(into_repo("default"));
        // So is a folder the alias itself declares differently in the other profile.
        crate::session::config::update_config(|config| {
            config.session.agent_config_dir.clear();
        })
        .unwrap();
        for other in [
            "[session.agent_config_dir]\nclaude-alias = \"/accounts/b\"\n",
            "environment = [\"CLAUDE_CONFIG_DIR=/accounts/b\"]\n",
            // A hook may mint the folder, so nothing shows the two stores match.
            "[host_hooks]\nbefore_session = [\"true\"]\n",
        ] {
            crate::session::config::profile_config::save_profile_config(
                "other",
                &toml::from_str(other).unwrap(),
            )
            .unwrap();
            assert!(
                !structured_fork_profile_compatible(
                    ("claude", alias, "default", path),
                    ("claude", alias, "other", path),
                    false
                ),
                "{other}"
            );
        }
        // The built-in name keeps its route with the hook in place.
        assert!(forks_elsewhere());
        // Even in one profile and project, the alias needs a store config can name.
        for unknown in [
            "environment = [\"CLAUDE_CONFIG_DIR=accounts\"]\n",
            "[host_hooks]\nbefore_session = [\"true\"]\n",
        ] {
            crate::session::config::profile_config::save_profile_config(
                "other",
                &toml::from_str(unknown).unwrap(),
            )
            .unwrap();
            let in_place = |agent_name| {
                structured_fork_profile_compatible(
                    ("claude", agent_name, "other", path),
                    ("claude", agent_name, "other", path),
                    false,
                )
            };
            assert!(!in_place(alias) && in_place(None), "{unknown}");
            // Clients offer what the guard admits in place.
            let offered = |agent_name: Option<&str>, sandboxed: bool| {
                let mut row = crate::session::Instance::new("t", "/nonexistent");
                row.tool = "claude".into();
                row.agent_name = agent_name.map(str::to_string);
                row.source_profile = "other".into();
                row.runtime = crate::session::View::Structured;
                if sandboxed {
                    row.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
                }
                offers_structured_fork(
                    &crate::acp::AgentRegistry::with_defaults(),
                    &row,
                    &crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                        "other", path,
                    ),
                )
            };
            assert!(!offered(alias, false), "{unknown}");
            assert!(offered(None, false) && offered(alias, true), "{unknown}");
            // A sandbox copies the source's own store, so neither one matters there.
            assert!(
                structured_fork_profile_compatible(
                    ("claude", alias, "other", path),
                    ("claude", alias, "other", path),
                    true
                ),
                "{unknown}"
            );
        }
        // The hook is still set. Clients pass the resolved session config, as here.
        let offered_as = |tool: &str, agent_name: Option<&str>| {
            let mut row = crate::session::Instance::new("t", "/nonexistent");
            row.tool = tool.into();
            row.agent_name = agent_name.map(str::to_string);
            row.source_profile = "other".into();
            row.runtime = crate::session::View::Structured;
            let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                "other", path,
            );
            offers_structured_fork(&crate::acp::AgentRegistry::with_defaults(), &row, &config)
        };
        let admitted = || {
            let here = ("other", path);
            structured_fork_profile_compatible(
                ("claude", alias, here.0, here.1),
                ("claude", alias, here.0, here.1),
                false,
            )
        };
        // The alias's own command may still find another store under the hook.
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            session
                .agent_acp_cmd
                .insert("claude-alias".into(), "my-claude --acp".into());
            session
                .agent_config_dir
                .insert("claude-alias".into(), "/accounts/a".into());
        })
        .unwrap();
        assert!(!admitted() && !offered_as("claude", alias));
        // So it does when the built-in name is redirected to it.
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            session
                .agent_detect_as
                .insert("claude".into(), "claude-alias".into());
        })
        .unwrap();
        let here = ("other", path);
        assert!(!structured_fork_profile_compatible(
            ("claude", None, here.0, here.1),
            ("claude", None, here.0, here.1),
            false
        ));
        assert!(!offered_as("claude", None));
        // A command the launch ignores does not stand in for the name it picks.
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            session
                .agent_acp_cmd
                .insert("claude-alias".into(), "'my-claude".into());
            session
                .agent_detect_as
                .insert("claude-alias".into(), "claude".into());
        })
        .unwrap();
        assert!(!offered_as("claude-alias", None));
        crate::session::config::profile_config::save_profile_config("other", &Default::default())
            .unwrap();
        crate::session::config::update_config(|config| {
            config.session.agent_detect_as.clear();
            config
                .session
                .agent_acp_cmd
                .insert("claude-alias".into(), "my-claude --acp".into());
        })
        .unwrap();
        assert!(admitted() && offered_as("claude", alias));
        crate::session::config::update_config(|config| {
            config.session.agent_acp_cmd.clear();
            config.session.agent_config_dir.clear();
            config.session.agent_execution_as.clear();
            config
                .session
                .agent_detect_as
                .insert("claude".into(), "claude-alias".into());
            config
                .session
                .agent_acp_cmd
                .insert("claude-alias".into(), "my-claude --acp".into());
        })
        .unwrap();
        assert!(!structured_fork_capable_in(
            "default", path, "claude", alias
        ));
        assert!(own_command_fork_hint("default", path, "claude", alias).is_some());
        // The canonical session redirected to the alias spawns with the alias's entries.
        assert!(!forks() && !forks_elsewhere());
        assert!(own_command_fork_hint("default", path, "claude", None).is_some());
        // A repository's redirect to the alias counts across profiles too.
        crate::session::config::update_config(|config| {
            config.session.agent_detect_as.clear();
        })
        .unwrap();
        assert!(forks_elsewhere());
        for profile in ["default", "other"] {
            assert!(!structured_fork_profile_compatible(
                ("claude", None, "default", path),
                ("claude", None, profile, repo.path()),
                false
            ));
        }
        crate::session::config::update_config(|config| {
            config.session.agent_acp_cmd.clear();
            config
                .session
                .agent_detect_as
                .insert("claude".into(), "codex".into());
        })
        .unwrap();
        assert!(!forks() && !forks_elsewhere());
        crate::session::config::update_config(|config| {
            config.session.agent_detect_as.clear();
            config
                .session
                .agent_acp_cmd
                .insert("claude".into(), "my-claude --acp".into());
        })
        .unwrap();
        assert!(!forks() && !forks_elsewhere());
        assert!(own_command_fork_hint("default", path, "claude", None).is_some());
        assert!(own_command_fork_hint("default", path, "codex", None).is_none());
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_acp_cmd
                .insert("claude".into(), "'my-claude".into());
        })
        .unwrap();
        let hint = own_command_fork_hint("default", path, "claude", None).unwrap();
        assert!(hint.contains("unclosed quote"), "{hint}");
        // A second claim drops both takeovers, so the bundled adapter launches again.
        crate::session::test_support::install_acp_agent_plugin("aoe.rival", "claude");
        assert!(forks() && forks_elsewhere());

        // A takeover mapped to a forking base gains no fork its built-in agent lacked.
        crate::session::test_support::install_acp_agent_plugin("aoe.omp", "omp");
        assert!(crate::acp::AgentRegistry::with_defaults()
            .builtin_row("omp")
            .is_none());
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_detect_as
                .insert("omp".into(), "claude".into());
        })
        .unwrap();
        assert!(!structured_fork_capable_in("default", path, "omp", None));
        // Nor through its own alias with a command that declares it forks.
        let manifest = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.omp/aoe-plugin.toml");
        let aliased = std::fs::read_to_string(manifest)
            .unwrap()
            .replace("display_name", "aliases = [\"omp-alias\"]\ndisplay_name");
        crate::session::test_support::install_agent_plugin("aoe.omp", &aliased);
        crate::session::config::update_config(|config| {
            let session = &mut config.session;
            let alias = || "omp-alias".to_string();
            session.agent_detect_as.insert("omp".into(), alias());
            session.agent_acp_cmd.insert(alias(), "my-omp --acp".into());
            session.agent_execution_as.insert(alias(), "claude".into());
            session
                .agent_config_dir
                .insert(alias(), "~/.claude-acct".into());
        })
        .unwrap();
        for stored in [None, Some("omp-alias")] {
            assert!(!structured_fork_capable_in("default", path, "omp", stored));
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_proxy_file_change_moves_the_fork_answer_without_a_reload() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::test_support::install_acp_agent_plugin("aoe.takeover", "claude");
        // A `neutral_boot` takeover that cannot resolve leaves the bundled adapter in place.
        let dir = crate::plugin::plugins_dir().unwrap().join("aoe.takeover");
        let manifest = std::fs::read_to_string(dir.join("aoe-plugin.toml")).unwrap();
        crate::session::test_support::install_agent_plugin(
            "aoe.takeover",
            &manifest.replace("\"refuse\"", "\"neutral_boot\""),
        );
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_acp_cmd
                .insert("claude".into(), "my-claude --acp".into());
        })
        .unwrap();
        let path = std::path::Path::new("/nonexistent");
        let forks = || structured_fork_capable_in("default", path, "claude", None);
        assert!(!forks());
        std::fs::remove_file(dir.join("bin/proxy")).unwrap();
        assert!(forks());
        std::fs::write(dir.join("bin/proxy"), "").unwrap();
        assert!(!forks());
    }

    /// An OMP fork reads the parent's transcript on the host, so a sandboxed
    /// OMP parent is refused even when its store is mounted from the host and
    /// its binding records `host`.
    #[test]
    fn a_sandboxed_omp_parent_is_refused_before_dispatch() {
        let mut parent = bound(ConversationProvenance::Observed);
        parent.execution.as_mut().unwrap().agent = "omp".into();
        assert_eq!(parent.execution.as_ref().unwrap().filesystem, "host");
        let seed = |sandboxed| {
            terminal_fork_seed(
                Some(ForkParentRef::Bound(&parent)),
                "child-uuid".into(),
                &source("omp", sandboxed),
            )
        };

        assert_eq!(
            seed(true).map(|_| ()),
            Err(ForkDenied::SandboxedParent {
                agent: "omp".into()
            })
        );
        assert!(matches!(seed(false), Ok(ForkSeed::Terminal { .. })));
    }

    /// A fork is judged on the declaration its child launches. A wrapper, and a declaration
    /// without a store over a conversation the bundled agent recorded, keep the bundled fork.
    #[test]
    #[serial_test::serial]
    fn a_fork_is_judged_by_the_declaration_its_child_launches() {
        let declared_fork =
            "[agent_integrations.launch.fork]\nargs = \"--branch {parent} --as {child}\"\n\
            [agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--branch\"\n\
            [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
            host = \"pane_scoped\"\nsandbox = \"pane_scoped\"\n";
        let sandbox_capture = "[agent_integrations.launch.fork]\nargs = \"--from {parent}\"\n\
            [agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--from\"\n\
            [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
            host = \"unsupported\"\nsandbox = \"pane_scoped\"\n";
        let _home = crate::session::test_support::isolate_app_dir();
        let plugins = [
            ("claude", declared_fork),
            ("omp", "[agent_integrations.launch]\n"),
            ("zeta", sandbox_capture),
        ]
        .map(|(tool, launch)| crate::plugin::LoadedPlugin {
            manifest: toml::from_str(&format!(
                "id = \"aoe.{tool}\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}\"\n{launch}"
            ))
            .unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        });
        let _registry = crate::plugin::install_test_registry(plugins.into());
        let refused_with = |tool, agent: &str, sandboxed, stored: bool| {
            let mut parent = bound(ConversationProvenance::Observed);
            let execution = parent.execution.as_mut().unwrap();
            execution.agent = agent.into();
            if !stored {
                execution.stores.clear();
            }
            let parent = Some(ForkParentRef::Bound(&parent));
            terminal_fork_seed(parent, "child-uuid".into(), &source(tool, sandboxed)).err()
        };
        let refused = |tool, agent, sandboxed| refused_with(tool, agent, sandboxed, true);
        assert_eq!(refused("claude", "claude", false), None);
        // Another tool's parent keeps the bundled route, sandbox included.
        assert_eq!(refused("claude-acct", "claude", true), None);
        assert_eq!(refused("omp", "omp", false), None);
        assert_eq!(refused("prime-agent", "prime-agent", true), None);
        let agent = String::from("claude");
        // A claude takeover keeps claude's store, so a recorded one does not skip its fork.
        for stored in [true, false] {
            assert_eq!(
                refused_with("claude", "claude", true, stored),
                Some(ForkDenied::SandboxedParent {
                    agent: agent.clone()
                })
            );
        }
        let agent = "zeta".into();
        assert_eq!(
            refused("zeta", "zeta", true),
            Some(ForkDenied::SandboxedParent { agent })
        );
        let agent = "prime-agent".into();
        assert_eq!(
            refused("prime-agent", "prime-agent", false),
            Some(ForkDenied::ForksOnlyInSandbox { agent })
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_fork_into_a_sandbox_is_refused_unless_the_conversation_can_be_copied_there() {
        use ConversationProvenance::{Observed, Unknown};
        let home = crate::session::test_support::isolate_app_dir();
        // Keeps a regression off the host's container runtime.
        let _runtime = crate::session::test_support::failing_container_runtime(home.path());
        let sandbox = serde_json::json!({"enabled": true, "image": "i", "container_name": "c"});
        let unattributed = ConversationBinding::unknown("parent-uuid");
        for (agent, sandboxed, mut parent, parent_agent, refused) in [
            ("codex", true, bound(Observed), None, true),
            ("pi", true, bound(Observed), None, true),
            ("opencode", true, bound(Observed), None, true),
            ("omp", true, bound(Observed), None, true),
            ("claude", true, unattributed.clone(), Some("claude"), true),
            ("prime-agent", true, unattributed, Some("prime-agent"), true),
            ("prime-agent", true, bound(Observed), None, false),
            // Unqualified, so the carry leaves the host's Claude alone.
            ("claude", false, bound(Unknown), None, false),
        ] {
            if let Some(execution) = parent.execution.as_mut() {
                execution.agent = agent.into();
            }
            let mut child = crate::session::Instance::new("child", "/work");
            child.tool = agent.into();
            child.sandbox_info =
                sandboxed.then(|| serde_json::from_value(sandbox.clone()).unwrap());
            let session = Default::default();
            let id = "child-uuid".into();
            let result = apply_terminal_fork_seed(
                &mut child,
                &session,
                "default",
                parent,
                id,
                parent_agent,
                (agent == "claude" && sandboxed).then_some("i"),
            );
            if refused {
                let error = result.expect_err(agent).to_string();
                assert!(
                    error.contains("sandbox") && error.contains(agent),
                    "{error}"
                );
                let unrecorded = error.contains("no record of where");
                assert_eq!(unrecorded, agent == "claude", "{error}");
                assert_eq!(child.resume_binding, None, "{agent}");
            } else {
                result.expect(agent);
            }
        }

        // Only a sandboxed source's Claude conversation can go into a sandbox.
        for source_sandboxed in [false, true] {
            let parent = bound(Observed);
            let seed = terminal_fork_seed(
                Some(ForkParentRef::Bound(&parent)),
                "child-uuid".into(),
                &source("claude", source_sandboxed),
            );
            let ForkSeed::Terminal {
                parent,
                child_session_id,
                unattributed_parent_agent,
                source_image,
            } = seed.unwrap()
            else {
                unreachable!("a terminal source seeds a terminal fork")
            };
            let mut child = crate::session::Instance::new("child", "/work");
            child.tool = "claude".into();
            child.sandbox_info = Some(serde_json::from_value(sandbox.clone()).unwrap());
            let result = apply_terminal_fork_seed(
                &mut child,
                &Default::default(),
                "default",
                *parent,
                child_session_id,
                unattributed_parent_agent.as_deref(),
                source_image.as_deref(),
            );
            if source_sandboxed {
                result.expect("a sandboxed source's conversation can be copied");
            } else {
                let error = result.expect_err("a host source").to_string();
                assert!(error.contains("sandbox"), "{error}");
                assert_eq!(child.resume_binding, None);
            }
        }
    }

    /// A printed remedy has to reach the shell as one command line, so both
    /// values are quoted. Tokenising it is what a shell hands to `execve`;
    /// that the CLI still accepts this command line is the e2e's property.
    #[test]
    fn the_printed_remedy_tokenizes_to_one_command_line() {
        let message = ForkDenied::UnqualifiedParent {
            preallocated: false,
            recorded: "parent uuid".into(),
        }
        .user_message("Legacy Parent", "4f2a 8c10", "my profile");
        let command = message
            .split_once('`')
            .and_then(|(_, rest)| rest.split_once('`'))
            .map_or_else(
                || panic!("one quoted remedy in: {message}"),
                |(span, _)| span,
            );
        assert_eq!(
            shell_words::split(command).expect("the remedy tokenizes"),
            [
                "aoe",
                "-p",
                "my profile",
                "session",
                "set-session-id",
                "4f2a 8c10",
                "parent uuid"
            ]
        );
    }
}
