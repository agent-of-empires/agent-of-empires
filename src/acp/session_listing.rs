//! Native sessions an ACP agent can list, for the import picker. The list spawn runs on the host
//! with the same `[environment]` and before_session env as a session spawn, so it reads the store
//! a later `session/load` will use. A plugin's proxy is not started: it may not move that store.

use crate::acp::acp_client::{list_native_sessions, ListSessionsError, SpawnConfig};
use crate::acp::resolved_agent::{AcpAgentSource, ResolvedAcpAgent};
use crate::acp::AgentRegistry;
use crate::session::import::{ImportableList, Owned};

/// What an import being created adds to its profile's settings.
pub struct ImportLaunch {
    pub project: std::path::PathBuf,
    pub command_override: String,
}

/// Refuses a plugin agent whose launch would not run the adapter listed from, since another
/// adapter can use another store. The launch is `import`'s, or the profile's own for the picker.
pub async fn list_agent_sessions(
    agent: &str,
    profile: &str,
    import: Option<ImportLaunch>,
    owned: &Owned,
    accepted: Option<&(
        crate::session::initial_launch::Acceptance,
        std::sync::Arc<crate::plugin::PluginRegistry>,
    )>,
) -> Result<ImportableList, ListSessionsError> {
    let profile_owned = profile.to_string();
    let (cfg, launch_cfg, command_override) = tokio::task::spawn_blocking(move || {
        use crate::session::config::{profile_config, repo_config};
        let cfg = profile_config::resolve_config_or_warn(&profile_owned);
        let Some(import) = import else {
            return (cfg, None, String::new());
        };
        let launch_cfg =
            repo_config::resolve_config_with_repo_or_warn(&profile_owned, &import.project);
        (cfg, Some(launch_cfg), import.command_override)
    })
    .await
    .map_err(|e| ListSessionsError::Failed(format!("config load task failed: {e}")))?;
    // A create resolves its adapter only from the setup it was accepted under.
    let registry = match accepted {
        Some((_, plugins)) => AgentRegistry::with_snapshot(plugins),
        None => AgentRegistry::with_defaults(),
    };
    let row = listable_row(&registry, agent)?;
    let launch_cfg = launch_cfg.as_ref().unwrap_or(&cfg);
    let winner = launching_row(&registry, row, agent, launch_cfg, &command_override)
        .ok_or(ListSessionsError::OtherAdapter)?;
    // A pinned adapter is checked at spawn, against the profile's launch environment.
    if winner.spec.adapter_ref().is_none()
        && !crate::acp::command_lookup::command_present(&winner.spec)
    {
        return Err(ListSessionsError::NotInstalled);
    }
    let acceptance = accepted.map(|(acceptance, _)| acceptance.clone());
    let list = list_from_row(agent, winner, &cfg, profile, owned, acceptance).await?;
    // A plugin updated while its adapter answered may launch another one.
    if winner.source != AcpAgentSource::Builtin {
        let current = AgentRegistry::with_defaults();
        if current.resolved(agent) != Some(winner)
            || launching_row(&current, winner, agent, launch_cfg, &command_override).is_none()
        {
            return Err(ListSessionsError::PluginChanged);
        }
    }
    Ok(list)
}

/// The row a session of `tool` launches, if it is the listed row with its own command.
/// Built-in rows retain their existing listing behavior.
fn launching_row<'a>(
    registry: &'a AgentRegistry,
    row: &'a ResolvedAcpAgent,
    tool: &str,
    cfg: &crate::session::Config,
    command_override: &str,
) -> Option<&'a ResolvedAcpAgent> {
    use crate::acp::supervisor::{apply_agent_command_override, command_override_for_spawn};
    if row.source == AcpAgentSource::Builtin {
        return Some(row);
    }
    let picked = crate::acp::pick_acp_agent_name(registry, &cfg.session, &cfg.acp, tool, None);
    let winner = registry.launched_row(&picked, &cfg.session)?;
    if winner != row {
        return None;
    }
    let configured_command;
    let command = match command_override.trim() {
        "" => {
            configured_command = cfg.session.resolve_tool_command(tool);
            configured_command.as_str()
        }
        command => command,
    };
    let Some(command) = command_override_for_spawn(tool, command) else {
        return Some(winner);
    };
    let mut spec = winner.spec.clone();
    (apply_agent_command_override(&picked, true, &command, &mut spec).is_ok()
        && spec == winner.spec)
        .then_some(winner)
}

