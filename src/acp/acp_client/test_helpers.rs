//! Test fixtures shared by more than one submodule's tests.

use agent_client_protocol::v1::schema::SessionUpdate;

use crate::acp::agent_registry::AgentSpec;

use super::spawn::SpawnConfig;
use std::future::Future;

#[derive(Clone)]
pub struct TestCommandSender(std::sync::Arc<super::AcpClient>);

impl TestCommandSender {
    pub async fn send(&self, command: super::commands::ClientCmd) -> Result<(), super::AcpError> {
        let correlation = command
            .requires_operation()
            .then(|| crate::acp::establishment::NativeOperationCorrelation::new(None));
        let queued = self.0.queue_command(command, correlation).await?;
        self.0
            .cmd_tx
            .as_ref()
            .ok_or(super::AcpError::NotRunning)?
            .send(queued)
            .await
            .map_err(|_| super::AcpError::AgentExited)
    }
}

pub type SdkTestGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

pub struct TrackingObservation {
    pub tasks: std::sync::Arc<crate::acp::task_transcript::ActiveTasks>,
    pub agents: std::sync::Arc<crate::acp::background_agent::ActiveAgents>,
}

#[derive(Default)]
pub struct SdkTestOptions {
    pub command_capacity: Option<usize>,
    pub select_probe: Option<std::cell::RefCell<super::connection::TestSelectProbe>>,
    pub queue: Option<tokio::sync::oneshot::Sender<crate::acp::event_sender::WeakEventSender>>,
    pub tracking: Option<tokio::sync::oneshot::Sender<TrackingObservation>>,
    pub callback: Option<SdkTestGate>,
    pub reverse_send: Option<SdkTestGate>,
    pub default_publish: Option<SdkTestGate>,
    pub fresh_write_pending: Option<tokio::sync::oneshot::Sender<()>>,
    pub bootstrap_fence: Option<SdkTestGate>,
    pub initialize_response_application: Option<SdkTestGate>,
    pub fresh_response_application: Option<SdkTestGate>,
    pub establishment_usable: Option<SdkTestGate>,
    pub prompt_admission: Option<SdkTestGate>,
    pub prompt_completed: Option<SdkTestGate>,
    pub control_output:
        Option<tokio::sync::mpsc::UnboundedSender<crate::acp::control_protocol::ControlBody>>,
    pub native_session_seen: Option<tokio::sync::oneshot::Sender<()>>,
    pub update: Option<SdkTestGate>,
}

tokio::task_local! {
    pub static SDK_TEST_OPTIONS: std::sync::Mutex<Option<SdkTestOptions>>;
}

/// Observes the actual SDK task without transferring custody.
pub struct SdkTaskObservation(std::sync::Arc<super::AcpClient>);

impl SdkTaskObservation {
    pub fn is_finished(&self) -> bool {
        self.0
            .connection_task
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|task| task.is_finished())
    }
}

impl Future for SdkTaskObservation {
    type Output = Result<(), tokio::task::JoinError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut slot = self.0.connection_task.lock().unwrap();
        let Some(task) = slot.as_mut() else {
            return std::task::Poll::Ready(Ok(()));
        };
        let result = std::pin::Pin::new(task).poll(cx);
        if result.is_ready() {
            slot.take();
        }
        result
    }
}

impl super::AcpClient {
    pub fn test_session_state(&self) -> std::sync::Arc<super::SessionState> {
        self.reattach.as_ref().unwrap().state.clone()
    }

    pub fn selected_native_session(&self) -> String {
        self.establishment_projection()
            .and_then(|projection| projection.applied())
            .and_then(|postimage| postimage.choice.acp_session_id.clone())
            .expect("the genuine Applied original selects its Native session")
    }

    pub fn test_control(&self) -> std::sync::Arc<super::control::DaemonControlClient> {
        self.connection_state
            .control
            .get()
            .and_then(std::sync::Weak::upgrade)
            .expect("the same actual SDK runner connection")
    }

    pub fn gate_next_update(&self, gate: SdkTestGate) {
        assert!(self
            .connection_state
            .test_update
            .lock()
            .unwrap()
            .replace(gate)
            .is_none());
    }

    pub fn gate_connection_loss_publication(&self, gate: SdkTestGate) {
        assert!(self
            .connection_state
            .test_connection_loss_published
            .lock()
            .unwrap()
            .replace(gate)
            .is_none());
    }

    pub fn with_sdk_test_options<F: Future>(
        options: SdkTestOptions,
        future: F,
    ) -> impl Future<Output = F::Output> {
        SDK_TEST_OPTIONS.scope(std::sync::Mutex::new(Some(options)), Box::pin(future))
    }

    pub fn observe_sdk_output(
        &self,
        sender: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    ) {
        *self.connection_state.test_sdk_output.lock().unwrap() = Some(sender);
    }

    pub async fn inject_sdk_line(&self, line: &str) {
        use tokio::io::AsyncWriteExt;
        let mut writer = self
            .connection_state
            .test_shim
            .get()
            .expect("real SDK shim")
            .lock()
            .await;
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
    }

    pub async fn spawn_with_test_options(
        config: SpawnConfig,
        session_id: crate::acp::state::AcpSessionId,
        runner: impl Into<super::TestRunner>,
        options: SdkTestOptions,
    ) -> Result<Self, super::AcpError> {
        SDK_TEST_OPTIONS
            .scope(
                std::sync::Mutex::new(Some(options)),
                Self::spawn_with_test_runner(config, session_id, runner),
            )
            .await
    }

    pub fn observe_sdk_task(self: &std::sync::Arc<Self>) -> SdkTaskObservation {
        SdkTaskObservation(self.clone())
    }

    pub fn test_command_sender(self: &std::sync::Arc<Self>) -> TestCommandSender {
        TestCommandSender(self.clone())
    }

