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
    command: Option<&str>,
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
        crate::session::config::container_config::resolve_active_agent(tool, command, session);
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
        None,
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
    REG.get_or_init(crate::acp::AgentRegistry::with_defaults)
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
        if registry
            .inherited_base(name, &session.agent_detect_as)
            .is_some()
        {
            return None;
        }
        let row = registry.launched_row(name, session)?;
        terminal_tool_for_acp_agent(row.paired_tool.as_deref()?)
    })
}

/// The native agent whose store a structured fork of `tool`/`agent_name` uses: the built-in
/// behind the adapter, or the one a custom agent or the user's own wrapper declares it executes
/// as. A plugin's own adapter borrows none.
pub fn structured_fork_native_agent(
    registry: &crate::acp::AgentRegistry,
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    let native = if crate::agents::terminal_tool_for_acp_agent(resolved).is_some()
        || (registry.get(resolved).is_some() && !session.agent_acp_cmd.contains_key(resolved))
    {
        adapter_native_tool(registry, resolved, session)
    } else {
        crate::agents::terminal_tool_for_acp_agent(session.agent_execution_as.get(resolved)?)
    };
    native.and_then(native_definition)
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
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    if !session.agent_acp_cmd.contains_key(resolved)
        && registry
            .inherited_base(resolved, &session.agent_detect_as)
            .is_none()
    {
        return structured_fork_capable(registry, tool, agent_name);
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

/// A structured fork into another profile that might not find the conversation there.
#[derive(Debug, thiserror::Error)]
#[error("The fork was not created, because the new session might not find the conversation from this profile: its agent or Claude folder may differ. Create it in the profile of the session it forks.")]
pub struct ForkProfileMismatch;

/// Where the launch of the planned `child` reads its repository config. A checkout that isn't
/// provisioned yet reads what any linked worktree of its repository does.
fn planned_config_source(child: &crate::session::Instance) -> std::path::PathBuf {
    let checkout = child.repo_config_path();
    let main_repo = match &child.workspace_info {
        Some(workspace) => workspace.repos.first().map(|repo| &repo.main_repo_path),
        None => child
            .worktree_info
            .as_ref()
            .map(|info| &info.main_repo_path),
    };
    main_repo
        .filter(|_| !checkout.exists())
        .and_then(|repo| {
            crate::git::GitWorktree::linked_worktree_main_repo(std::path::Path::new(repo))
        })
        .unwrap_or_else(|| crate::session::config::repo_config::repo_config_source_path(checkout))
}

/// Whether a planned fork finds its parent's conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkFit {
    Fits,
    /// The same adapter on another Claude folder, which an `on_create` hook can still change.
    OtherFolder,
    /// Only the checkout still to be created tells which folder the child reads.
    Unsettled,
    Never,
}

/// Whether a structured fork of `parent` may launch as the planned `child`: in the same profile,
/// or where both launch the same adapter on the same Claude folder. The folder recorded with the
/// parent's conversation outranks its profile's, which may have changed since. A sandboxed child
/// gets a copy in its own store instead, so its sandbox has to mount the store of the agent it runs.
pub fn structured_fork_profile_compatible(
    parent: &crate::session::Instance,
    child: &crate::session::Instance,
) -> ForkFit {
    use crate::acp::supervisor::{host_claude_config_dir, UnsettledFolder};
    use crate::session::config::{
        effective_profile, profile_config::resolve_config_or_warn, repo_config,
    };
    let child_profile = effective_profile(&child.source_profile);
    if effective_profile(&parent.source_profile) == child_profile {
        return ForkFit::Fits;
    }
    let parent_agent = parent.agent_name.as_deref().filter(|s| !s.is_empty());
    if !native_structured_fork(parent_agent.unwrap_or(&parent.tool)) {
        return ForkFit::Never;
    }
    let registry = crate::acp::AgentRegistry::with_defaults();
    let sandboxed = child.is_sandboxed();
    // The sandbox mounts the store of what `tool` executes, by the profile's config alone.
    if sandboxed
        && sandbox_fork_refusal_for(
            &registry,
            &child.tool,
            child.agent_name.as_deref(),
            Some(&child.get_tool_command()),
            &resolve_config_or_warn(&child_profile).session,
        )
        .is_some()
    {
        return ForkFit::Never;
    }
    let launch = |side: &crate::session::Instance, source: &std::path::Path| {
        let cfg = repo_config::resolve_config_with_repo_source_or_warn(
            &effective_profile(&side.source_profile),
            source,
            &crate::session::config::read_file,
        );
        let agent = crate::acp::pick_acp_agent_name(
            &registry,
            &cfg.session,
            &cfg.acp,
            &side.tool,
            side.agent_name.as_deref(),
        );
        let row = registry
            .launched_row(&agent, &cfg.session)
            .filter(|row| row.paired_tool.as_deref() == Some("claude"))?;
        let dir = (!sandboxed).then(|| {
            host_claude_config_dir(
                &registry,
                &row.spec,
                &cfg,
                &side.tool,
                &agent,
                std::path::Path::new(&side.project_path),
            )
        });
        Some((row.id.clone(), dir))
    };
    let parent_source = repo_config::repo_config_source_path(parent.repo_config_path());
    let (Some((parent_row, parent_dir)), Some((child_row, child_dir))) = (
        launch(parent, &parent_source),
        launch(child, &planned_config_source(child)),
    ) else {
        return ForkFit::Never;
    };
    if parent_row != child_row {
        return ForkFit::Never;
    }
    let parent_dir = parent
        .recorded_acp_store()
        .map(crate::session::capture::store::identity)
        .or_else(|| parent_dir?.ok());
    match (parent_dir, child_dir) {
        (_, None) => ForkFit::Fits,
        (Some(parent_dir), Some(Ok(child_dir))) if parent_dir == child_dir => ForkFit::Fits,
        (Some(_), Some(Ok(_))) => ForkFit::OtherFolder,
        (Some(_), Some(Err(UnsettledFolder::Checkout))) => ForkFit::Unsettled,
        _ => ForkFit::Never,
    }
}

/// [`configured_structured_fork_capable`], except that config cannot replace a built-in row.
fn row_structured_fork_capable(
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
pub fn offers_structured_fork(
    registry: &crate::acp::AgentRegistry,
    instance: &crate::session::Instance,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let (tool, agent_name) = (instance.tool.as_str(), instance.agent_name.as_deref());
    instance.is_structured()
        && row_structured_fork_capable(registry, tool, agent_name, session)
        && (!instance.is_sandboxed()
            || sandbox_fork_refusal_for(registry, tool, agent_name, None, session).is_none())
}

/// Whether the agent can run a structured fork for `profile` and the project at
/// `project_path`, reading config only when the agent is not a built-in.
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
        assert!(sandbox_fork_refusal_for(&registry, "from-plugin", None, None, &session).is_some());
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
            let reason =
                sandbox_fork_refusal_for(&registry(tool, extra), tool, None, None, session);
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
            let reason = sandbox_fork_refusal_for(&aliased, tool, Some("claude-acp"), None, &plain);
            assert_eq!(reason.is_none(), forks, "{tool} {extra}: {reason:?}");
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
            let got = sandbox_fork_refusal_for(&renamed, tool, Some("zeta-acp"), None, &by_id);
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

    type ForkCase<'a> = (
        &'a str,
        &'a str,
        &'a str,
        &'a crate::session::Instance,
        bool,
    );

    fn save_profile(name: &str, config: &str) {
        let config = toml::from_str(config).unwrap();
        crate::session::config::profile_config::save_profile_config(name, &config).unwrap();
    }

    fn assert_forks_from_profile_a(cases: &[ForkCase<'_>]) {
        for (case, a, b, child, allowed) in cases {
            save_profile("a", a);
            save_profile("b", b);
            let verdict = structured_fork_profile_compatible(&parent_in_a(), child);
            assert_eq!(verdict == ForkFit::Fits, *allowed, "{case}");
        }
    }

    fn parent_in_a() -> crate::session::Instance {
        let mut parent = crate::session::Instance::new("parent", "/dev");
        parent.tool = "claude".into();
        parent.source_profile = "a".into();
        parent
    }

    fn claude_dir_env(dir: &str) -> String {
        format!("environment = [\"CLAUDE_CONFIG_DIR={dir}\"]")
    }

    fn side(profile: &str, tool: &str, agent_name: Option<&str>) -> crate::session::Instance {
        let mut child = crate::session::Instance::new("child", "/dev");
        child.source_profile = profile.into();
        child.tool = tool.into();
        child.agent_name = agent_name.map(Into::into);
        child
    }

    fn boxed(child: &crate::session::Instance) -> crate::session::Instance {
        let mut child = child.clone();
        child.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        child
    }

    fn at(child: &crate::session::Instance, path: &str) -> crate::session::Instance {
        let mut child = child.clone();
        child.project_path = path.into();
        child
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_structured_fork_crosses_profiles_only_on_the_same_claude_folder() {
        let home = crate::session::test_support::isolate_app_dir();
        std::os::unix::fs::symlink(home.path(), home.path().join("link")).unwrap();
        let home = home.path().display();
        let dir = |dir: &str| format!("session.agent_config_dir.claude = \"{dir}\"");
        let (x, y, tilde) = (dir("/x"), dir("/y"), dir("~/.claude"));
        let linked = claude_dir_env(&format!("{home}/link/.claude"));
        let wrapper = "session.agent_detect_as.claude-acct = \"claude\"\n\
                       session.agent_config_dir.claude-acct = \"/acct\"";
        let codex = "session.agent_detect_as.claude-acct = \"codex\"";
        let hook = "host_hooks.before_session = \"true\"";
        let as_codex = format!(
            "{}\n{x}\nsession.agent_execution_as.claude = \"codex\"",
            claude_dir_env("/y")
        );
        let b = &side("b", "claude", None);
        let acct = &side("b", "claude-acct", Some("claude"));
        let boxed_acct = &boxed(acct);
        let mut runs_codex = boxed(acct);
        runs_codex.command = "codex".into();
        assert_forks_from_profile_a(&[
            ("same folder", &x, &x, b, true),
            ("other folder", &x, &y, b, false),
            ("env folder", &claude_dir_env("/x"), "", b, false),
            ("folder exported to codex", &x, &as_codex, b, false),
            ("env home", "environment = [\"HOME=/other\"]", "", b, false),
            ("declared default", &tilde, "", b, true),
            ("symlinked default", &linked, "", b, true),
            ("wrapper folder", "", wrapper, acct, false),
            ("boxed wrapper", "", wrapper, boxed_acct, true),
            ("boxed codex command", "", wrapper, &runs_codex, false),
            ("boxed wrapper of codex", "", codex, boxed_acct, false),
            ("boxed unmapped wrapper", "", "", boxed_acct, false),
            ("hook may set a folder", "", hook, b, false),
            ("hook in both", hook, hook, b, false),
            ("hook and folder", &x, &format!("{hook}\n{x}"), b, false),
        ]);
        let _daemon = crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", "/x")]);
        let default = claude_dir_env(&format!("{home}/.claude"));
        assert_forks_from_profile_a(&[
            ("daemon folder", &default, "", b, false),
            ("daemon folder declared", &x, "", b, true),
        ]);
    }

    #[test]
    #[serial_test::serial]
    fn a_structured_fork_reads_the_agent_mapping_of_each_sides_repository() {
        let _home = crate::session::test_support::isolate_app_dir();
        let repo = tempfile::tempdir().unwrap();
        let config = repo.path().join(".agent-of-empires/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "session.agent_detect_as.claude-acct = \"claude\"").unwrap();
        let acct = |dir: &str| format!("session.agent_config_dir.claude-acct = \"{dir}\"");
        let claude = "session.agent_config_dir.claude = \"/x\"";
        let acct_side = side("b", "claude-acct", Some("claude"));
        let mapped = &at(&acct_side, repo.path().to_str().unwrap());
        assert_forks_from_profile_a(&[
            ("same folder", claude, &acct("/x"), mapped, true),
            ("other folder", "", &acct("/x"), mapped, false),
        ]);
        save_profile("a", &acct("/x"));
        save_profile("b", claude);
        let mut parent = parent_in_a();
        parent.tool = "claude-acct".into();
        parent.agent_name = Some("claude".into());
        for (project, allowed) in [(repo.path().to_str().unwrap(), true), ("/project", false)] {
            parent.project_path = project.into();
            let verdict = structured_fork_profile_compatible(&parent, &side("b", "claude", None));
            assert_eq!(verdict == ForkFit::Fits, allowed, "parent in {project}");
        }
        parent.project_path = "/workspace".into();
        let mut workspace = crate::acp::mcp_rewrite::test_support::workspace_info(
            std::path::Path::new("/workspace"),
            &[("repo", repo.path())],
        );
        workspace.repos[0].worktree_path = repo.path().to_str().unwrap().into();
        save_profile("b", &acct("/x"));
        parent.workspace_info = Some(workspace.clone());
        let mut child = at(&acct_side, "/workspace");
        let fits =
            |child: &crate::session::Instance| structured_fork_profile_compatible(&parent, child);
        assert_ne!(fits(&child), ForkFit::Fits);
        child.workspace_info = Some(workspace);
        assert_eq!(fits(&child), ForkFit::Fits);
    }

    #[test]
    #[serial_test::serial]
    fn a_structured_fork_follows_the_folder_recorded_with_the_conversation() {
        let _home = crate::session::test_support::isolate_app_dir();
        for (name, dir) in [("a", "/new"), ("b", "/old"), ("c", "/new")] {
            save_profile(
                name,
                &format!("session.agent_config_dir.claude = \"{dir}\""),
            );
        }
        let mut parent = parent_in_a();
        let mut binding = bound(ConversationProvenance::Observed);
        binding.execution.as_mut().unwrap().stores = vec!["/old".into()];
        let mut recorded = parent.conversation_state();
        recorded.establish_acp_identity(
            "sid",
            binding.execution.as_ref(),
            false,
            false,
            Some(true),
        );
        parent.adopt_conversation_state(recorded);
        for (acp_id, profile, allowed) in [
            ("sid", "b", true),
            ("sid", "c", false),
            ("other", "b", false),
            ("other", "c", true),
        ] {
            parent.acp_session_id = Some(acp_id.into());
            let verdict =
                structured_fork_profile_compatible(&parent, &side(profile, "claude", None));
            assert_eq!(verdict == ForkFit::Fits, allowed, "{acp_id} into {profile}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_structured_fork_resolves_a_relative_folder_where_it_will_run() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (inside, relative) = (claude_dir_env("/dev/store"), claude_dir_env("store"));
        let here = &side("b", "claude", None);
        let elsewhere = &at(here, "/bin");
        assert_forks_from_profile_a(&[
            ("in place", &inside, &relative, here, true),
            ("both relative", &relative, &relative, here, true),
            ("elsewhere", &inside, &relative, elsewhere, false),
            (
                "both relative elsewhere",
                &relative,
                &relative,
                elsewhere,
                false,
            ),
            ("absolute elsewhere", &inside, &inside, elsewhere, true),
        ]);
    }

    /// Where `.git` is a link, a checkout still to be created reads its config from the git directory.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_structured_fork_reads_the_config_its_planned_checkout_would() {
        let _home = crate::session::test_support::isolate_app_dir();
        let temp = tempfile::tempdir().unwrap();
        let (repo, admin) = (temp.path().join("repo"), temp.path().join("admin"));
        let init = ["init", "-q", "--separate-git-dir", "admin", "repo"];
        crate::git::test_support::run_git(temp.path(), &init);
        std::fs::remove_file(repo.join(".git")).unwrap();
        std::os::unix::fs::symlink(&admin, repo.join(".git")).unwrap();
        let path = temp.path().join("planned");
        let mut worktree = at(
            &side("b", "claude-acct", Some("claude")),
            path.to_str().unwrap(),
        );
        let mut workspace = worktree.clone();
        worktree.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: repo.to_str().unwrap().into(),
            managed_by_aoe: false,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        workspace.workspace_info = Some(crate::acp::mcp_rewrite::test_support::workspace_info(
            &path,
            &[("repo", &repo)],
        ));
        let a = "session.agent_config_dir.claude = \"/x\"";
        let b = "session.agent_config_dir.claude-acct = \"/x\"";
        for (mapped, allowed) in [(&repo, false), (&admin, true)] {
            std::fs::create_dir_all(mapped.join(".agent-of-empires")).unwrap();
            let mapping = "session.agent_detect_as.claude-acct = \"claude\"";
            std::fs::write(mapped.join(".agent-of-empires/config.toml"), mapping).unwrap();
            assert_forks_from_profile_a(&[
                ("new worktree", a, b, &worktree, allowed),
                ("new workspace", a, b, &workspace, allowed),
            ]);
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_taken_over_claude_forks_across_profiles_only_on_the_same_adapter() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::test_support::take_over_claude();
        let command = "session.agent_acp_cmd.claude = \"/x/acp.sh\"";
        let codex = "session.agent_detect_as.claude = \"codex\"";
        let b = &side("b", "claude", None);
        assert_forks_from_profile_a(&[
            ("no override", "", "", b, true),
            ("command in one", "", command, b, false),
            ("command in both", command, command, b, false),
            ("command in one, sandboxed", "", command, &boxed(b), false),
            ("another adapter", "", codex, b, false),
            ("another adapter in both", codex, codex, b, false),
            (
                "same profile",
                command,
                "",
                &side("a", "claude", None),
                true,
            ),
        ]);
        // The plugin's allowlist leaves `CLAUDE_CONFIG_DIR` out.
        let _daemon = crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", "/x")]);
        let env = claude_dir_env;
        let default = env(&format!("{}/.claude", home.path().display()));
        let inherit = "session.inherit_host_environment = true";
        assert_forks_from_profile_a(&[
            ("daemon folder not forwarded", &env("/x"), "", b, false),
            ("default folder", &default, "", b, true),
            ("daemon folder inherited", &env("/x"), inherit, b, true),
        ]);
    }
}
