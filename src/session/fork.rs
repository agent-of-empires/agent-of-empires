//! Pure fork-eligibility logic for terminal sessions, plus the one-shot fork seed a new session
//! carries.

use crate::agents::{native_definition, ForkStrategy};
use crate::session::ConversationProvenance;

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
    Structured { parent_acp_session_id: String },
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

/// Hold a fork child to the parent's identity when the parent is an
/// unattributed id, which the launch cannot identity-check. `launched` is the
/// agent the child's own command and profile actually resolve to, not the
/// tool label it was asked for: a declared wrapper or a direct native command
/// names another agent, and only the resolution proves which. `Ok` for a
/// qualified parent, whose identity the launch already checks.
pub fn ensure_child_matches_parent_agent(
    parent_agent: Option<&str>,
    launched: &str,
) -> Result<(), String> {
    let Some(parent_agent) = parent_agent else {
        return Ok(());
    };
    if parent_agent == launched {
        return Ok(());
    }
    Err(format!(
        "Nothing to fork: the new session would launch agent '{launched}', but the parent \
         session runs agent '{parent_agent}', and a fork can only carry a conversation from the \
         agent that recorded it."
    ))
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
    // Only an unattributed parent needs this: the launch identity-checks a
    // qualified one itself. The parent's capability came from its own row's
    // agent, so the child must actually launch that same agent.
    if let Some(parent_agent) = unattributed_parent_agent {
        let launched = crate::session::Instance::execution_agent_for(
            &instance.tool,
            &instance.get_tool_command(),
            session,
        )?;
        ensure_child_matches_parent_agent(Some(parent_agent), launched.name)
            .map_err(anyhow::Error::msg)?;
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
    use crate::agents::get_agent;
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
    fn pi_forks_terminal_conversations_but_not_structured_sessions() {
        let mut parent = bound(ConversationProvenance::Observed);
        parent.execution.as_mut().unwrap().agent = "pi".into();
        let seed = terminal_fork_seed(
            Some(ForkParentRef::Bound(&parent)),
            "child-uuid".into(),
            false,
        )
        .expect("a qualified Pi conversation can fork");
        assert_eq!(
            seed,
            ForkSeed::Terminal {
                parent: Box::new(parent.clone()),
                child_session_id: "child-uuid".into(),
                unattributed_parent_agent: None,
            }
        );
        assert!(!structured_fork_capable("pi", None));
        assert!(!structured_fork_capable("custom", Some("pi")));
        assert!(structured_fork_capable("claude", None));
    }

    /// A custom agent forks through its own adapter only when it declares the
    /// execution contract for a native agent whose adapter forks.
    #[test]
    fn a_custom_agent_forks_structured_only_under_a_forking_execution_contract() {
        let mut session = crate::session::config::SessionConfig::default();
        for (name, acp_cmd, execution_as, config_dir) in [
            (
                "claude-acct",
                Some("/state/wrappers/acct-acp.sh"),
                Some("claude"),
                Some("~/.claude-acct"),
            ),
            (
                "codex-acct",
                Some("/state/wrappers/codex-acp.sh"),
                Some("codex"),
                Some("~/.codex-acct"),
            ),
            ("no-acp-cmd", None, Some("claude"), Some("~/.a")),
            (
                "bad-acp-cmd",
                Some("'unterminated"),
                Some("claude"),
                Some("~/.a"),
            ),
            ("no-config-dir", Some("wrapper-acp"), Some("claude"), None),
            // The launcher ignores a directory it cannot resolve.
            (
                "empty-config-dir",
                Some("wrapper-acp"),
                Some("claude"),
                Some(""),
            ),
            (
                "relative-config-dir",
                Some("wrapper-acp"),
                Some("claude"),
                Some(".claude-acct"),
            ),
            ("detect-only", Some("wrapper-acp"), None, Some("~/.a")),
            ("pi", Some("wrapper-acp"), Some("claude"), Some("~/.a")),
        ] {
            if let Some(cmd) = acp_cmd {
                session.agent_acp_cmd.insert(name.into(), cmd.into());
            }
            if let Some(base) = execution_as {
                session.agent_execution_as.insert(name.into(), base.into());
            }
            if let Some(dir) = config_dir {
                session.agent_config_dir.insert(name.into(), dir.into());
            }
            session.agent_detect_as.insert(name.into(), "claude".into());
        }
        let cases = [
            ("claude-acct", None, true),
            ("plain-tool", Some("claude-acct"), true),
            ("claude-acct", Some(""), true),
            ("codex-acct", None, false),
            ("no-acp-cmd", None, false),
            ("bad-acp-cmd", None, false),
            ("no-config-dir", None, false),
            ("empty-config-dir", None, false),
            ("relative-config-dir", None, false),
            ("detect-only", None, false),
            // A registry name launches the registry adapter, never its acp cmd.
            ("pi", None, false),
            ("claude", None, false),
        ];
        for (tool, agent_name, capable) in cases {
            assert_eq!(
                custom_structured_fork_capable(tool, agent_name, &session),
                capable,
                "{tool} / {agent_name:?}"
            );
        }
        assert!(!structured_fork_capable("claude-acct", None));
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

    /// A binding a migration left unattributed forks when the row's own agent
    /// can, and is refused naming that agent when it cannot; the binding is
    /// carried through untouched, so the child still launches unattributed.
    #[test]
    fn an_unattributed_parent_forks_on_the_rows_own_agent() {
        let binding = ConversationBinding::unknown("parent-uuid");
        for (agent, forked) in [("claude", true), ("pi", true), ("gemini", false)] {
            let seed = terminal_fork_seed(
                Some(ForkParentRef::Unattributed {
                    binding: &binding,
                    agent,
                }),
                "child-uuid".into(),
                false,
            );
            match (seed, forked) {
                (Ok(ForkSeed::Terminal { parent, .. }), true) => {
                    assert_eq!(parent.as_ref(), &binding, "the binding is carried as is");
                }
                (Err(ForkDenied::AgentCannotFork { agent: named }), false) => {
                    assert_eq!(named, agent, "the refusal names the row's own agent");
                }
                (seed, forked) => panic!("{agent} forked={forked}: {seed:?}"),
            }
        }
    }

    /// Prime mints the child id and AoE captures it only in a sandbox, so the
    /// parent row's runtime context decides. A sandbox whose store is mounted
    /// from the host records `host` as its filesystem and is still a sandbox.
    #[test]
    fn a_minted_child_fork_needs_a_capturable_parent_context() {
        let mut parent = bound(ConversationProvenance::Observed);
        parent.execution.as_mut().unwrap().agent = "prime-agent".into();
        assert_eq!(parent.execution.as_ref().unwrap().filesystem, "host");
        let seed = |parent: &ConversationBinding, sandboxed| {
            terminal_fork_seed(
                Some(ForkParentRef::Bound(parent)),
                "child-uuid".into(),
                sandboxed,
            )
        };

        assert_eq!(
            seed(&parent, false).map(|_| ()),
            Err(ForkDenied::ChildNotCapturable {
                agent: "prime-agent".into()
            }),
            "host parent"
        );
        assert!(
            matches!(seed(&parent, true), Ok(ForkSeed::Terminal { .. })),
            "host-mapped sandbox parent"
        );

        let unknown = ConversationBinding::unknown("parent-uuid");
        let unattributed = |sandboxed| {
            terminal_fork_seed(
                Some(ForkParentRef::Unattributed {
                    binding: &unknown,
                    agent: "prime-agent",
                }),
                "child-uuid".into(),
                sandboxed,
            )
        };
        assert!(unattributed(false).is_err(), "unattributed host parent");
        assert!(unattributed(true).is_ok(), "unattributed sandbox parent");
        assert!(
            terminal_agent_can_fork_in("claude", false),
            "unaffected agent"
        );
        assert!(
            !terminal_agent_can_fork_in("gemini", true),
            "no fork at all"
        );
    }

    /// A plugin taking over `claude` hides the listing, but the retained native
    /// adapter still runs `session/fork`.
    #[test]
    #[serial_test::serial]
    fn structured_fork_stays_capable_after_a_claude_takeover() {
        let dir = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\napi_version = 28\n[[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude-next\"\n[agent_integrations.launch]\noneshot_flag = \"-p\"\n",
        );
        assert!(get_agent("claude").is_none());

        assert!(structured_fork_capable("claude", None));
        assert!(structured_fork_capable("claude", Some("claude-code")));
        assert!(structured_fork_capable_in(
            "default",
            dir.path(),
            "claude",
            None
        ));
        assert!(structured_fork_profile_compatible("claude", None, "a", "b"));
        assert!(!structured_fork_capable("codex", None));
    }

    /// An approved OMP declaration hides the bundled listing, but the launch
    /// still runs the native agent, so an OMP parent stays forkable.
    #[test]
    #[serial_test::serial]
    fn an_omp_parent_forks_while_a_declaration_holds_the_listing() {
        let dir = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_omp_takeover("omp-next");
        assert!(get_agent("omp").is_none());

        let mut parent = bound(ConversationProvenance::Observed);
        parent.execution.as_mut().unwrap().agent = "omp".into();
        assert!(matches!(
            terminal_fork_seed(
                Some(ForkParentRef::Bound(&parent)),
                "child-uuid".into(),
                false
            ),
            Ok(ForkSeed::Terminal { .. })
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

    /// Every refusal state names the remedy that comes back to it, and no
    /// other state's remedy: a preallocated id has no conversation to qualify,
    /// so it is told to send a message, and the rest are told to re-assert one.
    #[test]
    fn user_message_names_the_remedy_of_its_own_state_only() {
        let (agent_cannot_fork, host_only, no_parent, send_a_message, re_assert, unlaunched) = (
            "no native fork capability",
            "only on the host",
            "captured none",
            "Send it at least one message first",
            "set-session-id",
            "has not launched yet",
        );
        let cases = [
            (
                ForkDenied::AgentCannotFork {
                    agent: "gemini".into(),
                },
                vec![agent_cannot_fork],
            ),
            (
                ForkDenied::SandboxedParent {
                    agent: "omp".into(),
                },
                vec![host_only],
            ),
            (ForkDenied::NoParentSession, vec![no_parent]),
            (
                ForkDenied::UnqualifiedParent {
                    preallocated: true,
                    recorded: "parent-uuid".into(),
                },
                vec![send_a_message],
            ),
            (
                ForkDenied::UnqualifiedParent {
                    preallocated: false,
                    recorded: "parent-uuid".into(),
                },
                vec![re_assert, "parent-uuid"],
            ),
            (ForkDenied::UnlaunchedFork, vec![unlaunched]),
        ];
        let remedies = [
            agent_cannot_fork,
            host_only,
            no_parent,
            send_a_message,
            re_assert,
            unlaunched,
        ];
        for (denied, own) in &cases {
            let message = denied.user_message("Legacy Parent", "4f2a8c10", "default");
            for remedy in own {
                assert!(
                    message.contains(remedy),
                    "{denied:?} names {remedy:?}: {message}"
                );
            }
            for remedy in remedies {
                if !own.contains(&remedy) {
                    assert!(
                        !message.contains(remedy),
                        "{denied:?} names another state's remedy {remedy:?}: {message}"
                    );
                }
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
