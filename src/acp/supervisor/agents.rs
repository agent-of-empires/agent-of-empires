//! Agent resolution: which registry or custom spec a session launches.

use std::collections::HashMap;
use std::path::Path;

use tracing::warn;

use super::{AgentCommandOverride, BroadcastSink, Supervisor, SupervisorError};
use crate::acp::agent_policy::AgentPolicy;
use crate::acp::agent_registry::{AgentRegistry, AgentSpec, SpawnSpec};
use crate::session::config::repo_config::resolve_config_with_repo_or_warn;

fn missing_agent(name: &str) -> SupervisorError {
    if name.trim() == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT {
        SupervisorError::AgentRetired(name.trim().into())
    } else {
        SupervisorError::UnknownAgent(name.into())
    }
}

impl<S: BroadcastSink> Supervisor<S> {
    /// The registry row a session launches as `name`, by the precedence of
    /// [`AgentRegistry::resolve_spec`]. A custom command is refused: aoe can't install it.
    pub async fn resolve_agent(
        &self,
        name: &str,
        profile: &str,
        project_path: &Path,
    ) -> Result<AgentSpec, SupervisorError> {
        let registry = self.registry_snapshot().await;
        let agent = name.to_string();
        let launch = with_resolved_config(profile, project_path, move |cfg| {
            registry.resolve_spec(&agent, &cfg.session)
        })
        .await
        .unwrap_or(Ok(None))?
        .ok_or_else(|| missing_agent(name))?;
        if !launch.from_registry {
            return Err(SupervisorError::InvalidAgentCommand(
                "session.agent_acp_cmd sets its command, which aoe does not install".into(),
            ));
        }
        Ok(launch.spec)
    }

    /// The registry row a spawn of `name` would run now.
    pub(super) async fn launched_row(
        &self,
        name: &str,
        profile: &str,
        project_path: &Path,
    ) -> Option<crate::acp::resolved_agent::ResolvedAcpAgent> {
        let registry = self.registry_snapshot().await;
        let agent = name.to_string();
        with_resolved_config(profile, project_path, move |cfg| {
            registry.launched_row(&agent, &cfg.session).cloned()
        })
        .await
        .flatten()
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
pub enum SessionAgent {
    Worker(String),
    Next {
        tool: String,
        explicit: Option<String>,
    },
}

/// The agent a turn was classified for and the execution that classified it.
#[derive(Debug, Clone)]
pub struct Classified {
    pub agent: String,
    pub execution: crate::acp::agent_profiles::Execution,
}

impl Classified {
    /// This pin with [`crate::acp::agent_profiles::live_execution`] applied under the session's
    /// configuration from `profile` and `project_path`. A built-in agent skips the read.
    pub async fn live(self, profile: &str, project_path: &Path) -> Classified {
        if crate::acp::agent_profiles::is_builtin(&self.agent) {
            return self;
        }
        let fallback = self.clone();
        with_resolved_config(profile, project_path, move |cfg| Classified {
            execution: crate::acp::agent_profiles::live_execution(
                self.execution,
                &cfg.session,
                &self.agent,
            ),
            agent: self.agent,
        })
        .await
        .unwrap_or(fallback)
    }

    /// The execution for a plugin's message: only an alias core drives for the agent resets.
    pub async fn for_plugin_message(
        self,
        profile: &str,
        project_path: &Path,
    ) -> crate::acp::agent_profiles::Execution {
        let fallback = self
            .execution
            .clone()
            .resets_only_as(&crate::acp::agent_profiles::resolve(&self.agent).execution);
        with_resolved_config(profile, project_path, move |cfg| {
            let core = &crate::acp::agent_profiles::resolve_with_config(&self.agent, &cfg.session)
                .execution;
            self.execution.resets_only_as(core)
        })
        .await
        .unwrap_or(fallback)
    }
}

impl SessionAgent {
    /// The agent and its execution under resolved configuration, with any declared reset alias.
    pub fn classify_with(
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
        let execution =
            crate::acp::agent_profiles::resolve_session(registry, session_config, &agent).execution;
        Classified { agent, execution }
    }

    /// [`Self::classify_with`] for a session whose configuration resolves
    /// from `profile` and `project_path`. A worker on a built-in row skips the configuration read.
    pub async fn classify(self, profile: &str, project_path: &Path) -> Classified {
        let registry = AgentRegistry::with_defaults();
        let fallback = match &self {
            Self::Worker(key) if registry.builtin_row(key).is_some() => {
                return Classified {
                    agent: key.clone(),
                    execution: crate::acp::agent_profiles::resolve(key).execution.clone(),
                }
            }
            Self::Worker(key) => Classified {
                agent: key.clone(),
                execution: crate::acp::agent_profiles::resolve_session(
                    &registry,
                    &crate::session::config::SessionConfig::default(),
                    key,
                )
                .execution,
            },
            Self::Next { .. } => self.classify_with(
                &registry,
                &crate::session::config::SessionConfig::default(),
                crate::session::config::AcpConfig::default().resolved_default_agent(),
            ),
        };
        with_resolved_config(profile, project_path, move |cfg| {
            self.classify_with(&registry, &cfg.session, cfg.acp.resolved_default_agent())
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
pub fn command_override_for_spawn(tool: &str, command: &str) -> Option<AgentCommandOverride> {
    let command = command.trim();
    (!command.is_empty()).then(|| AgentCommandOverride {
        logical_tool: tool.to_string(),
        command: command.to_string(),
    })
}

/// Overlay an instance command override onto a registry spec, keeping the
/// registry args after the override's own. Skipped unless the spec is the
/// logical tool's own built-in adapter binary.
pub fn apply_agent_command_override(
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

/// Resolve `name` against `registry` and the session's config, see
/// [`AgentRegistry::resolve_spec`].
pub(super) fn resolve_agent_spec(
    registry: &AgentRegistry,
    name: &str,
    config: &crate::session::config::SessionConfig,
    policy: &AgentPolicy,
) -> Result<SpawnSpec, SupervisorError> {
    if !policy.allows(name) {
        return Err(SupervisorError::AgentNotAllowed(name.into()));
    }
    registry
        .resolve_spec(name, config)?
        .ok_or_else(|| missing_agent(name))
}

/// The command preparation every launch spec gets: the instance override, then
/// `${aoe_data_dir}` expanded.
pub(super) fn prepare_agent_command(
    selected_agent: &str,
    spec_from_registry: bool,
    ovr: Option<&AgentCommandOverride>,
    spec: &mut AgentSpec,
) -> Result<(), SupervisorError> {
    if let Some(ovr) = ovr {
        apply_agent_command_override(selected_agent, spec_from_registry, ovr, spec)?;
    }
    if spec.command.contains("${aoe_data_dir}") {
        if let Ok(data_dir) = crate::session::get_app_dir() {
            spec.command = spec
                .command
                .replace("${aoe_data_dir}", &data_dir.to_string_lossy());
        }
    }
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
    use super::*;

    fn spec(command: &str, args: &[&str]) -> AgentSpec {
        AgentSpec {
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            description: "test".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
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
            let got = resolve_agent_spec(&AgentRegistry::with_defaults(), name, &cfg, &policy);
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
}
