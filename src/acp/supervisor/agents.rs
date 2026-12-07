//! Agent resolution: which registry or custom spec a session launches.

use std::collections::HashMap;
use std::path::Path;

use tracing::warn;

use super::{AgentCommandOverride, BroadcastSink, Supervisor, SupervisorError};
use crate::acp::agent_policy::AgentPolicy;
use crate::acp::agent_registry::{AgentRegistry, AgentSpec, SpawnSpec};
use crate::session::config::repo_config::resolve_config_with_repo_or_warn;

impl<S: BroadcastSink> Supervisor<S> {
    pub async fn resolve_agent(&self, name: &str) -> Result<AgentSpec, SupervisorError> {
        self.registry_snapshot()
            .await
            .get(name)
            .cloned()
            .ok_or_else(|| SupervisorError::UnknownAgent(name.into()))
    }

    /// Resolve `name` against `registry` and the session's config, see
    /// [`AgentRegistry::resolve_spec`].
    pub fn resolve_agent_spec(
        &self,
        registry: &AgentRegistry,
        name: &str,
        config: &crate::session::config::SessionConfig,
        policy: &AgentPolicy,
    ) -> Result<SpawnSpec, SupervisorError> {
        if !policy.allows(name) {
            return Err(SupervisorError::AgentNotAllowed(name.into()));
        }
        registry
            .resolve_spec(name, config)
            .map_err(SupervisorError::InvalidAgentCommand)?
            .ok_or_else(|| SupervisorError::UnknownAgent(name.into()))
    }

    /// Pick the agent name to spawn for an instance's tool.
    pub async fn pick_agent_for_tool(
        &self,
        tool: &str,
        explicit_override: Option<&str>,
        profile: &str,
        project_path: &Path,
    ) -> String {
        if let Some(name) = explicit_override.filter(|name| !name.is_empty()) {
            return name.to_string();
        }
        let registry = self.registry_snapshot().await;
        let tool = tool.to_string();
        with_resolved_config(profile, project_path, move |cfg| {
            crate::acp::pick_acp_agent_name(&registry, &cfg.session, &cfg.acp, &tool, None)
        })
        .await
        .unwrap_or_else(|| crate::session::config::DEFAULT_ACP_AGENT.to_string())
    }

    /// The registry-backed base `tool` inherits via `agent_detect_as`.
    pub async fn custom_agent_inherited_base(
        &self,
        tool: &str,
        profile: &str,
        project_path: &Path,
    ) -> Option<String> {
        let tool = tool.to_string();
        with_resolved_config(profile, project_path, move |cfg| {
            crate::acp::inherited_acp_base(&tool, &cfg.session.agent_detect_as)
        })
        .await
        .flatten()
    }

    /// True iff `tool` declares a valid `agent_acp_cmd` in its resolved config.
    pub async fn custom_agent_has_acp_cmd(
        &self,
        tool: &str,
        profile: &str,
        project_path: &Path,
    ) -> bool {
        let tool = tool.to_string();
        with_resolved_config(profile, project_path, move |cfg| {
            cfg.session
                .agent_acp_cmd
                .get(&tool)
                .is_some_and(|cmd| AgentSpec::from_acp_cmd(&tool, cmd).is_ok())
        })
        .await
        .unwrap_or(false)
    }

    /// The registry as of now: plugin agents follow installs, updates, grants and disables.
    pub async fn registry_snapshot(&self) -> AgentRegistry {
        AgentRegistry::with_defaults()
    }

    pub async fn registry_has_agent(&self, name: &str) -> bool {
        self.registry_snapshot().await.get(name).is_some()
    }

    /// True iff `name` is a valid structured-view switch target for this profile and project.
    pub async fn agent_is_valid_switch_target(
        &self,
        name: &str,
        profile: &str,
        project_path: &Path,
    ) -> bool {
        self.registry_has_agent(name).await
            || self
                .custom_agent_has_acp_cmd(name, profile, project_path)
                .await
            || self
                .custom_agent_inherited_base(name, profile, project_path)
                .await
                .is_some()
    }
}

