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
        seed_history_replay: false,
        prior_conversation: false,
        generation: 0,
        artifact_dir: None,
        proxy: None,
        degraded: None,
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
        seed_history_replay: false,
        prior_conversation: false,
        generation: 0,
        artifact_dir: None,
        proxy: None,
        degraded: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    }
}

impl super::AcpClient {
    /// Use the real control reader and SDK foreground, without spawning another
    /// actor or consuming its original inbound receiver in the fixture.
    pub(crate) async fn original_fork_for_test(
        record: &crate::process::worker_registry::WorkerRecord,
        row: &crate::session::Instance,
        parent: &str,
    ) -> Self {
        let launch = super::Launch {
            session_id: crate::acp::state::AcpSessionId(row.id.clone()),
            mode: super::ConnectMode::Fresh {
                stored_acp_session_id: None,
                seed_history_replay: false,
                fork_from: Some(parent.into()),
                prior_conversation: false,
            },
            cwd: row.project_path.clone().into(),
            additional_dirs: Vec::new(),
            sandbox: None,
            profile: crate::acp::agent_profiles::resolve("test-agent"),
            install_binary: "test-agent-acp".into(),
            proxy: None,
            source_profile: Some(row.source_profile.clone()),
            default_effort: None,
            default_model_config: Default::default(),
            default_mode: None,
            default_model: None,
            mcp_servers: Vec::new(),
            claude_home: None,
            cancellation: tokio_util::sync::CancellationToken::new(),
            state: std::sync::Arc::default(),
        };
        Self::connect_via_socket(
            record.socket_path.clone(),
            launch,
            Some(tokio::time::Instant::now() + std::time::Duration::from_secs(10)),
            crate::acp::runner_lifecycle::RunnerIdentity::from_record(record),
            None,
        )
        .await
        .expect("original child completed initialize")
    }

    pub(crate) fn captured_fork_response_for_test(
        &self,
    ) -> Option<std::sync::Arc<crate::acp::state::NativeForkRejection>> {
        self.connection_state
            .fork_response
            .lock()
            .unwrap()
            .snapshot()
    }

    pub(crate) fn original_fork_emit_for_test(
        &self,
        before: bool,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        let (notified, observed) = tokio::sync::oneshot::channel();
        if before {
            let (release, waiting) = tokio::sync::oneshot::channel();
            assert!(self
                .connection_state
                .fork_emit_gate
                .lock()
                .unwrap()
                .replace((notified, waiting))
                .is_none());
            (observed, Some(release))
        } else {
            assert!(self
                .connection_state
                .fork_emitted
                .lock()
                .unwrap()
                .replace(notified)
                .is_none());
            (observed, None)
        }
    }
}
