//! Pure fork-eligibility logic for terminal sessions, plus the one-shot fork seed a new session
//! carries.

use crate::agents::{native_definition, ForkStrategy};
use crate::session::ConversationProvenance;
use aoe_plugin_api::agent_integration::AgentStoreDeclaration;
use std::path::{Path, PathBuf};

use crate::session::capture::store::TranscriptDirs;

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
    },
    /// Structured fork: send ACP `session/fork` against
    /// `parent_acp_session_id`; the adapter mints the child id.
    Structured {
        parent_acp_session_id: String,
        /// What made the parent conversation; `None` when no worker recorded it.
        origin: Option<AcpOrigin>,
        /// The row picked in a Client; the request carries it as `fork_source_id`.
        source_id: Option<String>,
        /// The sandboxed source's agent store, which only the Daemon sets.
        source_store: Option<std::path::PathBuf>,
    },
}

/// The adapter and store a running worker used for an ACP conversation. A row whose
/// `fork_pending` names `session_id` holds its parent's.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AcpOrigin {
    pub session_id: String,
    /// The name the adapter reports at `initialize`, which an upgrade or a proxy keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// The canonical native store of the launch environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<PathBuf>,
    /// On a pending fork, the other folders that rows agreeing with `store` recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_stores: Vec<PathBuf>,
    /// Where `store` held this conversation's file, to tell a deleted one from a moved one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcripts: Option<Box<TranscriptDirs>>,
}

impl AcpOrigin {
    /// Keeps what `previous` recorded of the same conversation and this worker could not see.
    pub fn keeping(mut self, previous: Option<&Self>) -> Self {
        if let Some(previous) = previous.filter(|p| p.session_id == self.session_id) {
            self.adapter = self.adapter.or_else(|| previous.adapter.clone());
            self.store = self.store.or_else(|| previous.store.clone());
            if self.store == previous.store {
                self.transcripts = match (self.transcripts, &previous.transcripts) {
                    (Some(seen), Some(before)) => Some(Box::new(seen.including(before))),
                    (seen, before) => seen.or_else(|| before.clone()),
                };
            }
        }
        self
    }

    /// Whether either record would admit the same launches, so a fork need not choose.
    pub fn agrees_with(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.adapter == other.adapter
            && match (&self.store, &other.store) {
                (Some(a), Some(b)) => same_store(a, b),
                (a, b) => a == b,
            }
    }

    /// Why a worker on `adapter` and `store` cannot fork this conversation, for the user. What
    /// was not recorded is not compared; what this worker cannot show counts as different.
    /// A `sandboxed` fork's `store` is the one its copy was taken from, fixed when it was made.
    pub fn refusal(
        &self,
        adapter: Option<&str>,
        store: Option<&Path>,
        sandboxed: bool,
    ) -> Option<String> {
        if let Some(recorded) = self
            .adapter
            .as_deref()
            .filter(|name| Some(*name) != adapter)
        {
            let current = adapter.map_or_else(
                || "this fork's connector did not give its name".to_owned(),
                |name| format!("this fork uses {name}"),
            );
            return Some(format!(
                "This fork did not start. The original conversation was made with the connector \
                 {recorded}, but {current}. The original session is unchanged. Set the agent's \
                 Structured view command back to the original one, then start this session again."
            ));
        }
        let recorded = self.store.as_deref()?;
        let folders =
            || std::iter::once(recorded).chain(self.other_stores.iter().map(PathBuf::as_path));
        (!may_hold_conversation(folders, store)).then(|| {
            let used = store.map_or_else(
                || "its folder is unknown".to_owned(),
                |store| match sandboxed {
                    true => format!("this fork was copied from {}", store.display()),
                    false => format!("it uses {}", store.display()),
                },
            );
            let remedy = if sandboxed {
                "If the agent's folder changed, set it back to the original one. Then delete this \
                 fork and fork it again."
            } else {
                "If the original session moved to another account since, delete this fork and fork \
                 it again. Otherwise set the agent's folder back to the original one, then start \
                 this session again."
            };
            format!(
                "This fork did not start because the original conversation is stored in {}, but \
                 {used}. The original session is unchanged. {remedy}",
                recorded.display()
            )
        })
    }
}