/// The agent a session's prompts are classified as: its worker's registry key, or for a session
/// with no worker, the agent its next spawn picks.
#[derive(Debug, Clone)]
pub(crate) enum SessionAgent {
    Worker(String),
    Next {
        tool: String,
        explicit: Option<String>,
    },
}

/// The agent a turn was classified for and the profile that classified it.
#[derive(Debug, Clone)]
pub(crate) struct Classified {
    pub(crate) agent: String,
    pub(crate) profile: &'static crate::acp::agent_profiles::AgentProfile,
}

impl SessionAgent {
    /// The agent and its profile under resolved configuration, with any declared reset alias.
    pub(crate) fn classify_with(
        &self,
        registry: &AgentRegistry,
        session_config: &crate::session::config::SessionConfig,
        default_agent: &str,
    ) -> Classified {
        let agent = match self {
            Self::Worker(key) => key.clone(),
            Self::Next { tool, explicit } => {
                crate::acp::agent_registry::pick_acp_agent_name_with_default(
                    registry,
                    session_config,
                    default_agent,
                    tool,
                    explicit.as_deref(),
                )
            }
        };
        let profile = crate::acp::agent_profiles::resolve_with_config(&agent, session_config);
        Classified { agent, profile }
    }

    /// [`Self::classify_with`] for a session whose configuration resolves
    /// from `profile` and `project_path`. A built-in worker skips the configuration read.
    pub(crate) async fn classify(self, profile: &str, project_path: &Path) -> Classified {
        use crate::acp::agent_profiles::{is_builtin, resolve};
        let fallback = match &self {
            Self::Worker(key) if is_builtin(key) => {
                return Classified {
                    agent: key.clone(),
                    profile: resolve(key),
                }
            }
            Self::Worker(key) => Classified {
                agent: key.clone(),
                profile: resolve(key),
            },
            Self::Next { .. } => self.classify_with(
                &AgentRegistry::with_defaults(),
                &crate::session::config::SessionConfig::default(),
                crate::session::config::AcpConfig::default().resolved_default_agent(),
            ),
        };
        with_resolved_config(profile, project_path, move |cfg| {
            self.classify_with(
                &AgentRegistry::with_defaults(),
                &cfg.session,
                cfg.acp.resolved_default_agent(),
            )
        })
        .await
        .unwrap_or(fallback)
    }
}

/// Resolve the profile + repo config off the async runtime; `None` if the task panics.
async fn with_resolved_config<T: Send + 'static>(
    profile: &str,
    project_path: &Path,
    f: impl FnOnce(crate::session::config::Config) -> T + Send + 'static,
) -> Option<T> {
    let profile = profile.to_string();
    let project_path = project_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        f(resolve_config_with_repo_or_warn(&profile, &project_path))
    })
    .await
    .ok()
}

/// True when `command` names `binary`, by file name so absolute paths match.
fn command_matches_binary(command: &str, binary: &str) -> bool {
    command == binary
        || Path::new(command)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name == binary)
}

/// Command override from a persisted launch command; `None` keeps the registry default.
pub(crate) fn command_override_for_spawn(
    tool: &str,
    command: &str,
) -> Option<AgentCommandOverride> {
    let command = command.trim();
    (!command.is_empty()).then(|| AgentCommandOverride {
        logical_tool: tool.to_string(),
        command: command.to_string(),
    })
}

/// Overlay an instance command override onto a registry spec, keeping the
/// registry args after the override's own. Skipped unless the spec is the
/// logical tool's own built-in adapter binary.
pub(crate) fn apply_agent_command_override(
    selected_agent: &str,
    spec_from_registry: bool,
    ovr: &AgentCommandOverride,
    spec: &mut AgentSpec,
) -> Result<(), SupervisorError> {
    if !spec_from_registry || selected_agent != ovr.logical_tool {
        return Ok(());
    }
    // The tool's own contract names the adapter, so a takeover that hides it
    // from listings must not drop a persisted command.
    let Some(agent_def) = crate::agents::native_definition(&ovr.logical_tool) else {
        return Ok(());
    };
    if !command_matches_binary(&spec.command, agent_def.binary) {
        return Ok(());
    }
    let mut argv = shell_words::split(&ovr.command)
        .map_err(|e| SupervisorError::InvalidAgentCommand(format!("{e}")))?;
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Ok(());
    }
    spec.command = argv.remove(0);
    argv.append(&mut spec.args);
    spec.args = argv;
    Ok(())
}

