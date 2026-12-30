//! Test fixtures shared by more than one submodule's tests.

use agent_client_protocol::v1::schema::SessionUpdate;

use crate::acp::agent_registry::AgentSpec;

use super::spawn::SpawnConfig;

pub(super) fn text_chunk(text: &str, id: Option<&str>) -> SessionUpdate {
    use agent_client_protocol::v1::schema::{ContentBlock, ContentChunk, TextContent};
    let mut chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
    if let Some(id) = id {
        chunk = chunk.message_id(id);
    }
    SessionUpdate::AgentMessageChunk(chunk)
}

/// A `compaction_update` as claude-agent-acp sends it; `extra` adds fields.
pub(super) fn compaction_update(id: &str, status: &str, extra: serde_json::Value) -> SessionUpdate {
    let mut v = serde_json::json!({
        "sessionUpdate": "compaction_update",
        "compactionId": id,
        "status": status,
    });
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().cloned().unwrap_or_default());
    serde_json::from_value(v).expect("compaction_update")
}

pub(super) fn compaction_chunk(id: &str, text: &str) -> SessionUpdate {
    serde_json::from_value(serde_json::json!({
        "sessionUpdate": "compaction_summary_chunk",
        "compactionId": id,
        "content": {"type": "text", "text": text},
    }))
    .expect("compaction_summary_chunk")
}

/// Build a minimal host (non-sandboxed) `SpawnConfig` for env tests.
pub(super) fn env_test_spawn_config(cwd: std::path::PathBuf) -> SpawnConfig {
    SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: "claude-agent-acp".into(),
            args: vec![],
            description: "test".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        config_path: cwd.clone(),
        cwd,
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        fork_child: None,
        store_agent: "claude".into(),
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
        command_override: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    }
}

/// Spawn config for a `/bin/sh` fixture script.
///
/// The script is handed to `sh` as an argument rather than exec'd
/// directly. `execve` on a file any process still holds open for writing
/// fails with `ETXTBSY`, and a concurrent spawn elsewhere in the test
/// binary can fork between the fixture writer's `open` and its `close`,
/// leaving the child that writable descriptor until it execs. `sh` only
/// ever opens the script for reading, which removes the window instead of
/// retrying past it (#3790). Fixture writers therefore need no exec bit.
#[cfg(unix)]
pub(super) fn reset_fake_spawn_config(
    script: &std::path::Path,
    cwd: &std::path::Path,
) -> SpawnConfig {
    SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "codex".into(),
        tool: "codex".into(),
        spec: AgentSpec {
            command: "/bin/sh".into(),
            args: vec![script.to_string_lossy().into_owned()],
            description: "scripted reset fake".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        cwd: cwd.to_path_buf(),
        config_path: cwd.to_path_buf(),
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        fork_child: None,
        store_agent: "codex".into(),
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
        command_override: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    }
}
