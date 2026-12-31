//! Disposable standalone ACP catalog probe (plugin-picker model-discovery fix).

use std::time::Duration;

use crate::acp::acp_client::{probe_option_catalog, SpawnConfig};
use crate::acp::AgentRegistry;

/// Whole-handshake bound: initialize + `session/new` must complete within this or
/// the adapter is treated as undiscovered.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the first nonempty config snapshot after `session/new`.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Probe `agent`'s advertised option catalog via a disposable standalone ACP session
/// and record it into [`crate::acp::option_catalog`].
pub async fn probe_agent(agent: &str) -> anyhow::Result<bool> {
    // Registry agents only.
    let Some(mut spec) = in_proc_spec(&AgentRegistry::with_defaults(), agent) else {
        return Ok(false);
    };
    // Absent adapter would just ENOENT at exec; skip the spawn entirely.
    if !crate::acp::command_lookup::command_present(&spec) {
        return Ok(false);
    }
    if spec.command.contains("${aoe_data_dir}") {
        if let Ok(data_dir) = crate::session::get_app_dir() {
            spec.command = spec
                .command
                .replace("${aoe_data_dir}", &data_dir.to_string_lossy());
        }
    }

    // Throwaway absolute cwd: `session/new` requires an existing absolute directory.
    // This session has no managed identity and grants no filesystem or responder authority.
    let tmp = tempfile::tempdir()?;

    let config = SpawnConfig {
        launch_lease: None,
        wrapper_substitution: None,
        agent_key: agent.to_string(),
        tool: agent.to_string(),
        spec,
        cwd: tmp.path().to_path_buf(),
        config_path: tmp.path().to_path_buf(),
        additional_dirs: Vec::new(),
        // Same as the reconciler/session-spawn paths: auth comes from the
        // daemon's inherited environment, not this field.
        provider_env: Vec::new(),
        host_environment: Vec::new(),
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        // In-process stdio: no detached runner, no persistent worker entry.
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        store_agent: agent.to_string(),
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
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
        admitted: None,
        transcript_cli_agent: None,
        command_override: None,
        claude_store_pin: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        base_host_environment: Vec::new(),
    };

    // A blind probe never downloads: pinned adapters install at a Session's first start.
    if crate::acp::acp_client::adapter_needing_setup(&config)
        .await
        .is_some()
    {
        return Ok(false);
    }

    let options = match probe_option_catalog(config, SPAWN_TIMEOUT, DRAIN_TIMEOUT).await {
        Ok(Some(options)) => options,
        Ok(None) => return Ok(false),
        Err(error) => {
            tracing::debug!(target: "acp.probe", agent, error = %error, "probe handshake failed");
            return Ok(false);
        }
    };
    let agent = agent.to_string();
    let now = crate::time::Timestamp::now().to_rfc3339();
    Ok(tokio::task::spawn_blocking(move || {
        crate::acp::option_catalog::record(&agent, &options, now).is_ok()
    })
    .await
    .unwrap_or(false))
}

/// The adapter spec to probe, or `None` for an unknown agent or one the probe cannot run.
fn in_proc_spec(registry: &AgentRegistry, agent: &str) -> Option<crate::acp::AgentSpec> {
    registry.resolved(agent)?.in_proc_spec().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::{ProxyFailurePolicy, ProxySpec};

    #[test]
    fn a_proxied_or_refusing_row_is_not_probed_in_proc() {
        let mut registry = AgentRegistry::with_snapshot(
            &crate::plugin::PluginRegistry::from_test_plugins(Vec::new()),
        );
        assert!(in_proc_spec(&registry, "codex").is_some());
        assert!(in_proc_spec(&registry, "no-such-agent").is_none());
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
        assert!(in_proc_spec(&registry, "codex").is_none());
        let codex = registry.agents.get_mut("codex").unwrap();
        codex.proxy = None;
        codex.unavailable = Some("its takeover refuses".into());
        assert!(in_proc_spec(&registry, "codex").is_none());
    }
}