/// The `(wrapper, base)` pair when an `agent_detect_as` wrapper launches its
/// base adapter instead of its own binary.
pub(super) fn wrapper_substitution_for(
    registry: &AgentRegistry,
    tool: &str,
    agent: &str,
    spec_from_registry: bool,
    agent_detect_as: &HashMap<String, String>,
) -> Option<(String, String)> {
    if !spec_from_registry || agent_detect_as.is_empty() {
        return None;
    }
    let inherited = |name: &str| crate::acp::inherited_acp_base(name, agent_detect_as);
    let tool_base = inherited(tool);
    let substituted = if agent == tool {
        // A built-in running itself is never a substitution.
        registry.get(tool).is_none().then_some((tool, tool_base))
    } else if tool_base.as_deref() == Some(agent) && registry.get(tool).is_none() {
        Some((tool, tool_base))
    } else if registry.get(agent).is_none() {
        let agent_base = inherited(agent);
        agent_base.is_some().then_some((agent, agent_base))
    } else {
        None
    };
    // A base of None is a terminal-only base, which resolution never substitutes.
    let (wrapper, Some(base)) = substituted? else {
        return None;
    };
    Some((wrapper.to_string(), base))
}

/// The `(target, native)` keys of a generation: the agent it was launched as and the adapter
/// it executes, which differ only for a wrapper that runs its base.
pub(super) fn launch_keys<'a>(
    agent: &'a str,
    substitution: &'a Option<(String, String)>,
) -> (&'a str, &'a str) {
    substitution
        .as_ref()
        .map_or((agent, agent), |(wrapper, base)| {
            (wrapper.as_str(), base.as_str())
        })
}