    pub async fn test_forward_elicitation_callback(
        &self,
        nonce: crate::acp::approvals::Nonce,
        callback_url: &str,
        before_send: SdkTestGate,
        after_delivery: Option<SdkTestGate>,
    ) -> Result<(), super::AcpError> {
        super::elicitation_callback::forward_callback_with_timeout(
            &self.pending_responders,
            nonce,
            callback_url,
            &[],
            std::time::Duration::from_secs(5),
            Some(before_send),
            after_delivery,
        )
        .await
    }

    pub fn test_pending_responders(&self) -> super::pending::PendingResponders {
        self.pending_responders.clone()
    }

    pub fn test_connection_state(&self) -> std::sync::Arc<super::connection::ConnectionState> {
        self.connection_state.clone()
    }

    #[cfg(all(debug_assertions, unix))]
    pub async fn test_terminal_registry_contention(
        &self,
        id: &str,
        cwd: std::path::PathBuf,
        deadline: tokio::time::Instant,
    ) {
        use super::terminal_handlers::{handle_create_terminal, handle_wait_for_terminal_exit};
        use crate::acp::establishment::{NativeCallbackOriginal, NativeRequestContext};
        use crate::process::worker_registry::registry_lock_until;
        use serde_json::json;
        use std::sync::{Arc, OnceLock};

        let session_id = self.selected_native_session();
        let projection = self.establishment_projection().unwrap();
        let original = Arc::new(NativeCallbackOriginal {
            attempt: projection.attempt().unwrap(),
            owner: self.connected_runner().unwrap(),
            store: None,
            postimage: OnceLock::from(projection.applied().unwrap()),
            notification_scope: Default::default(),
        });
        let context = Arc::new(
            NativeRequestContext::callback(
                original,
                None,
                None,
                Some(Arc::from(session_id.as_str())),
                Some(Arc::from(session_id.as_str())),
            )
            .unwrap(),
        );
        let resources = super::SessionResources::new(
            cwd,
            Vec::new(),
            id.to_owned(),
            None,
            &self.test_session_state(),
        );
        let state = self.test_connection_state();

        let held = registry_lock_until(id, deadline).await.unwrap();
        let create = handle_create_terminal(
            serde_json::from_value(json!({
                "sessionId": session_id,
                "command": "echo",
                "args": ["terminal-contention"]
            }))
            .unwrap(),
            resources.clone(),
            Some(context.clone()),
            state.clone(),
        );
        tokio::pin!(create);
        assert!(futures_util::poll!(create.as_mut()).is_pending());
        drop(held);
        let created = create.await.unwrap();
        let terminal_id = serde_json::to_value(created).unwrap()["terminalId"].clone();
        assert!(terminal_id.is_string());

        let held = registry_lock_until(id, deadline).await.unwrap();
        let wait = handle_wait_for_terminal_exit(
            serde_json::from_value(json!({
                "sessionId": session_id,
                "terminalId": terminal_id
            }))
            .unwrap(),
            resources,
            Some(context),
            state,
        );
        tokio::pin!(wait);
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        drop(held);
        let exited = wait.await.unwrap();
        assert_eq!(serde_json::to_value(exited).unwrap()["exitCode"], 0);
    }

    pub fn test_end_turn(&self, turn: crate::acp::state::TurnIdentity) {
        self.turns().end(Some(turn));
    }

    pub fn test_cancel_sdk(&self) {
        self.connection_shutdown.cancel();
    }

    pub fn test_event_queue(&self) -> crate::acp::event_sender::WeakEventSender {
        self.connection_state
            .test_queue
            .get()
            .expect("actual SDK queue observation")
            .clone()
    }
}

impl super::connection::ConnectionState {
    pub fn test_admission_available(&self) -> bool {
        self.admission.try_lock().is_ok()
    }

    pub fn test_driver_finished(&self) -> bool {
        self.driver_finished()
    }

    pub fn test_hold_native_duration(self: &std::sync::Arc<Self>) -> impl Drop {
        self.reserve_native_duration().unwrap()
    }

    pub async fn test_read_callback_duration(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.callback_duration.read().await
    }
}

impl super::pending::PendingResponder {
    pub fn test_elicitation_identity(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let super::pending::PendingResolver::Elicitation {
            callback_in_flight, ..
        } = &self.resolver
        else {
            panic!("expected a parked elicitation");
        };
        callback_in_flight.in_flight.clone()
    }

    pub fn test_is_approval(&self) -> bool {
        matches!(self.resolver, super::pending::PendingResolver::Approval(_))
    }
}

pub fn text_chunk(text: &str, id: Option<&str>) -> SessionUpdate {
    use agent_client_protocol::v1::schema::{ContentBlock, ContentChunk, TextContent};
    let mut chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
    if let Some(id) = id {
        chunk = chunk.message_id(id);
    }
    SessionUpdate::AgentMessageChunk(chunk)
}

/// A `compaction_update` as claude-agent-acp sends it; `extra` adds fields.
pub fn compaction_update(id: &str, status: &str, extra: serde_json::Value) -> SessionUpdate {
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

pub fn compaction_chunk(id: &str, text: &str) -> SessionUpdate {
    serde_json::from_value(serde_json::json!({
        "sessionUpdate": "compaction_summary_chunk",
        "compactionId": id,
        "content": {"type": "text", "text": text},
    }))
    .expect("compaction_summary_chunk")
}

/// Build a minimal host (non-sandboxed) `SpawnConfig` for env tests.
pub fn env_test_spawn_config(cwd: std::path::PathBuf) -> SpawnConfig {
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
pub fn reset_fake_spawn_config(script: &std::path::Path, cwd: &std::path::Path) -> SpawnConfig {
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
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    }
}