/// The row whose adapter to list from, unless it refuses to launch.
fn listable_row<'a>(
    registry: &'a AgentRegistry,
    agent: &str,
) -> Result<&'a ResolvedAcpAgent, ListSessionsError> {
    let row = registry
        .resolved(agent)
        .ok_or(ListSessionsError::UnknownAgent)?;
    if row.unavailable.is_some() {
        return Err(ListSessionsError::Unsupported);
    }
    Ok(row)
}

async fn list_from_row(
    agent: &str,
    row: &ResolvedAcpAgent,
    cfg: &crate::session::Config,
    profile: &str,
    owned: &Owned,
    initial_acceptance: Option<crate::session::initial_launch::Acceptance>,
) -> Result<ImportableList, ListSessionsError> {
    let mut spec = row.spec.clone();
    if spec.command.contains("${aoe_data_dir}") {
        let data_dir = crate::session::get_app_dir()
            .map_err(|e| ListSessionsError::Failed(format!("app dir: {e}")))?;
        spec.command = spec
            .command
            .replace("${aoe_data_dir}", &data_dir.to_string_lossy());
    }
    // Apply the launch's winning plugin proxy policy without starting the proxy itself.
    let plugin = (row.source != AcpAgentSource::Builtin).then_some(row);
    let adapter_compat = plugin
        .and_then(|row| row.proxy.as_ref())
        .and_then(|proxy| proxy.adapter.clone());
    let admitted = plugin.map(|row| Box::new(row.clone()));
    // `session/list` touches no cwd; the spawn only needs an existing one.
    let tmp = tempfile::tempdir().map_err(|e| ListSessionsError::Failed(e.to_string()))?;
    let (base_host_environment, host_environment) = crate::acp::supervisor::host_spawn_environment(
        cfg,
        &format!("__list__{agent}"),
        agent,
        profile.to_string(),
        tmp.path().to_path_buf(),
        None,
    )
    .await
    .map_err(|e| ListSessionsError::Failed(e.to_string()))?;
    let config = SpawnConfig {
        launch_lease: None,
        initial_acceptance,
        wrapper_substitution: None,
        agent_key: agent.to_string(),
        tool: agent.to_string(),
        spec,
        cwd: tmp.path().to_path_buf(),
        config_path: tmp.path().to_path_buf(),
        additional_dirs: Vec::new(),
        provider_env: Vec::new(),
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        host_environment,
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: Some(profile.to_string()),
        mcp_servers: Vec::new(),
        seed_history_replay: false,
        require_load: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        generation: 0,
        artifact_dir: None,
        proxy: None,
        degraded: None,
        execution: None,
        adapter_compat,
        admitted,
        transcript_cli_agent: None,
        command_override: None,
        claude_store_pin: None,
        base_host_environment,
    };
    list_native_sessions(config, owned).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::acp::acp_client::{ProxyFailurePolicy, ProxySpec};

    #[test]
    fn a_proxied_row_lists_and_a_refusing_one_does_not() {
        let mut registry = AgentRegistry::with_snapshot(
            &crate::plugin::PluginRegistry::from_test_plugins(Vec::new()),
        );
        assert!(matches!(
            listable_row(&registry, "no-such-agent"),
            Err(ListSessionsError::UnknownAgent)
        ));
        registry.agents.get_mut("codex").unwrap().proxy = Some(ProxySpec {
            plugin_id: "p".into(),
            command: "/bin/proxy".into(),
            args: Vec::new(),
            failure_policy: ProxyFailurePolicy::Refuse,
            display_name: "P".into(),
            compat: Default::default(),
            adapter: None,
            bundled: None,
        });
        assert!(listable_row(&registry, "codex").is_ok());
        registry.agents.get_mut("codex").unwrap().unavailable = Some("its takeover refuses".into());
        assert!(matches!(
            listable_row(&registry, "codex"),
            Err(ListSessionsError::Unsupported)
        ));
    }

    #[test]
    fn a_plugin_row_lists_only_when_a_session_would_run_its_adapter() {
        let mut registry = AgentRegistry::with_snapshot(
            &crate::plugin::PluginRegistry::from_test_plugins(Vec::new()),
        );
        registry.agents.get_mut("omp").unwrap().source = AcpAgentSource::Plugin {
            plugin_id: "aoe.omp".into(),
        };
        let row = registry.resolved("omp").unwrap();
        for (settings, command_override, runs) in [
            ("", "", true),
            ("", "omp", true),
            ("", "omp --profile other", false),
            ("agent_acp_cmd = { omp = \"my-omp acp\" }", "", false),
            ("agent_detect_as = { omp = \"codex\" }", "", false),
            ("agent_command_override = { omp = \"/opt/omp\" }", "", false),
            (
                "agent_command_override = { omp = \"/opt/omp\" }",
                "omp",
                true,
            ),
        ] {
            let cfg = crate::session::Config {
                session: toml::from_str(settings).unwrap(),
                ..Default::default()
            };
            assert_eq!(
                launching_row(&registry, row, "omp", &cfg, command_override).is_some(),
                runs,
                "{settings} {command_override}"
            );
        }
    }

    /// The fixture's proxy is an empty file, so a list that started it would fail.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_proxied_plugin_agent_lists_from_its_adapter_while_its_plugin_stands() {
        use crate::session::test_support::{install_agent_plugin, install_zeta_acp_plugin};
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("path-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let adapter = bin.join("zeta");
        std::fs::write(&adapter, LIST_ENV_STUB).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&adapter, executable).unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let _env = crate::session::test_support::isolate_home(dir.path()).and_set("PATH", path);
        let owned = Owned::default();
        const COMPAT: &str = "\n[agent_integrations.acp.compat]\nexpected_agent_name = \"zeta\"\n";
        install_zeta_acp_plugin(&format!("{COMPAT}min_version = \"2.0.0\"\n"));
        let error = list_agent_sessions("zeta", "", None, &owned, None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("needs 2.0.0 or newer"),
            "{error}"
        );

        install_zeta_acp_plugin(COMPAT);
        let registry = AgentRegistry::with_defaults();
        let row = listable_row(&registry, "zeta").unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".agent-of-empires")).unwrap();
        let import = || {
            Some(ImportLaunch {
                project: project.clone(),
                command_override: String::new(),
            })
        };
        for launch in [None, import()] {
            let list = list_agent_sessions("zeta", "", launch, &owned, None)
                .await
                .unwrap();
            let [session] = list.sessions.as_slice() else {
                panic!("expected one session from the plugin adapter");
            };
            assert!(session.conversation_binding.is_none());
        }
        std::fs::write(
            project.join(".agent-of-empires/config.toml"),
            "[session]\nagent_detect_as = { zeta = \"codex\" }\n",
        )
        .unwrap();
        assert!(matches!(
            list_agent_sessions("zeta", "", import(), &owned, None).await,
            Err(ListSessionsError::OtherAdapter)
        ));

        // The adapter answers only after its plugin dropped the agent.
        let (hold, listing) = (
            adapter.with_extension("hold"),
            adapter.with_extension("listing"),
        );
        std::fs::write(&hold, "").unwrap();
        let replace = async {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !listing.exists() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(listing.exists(), "the adapter was never asked to list");
            install_agent_plugin(
                "aoe.zeta",
                "id = \"aoe.zeta\"\nname = \"Zeta\"\nversion = \"1.0.0\"\napi_version = 37\n",
            );
            std::fs::remove_file(&hold).unwrap();
        };
        let (listed, ()) =
            tokio::join!(list_agent_sessions("zeta", "", None, &owned, None), replace);
        assert!(matches!(listed, Err(ListSessionsError::PluginChanged)));

        let cfg = crate::session::Config::default();
        let gone = list_from_row("zeta", row, &cfg, "", &owned, None).await;
        assert!(matches!(gone, Err(ListSessionsError::PluginChanged)));
    }

    /// Lists one session: `$PI_ACP_PI_COMMAND` in `$PI_CODING_AGENT_DIR`. While `<script>.hold`
    /// exists it creates `<script>.listing` and waits.
    const LIST_ENV_STUB: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentInfo":{"name":"zeta","version":"1.0.0"},"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
      while [ -e "$0.hold" ]; do : > "$0.listing"; sleep 0.02; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessions":[{"sessionId":"%s","cwd":"%s"}]}}\n' "$id" "${PI_ACP_PI_COMMAND:-s}" "${PI_CODING_AGENT_DIR:-/p}" ;;
  esac
done
"#;

    #[tokio::test]
    async fn list_spawn_sees_configured_host_environment() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(&script, LIST_ENV_STUB).unwrap();
        let script = script.to_string_lossy();
        let row = ResolvedAcpAgent::builtin("pi", "/bin/sh", &[&script], "list env stub");
        let cfg = crate::session::Config {
            environment: vec![
                "PI_CODING_AGENT_DIR=/stores/pi".into(),
                "PI_ACP_PI_COMMAND=pi-wrapper".into(),
            ],
            ..Default::default()
        };
        let list = list_from_row("pi", &row, &cfg, "", &Owned::default(), None)
            .await
            .unwrap();
        assert_eq!(list.sessions[0].session_id, "pi-wrapper");
        assert_eq!(list.sessions[0].cwd, "/stores/pi");
    }
}