pub(super) fn log_wrapper_substitution(session_id: &str, tool: &str, wrapper: &str, base: &str) {
    warn!(
        target: "acp.supervisor",
        session = %session_id,
        tool = %tool,
        wrapper = %wrapper,
        base = %base,
        "agent_detect_as resolved this wrapper to its base for structured view; the wrapper binary will not be executed, so account, gateway, or env overrides it sets do not apply; set [session.agent_acp_cmd] to run the wrapper itself"
    );
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn spec(command: &str, args: &[&str]) -> AgentSpec {
        AgentSpec {
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            description: "test".into(),
            env_allowlist: None,
            plugin_env: None,
        }
    }

    #[test]
    fn command_override_applies_only_to_the_tools_own_registry_binary() {
        // (agent, from registry, spec command, spec args, override tool, override, want command, want args)
        type Case<'a> = (
            &'a str,
            bool,
            &'a str,
            &'a [&'a str],
            &'a str,
            &'a str,
            &'a str,
            &'a [&'a str],
        );
        let cases: [Case; 5] = [
            (
                "opencode",
                true,
                "opencode",
                &["acp"],
                "opencode",
                "opencode-plannotator",
                "opencode-plannotator",
                &["acp"],
            ),
            (
                "opencode",
                true,
                "opencode",
                &["acp"],
                "opencode",
                "opencode-plannotator --profile plan",
                "opencode-plannotator",
                &["--profile", "plan", "acp"],
            ),
            (
                "opencode",
                false,
                "opencode",
                &["acp"],
                "opencode",
                "opencode-plannotator",
                "opencode",
                &["acp"],
            ),
            (
                "claude",
                true,
                "claude-agent-acp",
                &[],
                "claude",
                "claude-wrapper",
                "claude-agent-acp",
                &[],
            ),
            (
                "aoe-agent",
                true,
                "aoe-agent",
                &[],
                "opencode",
                "opencode-plannotator",
                "aoe-agent",
                &[],
            ),
        ];
        for (agent, from_registry, command, args, tool, ovr, want_command, want_args) in cases {
            let mut s = spec(command, args);
            let ovr = AgentCommandOverride {
                logical_tool: tool.into(),
                command: ovr.into(),
            };
            apply_agent_command_override(agent, from_registry, &ovr, &mut s).unwrap();
            assert_eq!(
                (s.command.as_str(), s.args.as_slice()),
                (
                    want_command,
                    want_args
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .as_slice()
                ),
                "{agent} {ovr:?}"
            );
        }
    }

    /// A takeover hides the fallback from listings, but a structured session
    /// keeps the command it persisted over the host adapter that command names.
    #[test]
    #[serial_test::serial]
    fn a_takeover_keeps_a_structured_omp_command_over_the_host_adapter() {
        let temporary = tempfile::TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let overlay = || {
            let mut s = spec("omp", &["acp"]);
            let ovr = AgentCommandOverride {
                logical_tool: "omp".into(),
                command: "/opt/omp/bin/omp --verbose".into(),
            };
            apply_agent_command_override("omp", true, &ovr, &mut s).unwrap();
            (s.command, s.args)
        };
        let persisted = (
            "/opt/omp/bin/omp".to_string(),
            vec!["--verbose".to_string(), "acp".to_string()],
        );
        assert_eq!(overlay(), persisted, "the host adapter takes the command");

        crate::session::test_support::install_omp_takeover("omp-next");
        assert!(crate::agents::get_agent("omp").is_none());
        assert_eq!(
            overlay(),
            persisted,
            "a takeover must not drop a persisted command"
        );

        revoke_omp_takeover();
        assert!(crate::agents::get_agent("omp").is_some());
        assert_eq!(
            overlay(),
            persisted,
            "a revocation must keep the same overlay"
        );
    }

    fn revoke_omp_takeover() {
        let plugin = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.omp-cutover");
        std::fs::remove_dir_all(&plugin).unwrap();
        crate::session::update_config(|config| {
            config.plugins.remove("aoe.omp-cutover");
        })
        .unwrap();
        crate::plugin::reload_registry();
    }

    #[tokio::test]
    async fn resolve_agent_spec_honors_the_agent_allowlist() {
        let sup = Supervisor::new(VecSink::new());
        let mut cfg = crate::session::config::SessionConfig::default();
        cfg.agent_acp_cmd
            .insert("oc-superpowers".into(), "ocp run sp acp".into());
        cfg.agent_detect_as
            .insert("lenovo-claude".into(), "claude".into());
        // A declared Claude wrapper, as a structured fork requires, still
        // launches its own command rather than the base adapter.
        cfg.agent_acp_cmd
            .insert("claude-acct".into(), "/state/acct-acp.sh".into());
        for map in [&mut cfg.agent_detect_as, &mut cfg.agent_execution_as] {
            map.insert("claude-acct".into(), "claude".into());
        }

        #[derive(Debug)]
        enum Want {
            Registry,
            Custom(&'static str),
            NotAllowed,
            Unknown,
        }
        let cases = [
            (false, &[][..], "claude", Want::Registry),
            (false, &[][..], "oc-superpowers", Want::Custom("ocp")),
            (
                false,
                &[][..],
                "claude-acct",
                Want::Custom("/state/acct-acp.sh"),
            ),
            (false, &[][..], "lenovo-claude", Want::Registry),
            (false, &[][..], "no-such-agent", Want::Unknown),
            (true, &["claude"][..], "claude", Want::Registry),
            (true, &["claude"][..], "codex", Want::NotAllowed),
            (
                true,
                &["oc-superpowers"][..],
                "oc-superpowers",
                Want::Custom("ocp"),
            ),
            (true, &["claude"][..], "oc-superpowers", Want::NotAllowed),
            (
                true,
                &["lenovo-claude"][..],
                "lenovo-claude",
                Want::Registry,
            ),
            (true, &["claude"][..], "lenovo-claude", Want::NotAllowed),
            (true, &["claude"][..], "no-such-agent", Want::NotAllowed),
            (true, &[][..], "claude", Want::NotAllowed),
        ];
        for (restrict, allowed, name, want) in cases {
            let policy = AgentPolicy::for_test(restrict, allowed);
            let got = sup.resolve_agent_spec(&AgentRegistry::with_defaults(), name, &cfg, &policy);
            let label = format!("restrict={restrict} allowed={allowed:?} name={name:?}");
            match want {
                Want::Registry => {
                    let got = got.unwrap_or_else(|e| panic!("{label}: {e}"));
                    assert!(got.from_registry, "{label}: expected a registry spec");
                }
                Want::Custom(command) => {
                    let got = got.unwrap_or_else(|e| panic!("{label}: {e}"));
                    assert!(!got.from_registry, "{label}: expected a custom spec");
                    assert_eq!(got.spec.command, command, "{label}");
                }
                Want::NotAllowed => assert!(
                    matches!(got, Err(SupervisorError::AgentNotAllowed(ref n)) if n == name),
                    "{label}: expected AgentNotAllowed, got {got:?}"
                ),
                Want::Unknown => assert!(
                    matches!(got, Err(SupervisorError::UnknownAgent(_))),
                    "{label}: expected UnknownAgent, got {got:?}"
                ),
            }
        }
    }

    #[test]
    fn wrapper_substitution_is_reported_only_when_a_wrapper_runs_its_base() {
        let registry = AgentRegistry::with_defaults();
        let map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let detect_as = map(&[
            ("claude-personal", "claude"),
            ("codex-personal", "codex"),
            ("kimi-personal", "kimi"),
        ]);
        // (tool, agent, expected wrapper and base)
        for (tool, agent, want) in [
            ("claude-personal", "claude", ("claude-personal", "claude")),
            (
                "codex-personal",
                "codex-personal",
                ("codex-personal", "codex"),
            ),
            ("plain-tool", "kimi-personal", ("kimi-personal", "kimi")),
        ] {
            let got = wrapper_substitution_for(&registry, tool, agent, true, &detect_as);
            assert_eq!(
                got.as_ref().map(|(w, b)| (w.as_str(), b.as_str())),
                Some(want),
                "{tool:?} -> {agent:?}"
            );
        }

        let mapped_builtin = map(&[("claude", "codex")]);
        let silent = [
            ("claude", "claude", true, detect_as.clone()),
            ("claude", "claude", true, mapped_builtin.clone()),
            ("claude", "claude", true, map(&[("claude", "claude")])),
            ("claude", "codex", true, mapped_builtin),
            ("plain-tool", "codex", true, map(&[("codex", "claude")])),
            (
                "claude-personal",
                "claude-personal",
                true,
                map(&[("claude-personal", "cursor")]),
            ),
            ("claude-personal", "codex", true, detect_as.clone()),
            ("claude-personal", "claude-personal", false, detect_as),
            ("plain-tool", "aoe-agent", true, HashMap::new()),
        ];
        for (tool, agent, from_registry, detect_as) in silent {
            assert_eq!(
                wrapper_substitution_for(&registry, tool, agent, from_registry, &detect_as),
                None,
                "{tool} -> {agent} ({from_registry}, {detect_as:?})"
            );
        }
    }

    #[test]
    fn the_executing_adapter_decides_credential_reference_support() {
        let registry = AgentRegistry::with_defaults();
        let map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        // (agent, spec from registry, detect-as, expected executing adapter, expands refs)
        for (agent, from_registry, detect_as, native, expands) in [
            (
                "work-claude",
                true,
                map(&[("work-claude", "claude")]),
                "claude",
                true,
            ),
            (
                "work-claude",
                true,
                map(&[("work-claude", "codex")]),
                "codex",
                false,
            ),
            (
                "work-claude",
                false,
                map(&[("work-claude", "claude")]),
                "work-claude",
                false,
            ),
            ("claude", true, map(&[("claude", "codex")]), "claude", true),
            ("work-claude", true, HashMap::new(), "work-claude", false),
        ] {
            let substitution =
                wrapper_substitution_for(&registry, agent, agent, from_registry, &detect_as);
            let (target, got) = launch_keys(agent, &substitution);
            assert_eq!(target, agent, "{agent} {detect_as:?}");
            assert_eq!(got, native, "{agent} {detect_as:?}");
            assert_eq!(
                crate::acp::agent_profiles::resolve(got).expands_mcp_env_refs,
                expands,
                "{agent} {detect_as:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unregistered_tool_falls_back_to_the_configured_default_agent() {
        let (_home, tmp) = isolate_home();
        let cfg_path = crate::session::get_app_dir().unwrap().join("config.toml");
        let sup = Supervisor::new(VecSink::new());

        // (configured acp.default_agent, tool, expected agent)
        let cases = [
            (None, "plain-tool", "claude-code"),
            (None, "claude", "claude"),
            (Some("codex"), "opencode", "opencode"),
            (Some("codex"), "plain-tool", "codex"),
            (Some("codex"), "claude", "claude"),
            (Some("   "), "plain-tool", "claude-code"),
        ];
        for (configured, tool, expected) in cases {
            let body = configured
                .map(|agent| format!("[acp]\ndefault_agent = \"{agent}\"\n"))
                .unwrap_or_default();
            std::fs::write(&cfg_path, body).unwrap();
            let got = sup.pick_agent_for_tool(tool, None, "", tmp.path()).await;
            assert_eq!(got, expected, "default={configured:?} tool={tool}");
        }

        // A wrapper's own acp cmd wins over the base it is declared to run.
        std::fs::write(
            &cfg_path,
            "[session.agent_acp_cmd]\nclaude-acct = \"/state/acct-acp.sh\"\n\
             [session.agent_detect_as]\nclaude-acct = \"claude\"\n",
        )
        .unwrap();
        assert_eq!(
            sup.pick_agent_for_tool("claude-acct", None, "", tmp.path())
                .await,
            "claude-acct"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn spawn_path_emits_the_wrapper_warning() {
        let (_home, tmp) = isolate_home();
        let logs = crate::session::test_support::LogCapture::start();
        let sup = Supervisor::new(VecSink::new());
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("config.toml"),
            "\n[session.agent_detect_as]\nclaude-personal = \"claude\"\n",
        )
        .unwrap();

        let mut req = spawn_request("s-wire");
        req.agent = "claude-personal".into();
        req.tool = "claude-personal".into();
        req.cwd = tmp.path().join("does-not-exist");
        assert!(
            sup.spawn(
                req,
                crate::process::worker_registry::ResumeAuthority::Explicit
            )
            .await
            .is_err(),
            "launch into a missing working directory must fail"
        );
        let logs = logs.contents();
        assert!(
            logs.contains("s-wire") && logs.contains("will not be executed"),
            "spawn path must emit the wrapper warning before the launch fails"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn agent_is_valid_switch_target_uses_the_profile_config() {
        let (_home, tmp) = isolate_home();
        let sup = Supervisor::new(VecSink::new());
        let write = |path: std::path::PathBuf, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        write(
            crate::session::get_app_dir().unwrap().join("config.toml"),
            r#"
[session.agent_acp_cmd]
cursor-acp-bridge = "agent acp"
broken = ""

[session.agent_detect_as]
lenovo-claude = "claude"
my-cursor = "cursor"
"#,
        );
        write(
            crate::session::get_profile_dir_path("cursor")
                .unwrap()
                .join("config.toml"),
            "[session.agent_acp_cmd]\nprofile-bridge = \"agent acp\"\n",
        );

        let cases = [
            ("claude", "", true),
            ("cursor-acp-bridge", "", true),
            ("unknown-agent", "", false),
            ("broken", "", false),
            ("lenovo-claude", "", true),
            // A terminal-only base has no ACP adapter.
            ("my-cursor", "", false),
            ("profile-bridge", "cursor", true),
            ("profile-bridge", "other", false),
        ];
        for (name, profile, expected) in cases {
            let got = sup
                .agent_is_valid_switch_target(name, profile, tmp.path())
                .await;
            assert_eq!(got, expected, "{name:?} in profile {profile:?}");
        }
    }
}
