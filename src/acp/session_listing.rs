//! Native sessions an ACP agent can list, for the import picker. The list spawn runs on the host
//! with the same `[environment]` and before_session env as a session spawn, so it reads the store
//! a later `session/load` will use. A plugin's proxy is not started: it may not move that store.

use crate::acp::acp_client::{list_native_sessions, ListSessionsError, SpawnConfig};
use crate::acp::resolved_agent::{AcpAgentSource, ResolvedAcpAgent};
use crate::acp::AgentRegistry;
use crate::session::import::{ImportableList, Owned};

pub async fn list_agent_sessions(
    agent: &str,
    profile: &str,
    owned: &Owned,
) -> Result<ImportableList, ListSessionsError> {
    let row = listable_row(&AgentRegistry::with_defaults(), agent)?;
    // A pinned adapter is checked at spawn, against the profile's launch environment.
    if row.spec.adapter_ref().is_none() && !crate::acp::command_lookup::command_present(&row.spec) {
        return Err(ListSessionsError::NotInstalled);
    }
    let profile_owned = profile.to_string();
    let cfg = tokio::task::spawn_blocking(move || {
        crate::session::config::profile_config::resolve_config_or_warn(&profile_owned)
    })
    .await
    .map_err(|e| ListSessionsError::Failed(format!("config load task failed: {e}")))?;
    list_from_row(agent, row, &cfg, profile, owned).await
}

/// The row whose adapter to list from, unless it refuses to launch.
fn listable_row(
    registry: &AgentRegistry,
    agent: &str,
) -> Result<ResolvedAcpAgent, ListSessionsError> {
    let row = registry
        .resolved(agent)
        .ok_or(ListSessionsError::UnknownAgent)?;
    if row.unavailable.is_some() {
        return Err(ListSessionsError::Unsupported);
    }
    Ok(row.clone())
}

async fn list_from_row(
    agent: &str,
    row: ResolvedAcpAgent,
    cfg: &crate::session::Config,
    profile: &str,
    owned: &Owned,
) -> Result<ImportableList, ListSessionsError> {
    let mut spec = row.spec.clone();
    if spec.command.contains("${aoe_data_dir}") {
        let data_dir = crate::session::get_app_dir()
            .map_err(|e| ListSessionsError::Failed(format!("app dir: {e}")))?;
        spec.command = spec
            .command
            .replace("${aoe_data_dir}", &data_dir.to_string_lossy());
    }
    let admitted = (row.source != AcpAgentSource::Builtin).then(|| Box::new(row));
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
        adapter_compat: None,
        admitted,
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
        install_zeta_acp_plugin("");
        let row = listable_row(&AgentRegistry::with_defaults(), "zeta").unwrap();
        assert!(row.proxy.is_some());

        let list = list_agent_sessions("zeta", "", &Owned::default())
            .await
            .unwrap();
        assert_eq!(list.sessions.len(), 1);

        install_agent_plugin(
            "aoe.zeta",
            "id = \"aoe.zeta\"\nname = \"Zeta\"\nversion = \"1.0.0\"\napi_version = 37\n",
        );
        let cfg = crate::session::Config::default();
        let gone = list_from_row("zeta", row, &cfg, "", &Owned::default()).await;
        assert!(gone.unwrap_err().to_string().contains("plugin changed"));
    }

    /// Lists one session: `$PI_ACP_PI_COMMAND` in `$PI_CODING_AGENT_DIR`.
    const LIST_ENV_STUB: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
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
        let list = list_from_row("pi", row, &cfg, "", &Owned::default())
            .await
            .unwrap();
        assert_eq!(list.sessions[0].session_id, "pi-wrapper");
        assert_eq!(list.sessions[0].cwd, "/stores/pi");
    }
}
