//! Native sessions a built-in ACP agent can list, for the import picker. The list spawn runs on
//! the host with the same `[environment]` and before_session env as a session spawn, so it reads
//! the store a later `session/load` will use.

use crate::acp::acp_client::{list_native_sessions, ListSessionsError, SpawnConfig};
use crate::acp::{AgentRegistry, AgentSpec};
use crate::session::import::{ImportableList, Owned};

pub async fn list_agent_sessions(
    agent: &str,
    profile: &str,
    owned: &Owned,
) -> Result<ImportableList, ListSessionsError> {
    let mut spec = in_proc_spec(&AgentRegistry::with_defaults(), agent)?;
    // A pinned adapter is checked at spawn, against the profile's launch environment.
    if !crate::acp::adapters::is_bundled(&spec.command)
        && !crate::acp::command_lookup::command_present(&spec.command)
    {
        return Err(ListSessionsError::NotInstalled);
    }
    if spec.command.contains("${aoe_data_dir}") {
        let data_dir = crate::session::get_app_dir()
            .map_err(|e| ListSessionsError::Failed(format!("app dir: {e}")))?;
        spec.command = spec
            .command
            .replace("${aoe_data_dir}", &data_dir.to_string_lossy());
    }
    let profile_owned = profile.to_string();
    let cfg = tokio::task::spawn_blocking(move || {
        crate::session::config::profile_config::resolve_config_or_warn(&profile_owned)
    })
    .await
    .map_err(|e| ListSessionsError::Failed(format!("config load task failed: {e}")))?;
    list_with_spec(agent, spec, &cfg, profile, owned).await
}

/// The adapter spec to list from. A row behind a proxy is unsupported: the in-proc list spawn
/// has no proxy, so it would read the direct adapter's store.
fn in_proc_spec(registry: &AgentRegistry, agent: &str) -> Result<AgentSpec, ListSessionsError> {
    let row = registry
        .resolved(agent)
        .ok_or(ListSessionsError::UnknownAgent)?;
    if row.proxy.is_some() {
        return Err(ListSessionsError::Unsupported);
    }
    Ok(row.spec.clone())
}

async fn list_with_spec(
    agent: &str,
    spec: AgentSpec,
    cfg: &crate::session::Config,
    profile: &str,
    owned: &Owned,
) -> Result<ImportableList, ListSessionsError> {
    // `session/list` touches no cwd; the spawn only needs an existing one.
    let tmp = tempfile::tempdir().map_err(|e| ListSessionsError::Failed(e.to_string()))?;
    let (base_host_environment, host_environment) = crate::acp::supervisor::host_spawn_environment(
        cfg,
        &format!("__list__{agent}"),
        agent,
        profile.to_string(),
        tmp.path().to_path_buf(),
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
        prior_conversation: false,
        generation: 0,
        artifact_dir: None,
        proxy: None,
        degraded: None,
        adapter_compat: None,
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
    fn proxy_row_is_unsupported_for_listing() {
        let mut registry = AgentRegistry::with_snapshot(
            &crate::plugin::PluginRegistry::from_test_plugins(Vec::new()),
        );
        assert!(in_proc_spec(&registry, "codex").is_ok());
        assert!(matches!(
            in_proc_spec(&registry, "no-such-agent"),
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
        });
        assert!(matches!(
            in_proc_spec(&registry, "codex"),
            Err(ListSessionsError::Unsupported)
        ));
    }

    /// A CLI only the profile supplies passes the pinned-adapter check; with automatic
    /// installs off, the listing then names the missing install instead of NotInstalled.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pinned_adapter_is_checked_against_the_profiles_environment() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let _env = crate::session::test_support::isolate_home(dir.path()).and_set("PATH", &empty);
        let _unset =
            crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR", "CODEX_PATH"]);
        let _fixed = crate::acp::acp_client::skip_fixed_search_dirs();
        let codex = dir.path().join("codex");
        std::fs::write(&codex, "#!/bin/sh\n").unwrap();
        crate::session::config::update_config(|config| {
            config.acp.auto_install_adapters = false;
            config.environment = vec![format!("CODEX_PATH={}", codex.display())];
        })
        .unwrap();
        let error = list_agent_sessions("codex", "", &Owned::default())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ListSessionsError::Failed(message) if message.contains("auto_install_adapters")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn list_spawn_sees_configured_host_environment() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessions":[{"sessionId":"%s","cwd":"%s"}]}}\n' "$id" "$PI_ACP_PI_COMMAND" "$PI_CODING_AGENT_DIR" ;;
  esac
done
"#,
        )
        .unwrap();
        let spec = AgentSpec {
            command: "/bin/sh".into(),
            args: vec![script.to_string_lossy().into_owned()],
            description: "list env stub".into(),
            env_allowlist: None,
            plugin_env: None,
        };
        let cfg = crate::session::Config {
            environment: vec![
                "PI_CODING_AGENT_DIR=/stores/pi".into(),
                "PI_ACP_PI_COMMAND=pi-wrapper".into(),
            ],
            ..Default::default()
        };
        let list = list_with_spec("pi", spec, &cfg, "", &Owned::default())
            .await
            .unwrap();
        assert_eq!(list.sessions[0].session_id, "pi-wrapper");
        assert_eq!(list.sessions[0].cwd, "/stores/pi");
    }
}