/// Whether a launch on `store` can reach a conversation recorded in any of `folders`. When all of
/// them are gone it was moved, so the adapter decides.
fn may_hold_conversation<'a, I: Iterator<Item = &'a Path>>(
    folders: impl Fn() -> I,
    store: Option<&Path>,
) -> bool {
    store.is_some_and(|store| folders().any(|recorded| same_store(recorded, store)))
        || folders().all(|recorded| {
            recorded
                .canonicalize()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
}

/// The same folder however spelled, or two that share their `projects` directory.
fn same_store(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let (Ok(a), Ok(b)) = (a.canonicalize(), b.canonicalize()) else {
        return false;
    };
    let projects = |folder: &Path| folder.join("projects").canonicalize().ok();
    a == b || projects(&a).is_some_and(|a| Some(a) == projects(&b))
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

/// [`sandbox_fork_refusal`] for the store of the agent a structured fork of
/// `tool`/`agent_name` runs, which the sandbox only has when `tool` is that agent.
pub fn sandbox_fork_refusal_for(
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static str> {
    let agent = structured_fork_native_agent(tool, agent_name, session);
    let mounted =
        crate::session::config::container_config::resolve_active_agent(tool, None, session);
    if agent.map(|agent| agent.name) != mounted.map(|agent| agent.name) {
        return Some(SWITCHED_AGENT_SANDBOXED_FORK);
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

/// True when `tool`/`agent_name` can run the structured ACP `session/fork` handshake: it maps to a
/// built-in ACP adapter AND that adapter is verified to implement ACP `session/fork`. A custom
/// agent needs its config, so [`custom_structured_fork_capable`] answers for it.
///
/// The strategy is read from the native identity, not the listing, so a plugin
/// taking the agent over does not hide the retained native adapter's fork.
///
/// Whether an agent can fork does not depend on which generation is installed,
/// so these two predicates read the descriptor directly instead of probing the
/// binary. They answer per row while a menu or a dashboard renders, and a probe
/// there would spawn a subprocess on the render thread.
pub fn structured_fork_capable(tool: &str, agent_name: Option<&str>) -> bool {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    builtin_acp_registry().get(resolved).is_some()
        && crate::agents::terminal_tool_for_acp_agent(resolved)
            .and_then(native_definition)
            .is_some_and(|agent| match agent.fork_strategy {
                ForkStrategy::EitherGeneration { legacy, current } => {
                    matches!(legacy, ForkStrategy::ClaudeFork)
                        && matches!(current, ForkStrategy::ClaudeFork)
                }
                strategy => matches!(strategy, ForkStrategy::ClaudeFork),
            })
}

/// The native agent whose store a structured fork of `tool`/`agent_name` uses: the built-in
/// behind the adapter, or the one a custom agent declares it executes as.
pub fn structured_fork_native_agent(
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    let base = if builtin_acp_registry().get(resolved).is_some() {
        resolved
    } else {
        session.agent_execution_as.get(resolved)?
    };
    crate::agents::terminal_tool_for_acp_agent(base).and_then(native_definition)
}

/// True when a custom agent's own `agent_acp_cmd` can run `session/fork`: the
/// wrapper declares the `agent_execution_as` and `agent_config_dir` contract for
/// a native agent whose adapter forks. `agent_detect_as` proves nothing about
/// what the command runs, and a registry name never launches its
/// `agent_acp_cmd`, so neither qualifies.
pub fn custom_structured_fork_capable(
    tool: &str,
    agent_name: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let resolved = agent_name.filter(|s| !s.is_empty()).unwrap_or(tool);
    builtin_acp_registry().get(resolved).is_none()
        && session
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
            .is_some_and(|base| structured_fork_capable(base, None))
}

/// Whether a structured fork of a parent running `tool`/`agent_name` in
/// `parent_profile` may run in `profile`. A built-in launches the same adapter
/// everywhere, but a custom agent launches what its profile declares, and a
/// repository cannot override those keys, so the profile fixes its command and
/// store.
pub fn structured_fork_profile_compatible(
    tool: &str,
    agent_name: Option<&str>,
    parent_profile: &str,
    profile: &str,
) -> bool {
    structured_fork_capable(tool, agent_name)
        || crate::session::config::effective_profile(parent_profile)
            == crate::session::config::effective_profile(profile)
}

/// Whether Fork is offered on the Structured `instance`, on the terms the create guard sets.
pub fn offers_structured_fork(
    instance: &crate::session::Instance,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let (tool, agent_name) = (instance.tool.as_str(), instance.agent_name.as_deref());
    instance.is_structured()
        && (structured_fork_capable(tool, agent_name)
            || custom_structured_fork_capable(tool, agent_name, session))
        && (!instance.is_sandboxed()
            || sandbox_fork_refusal_for(tool, agent_name, session).is_none())
}

/// Whether the agent can run a structured fork for `profile` and the project at
/// `project_path`, reading config only when the agent is not a built-in.
pub fn structured_fork_capable_in(
    profile: &str,
    project_path: &std::path::Path,
    tool: &str,
    agent_name: Option<&str>,
) -> bool {
    structured_fork_capable(tool, agent_name)
        || custom_structured_fork_capable(
            tool,
            agent_name,
            &crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                profile,
                project_path,
            )
            .session,
        )
}

/// Whether a canonical native agent supports terminal forking. An agent that
/// declares two generations is forkable when either arm is, since the installed
/// binary sits on one side or the other and refusing on the strength of the arm
/// that does not apply would hide a capability the user has.
pub fn terminal_agent_can_fork(agent: &str) -> bool {
    native_definition(agent).is_some_and(|def| match def.fork_strategy {
        ForkStrategy::EitherGeneration { legacy, current } => {
            !matches!(legacy, ForkStrategy::Unsupported)
                || !matches!(current, ForkStrategy::Unsupported)
        }
        strategy => !matches!(strategy, ForkStrategy::Unsupported),
    })
}

/// Whether `agent` can fork from a parent running `sandboxed` or not: it forks
/// at all, and when it mints the child id, that id can be captured there.
/// `sandboxed` is the parent row's runtime context, not its store's filesystem:
/// a sandbox whose store is mounted from the host records `host` there.
pub fn terminal_agent_can_fork_in(agent: &str, sandboxed: bool) -> bool {
    terminal_agent_can_fork(agent)
        && native_definition(agent).is_some_and(|def| def.can_fork_in(sandboxed))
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
) -> anyhow::Result<()> {
    if instance.is_sandboxed() {
        let recorded = parent
            .execution
            .as_ref()
            .map(|execution| execution.agent.as_str());
        // Each sandbox has its own store, and only Prime's conversation is handed off into it.
        let handed_off = recorded
            .and_then(native_definition)
            .and_then(|def| def.session_support?.capture)
            .is_some_and(|capture| {
                capture.backend == crate::agents::SessionCaptureBackend::PrimeAgent
            });
        if !handed_off {
            let agent = unattributed_parent_agent.or(recorded).unwrap_or("unknown");
            return Err(ForkIntoSandboxUnsupported {
                agent: agent.to_owned(),
            }
            .into());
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
    crate::session::conversation_carry::carry_fork_parent(instance)
}

/// Decide whether a terminal session can be forked, and produce its one-shot seed.
/// `sandboxed` is whether the parent row runs in a sandbox.
pub fn terminal_fork_seed(
    parent: Option<ForkParentRef<'_>>,
    child_session_id: String,
    sandboxed: bool,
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
    if !terminal_agent_can_fork(agent) {
        return Err(ForkDenied::AgentCannotFork {
            agent: agent.to_owned(),
        });
    }
    if sandboxed && native_definition(agent).is_some_and(|def| def.fork_host_only) {
        return Err(ForkDenied::SandboxedParent {
            agent: agent.to_owned(),
        });
    }
    if !terminal_agent_can_fork_in(agent, sandboxed) {
        return Err(ForkDenied::ChildNotCapturable {
            agent: agent.to_owned(),
        });
    }
    Ok(ForkSeed::Terminal {
        parent: Box::new(parent.clone()),
        child_session_id,
        unattributed_parent_agent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ConversationBinding, ExecutionBinding};

    #[test]
    fn a_fork_compares_only_what_its_parent_recorded() {
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| root.path().join(name);
        for folder in ["store/projects", "other/projects", "third", "shares"] {
            std::fs::create_dir_all(dir(folder)).unwrap();
        }
        std::os::unix::fs::symlink(dir("store/projects"), dir("shares/projects")).unwrap();
        let used = (Some("adapter"), Some("store"));
        for (adapter, recorded, worker, refusal) in [
            (None, None, used, None),
            (Some("adapter"), Some("store"), used, None),
            (
                Some("omp"),
                Some("store"),
                used,
                Some("omp, but this fork uses adapter"),
            ),
            (
                Some("omp"),
                None,
                (None, None),
                Some("did not give its name"),
            ),
            (
                None,
                Some("other"),
                used,
                Some("original conversation is stored in"),
            ),
            (None, Some("shares"), used, None),
            (None, Some("moved"), used, None),
            (None, Some("store"), (None, None), Some("folder is unknown")),
        ] {
            let origin = AcpOrigin {
                session_id: "parent".into(),
                adapter: adapter.map(Into::into),
                store: recorded.map(dir),
                other_stores: Vec::new(),
                transcripts: None,
            };
            let message = origin.refusal(worker.0, worker.1.map(dir).as_deref(), false);
            assert_eq!(message.is_some(), refusal.is_some(), "{message:?}");
            assert!(message
                .unwrap_or_default()
                .contains(refusal.unwrap_or_default()));
        }
        let record = |folder: &str| AcpOrigin {
            session_id: "parent".into(),
            adapter: None,
            store: Some(dir(folder)),
            other_stores: Vec::new(),
            transcripts: None,
        };
        // A fork of two agreeing rows keeps both, so one folder's link may change later.
        let both = AcpOrigin {
            other_stores: vec![dir("shares")],
            transcripts: None,
            ..record("other")
        };
        assert_eq!(both.refusal(None, Some(&dir("shares")), false), None);
        assert!(both.refusal(None, Some(&dir("third")), false).is_some());
        assert!(record("store").agrees_with(&record("shares")));
        assert!(!record("store").agrees_with(&record("other")));
    }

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
                    false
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
                false
            ),
            Err(ForkDenied::UnqualifiedParent {
                preallocated: false,
                recorded: "legacy-uuid".into(),
            })
        );
        assert_eq!(
            terminal_fork_seed(Some(ForkParentRef::Unlaunched), "child-uuid".into(), false),
            Err(ForkDenied::UnlaunchedFork)
        );
        assert_eq!(
            terminal_fork_seed(None, "child-uuid".into(), false),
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
                false
            ),
            Ok(ForkSeed::Terminal { .. })
        ));
        parent.execution.as_mut().unwrap().agent = "gemini".into();
        assert_eq!(
            terminal_fork_seed(
                Some(ForkParentRef::Bound(&parent)),
                "child-uuid".into(),
                false
            ),
            Err(ForkDenied::AgentCannotFork {
                agent: "gemini".into()
            })
        );
    }

    #[test]
    fn a_store_that_names_no_conversation_file_refuses_a_sandboxed_fork() {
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
                sandboxed,
            )
        };

        assert_eq!(
            seed(true).map(|_| ()),
            Err(ForkDenied::SandboxedParent {
                agent: "omp".into()
            })
        );
        assert!(!terminal_agent_can_fork_in("omp", true));
        assert!(matches!(seed(false), Ok(ForkSeed::Terminal { .. })));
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
            ("claude", true, bound(Observed), None, true),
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
            let result =
                apply_terminal_fork_seed(&mut child, &session, "default", parent, id, parent_agent);
            if refused {
                let error = result.expect_err(agent).to_string();
                assert!(
                    error.contains("sandbox") && error.contains(agent),
                    "{error}"
                );
                assert_eq!(child.resume_binding, None, "{agent}");
            } else {
                result.expect(agent);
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

    #[test]
    fn a_weaker_record_of_a_conversation_keeps_the_stronger_one() {
        let full = AcpOrigin {
            session_id: "a".into(),
            adapter: Some("adapter".into()),
            store: Some("/store".into()),
            other_stores: Vec::new(),
            transcripts: None,
        };
        let bare = AcpOrigin {
            adapter: None,
            store: None,
            ..full.clone()
        };
        assert_eq!(bare.clone().keeping(Some(&full)), full);
        let other = AcpOrigin {
            session_id: "b".into(),
            ..bare
        };
        assert_eq!(other.clone().keeping(Some(&full)), other);
    }
}
