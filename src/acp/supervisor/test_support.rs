//! Test hooks and fixtures for driving supervisor lifecycles without real runners.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use super::{
    lock_recover, BroadcastSink, ChannelSink, Launcher, ResumeKind, ResumeReservation,
    ResumeReservationOutcome, SpawnRequest, Supervisor, SupervisorError, WorkerHandle, WorkerKind,
};
use crate::acp::acp_client::{AcpClient, SpawnConfig, TurnTracker};
use crate::acp::agent_registry::AgentSpec;
use crate::acp::approvals::Nonce;
use crate::acp::event_store::EventStore;
use crate::acp::runner_lifecycle::{Lease, ProcessControl, RunnerIdentity, Settlement};
use crate::acp::state::{AcpSessionId, Event};
use crate::process::worker_registry::{self, WorkerRecord};

pub(crate) struct AgentKeyGate {
    pub(crate) before_read: Arc<tokio::sync::Barrier>,
    pub(crate) after_read: Arc<tokio::sync::Barrier>,
}

impl<S: BroadcastSink> Supervisor<S> {
    pub(crate) fn test_gate_prompt_publish(&self, gate: Arc<tokio::sync::Barrier>) {
        *self.prompt_publish_gate.lock().unwrap() = Some(gate);
    }

    /// Parks a prompt publish, journaled or not, on the gate's two waits.
    pub(super) async fn pass_prompt_publish_gate(&self) {
        let gate = self.prompt_publish_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.wait().await;
            gate.wait().await;
        }
    }

    pub(crate) fn test_gate_agent_key(&self, gate: AgentKeyGate) {
        *self.agent_key_gate.lock().unwrap() = Some(gate);
    }

    pub(crate) fn with_process_control(mut self, control: Arc<dyn ProcessControl>) -> Self {
        self.process_control = control;
        self
    }

    pub(crate) fn with_launcher(mut self, launcher: Launcher) -> Self {
        self.launcher = launcher;
        self
    }

    pub(crate) fn test_cancel_requested(&self, lease: &Lease) -> bool {
        lock_recover(&self.lifecycle)
            .cancel_requested(lease)
            .is_some()
    }

    /// What the drain task records for a worker that failed before establishing a session.
    pub(crate) fn note_startup_failure(&self, session_id: &str) {
        lock_recover(&self.startup_failures)
            .insert(session_id.to_string(), super::StartupFailure::Retry);
    }

    /// Leave the session mid-teardown, where an unproven settlement parks it.
    pub(crate) fn test_hold_stopping(&self, session_id: &str) -> Option<Lease> {
        lock_recover(&self.lifecycle).adopt_for_stop(session_id)
    }

    /// Leave the session mid-start, as an explicit resume does before its worker is ready.
    pub(crate) fn test_hold_starting(&self, session_id: &str) -> Lease {
        lock_recover(&self.lifecycle)
            .admit(session_id, ResumeKind::Spawn)
            .expect("admit")
    }

    /// Finish a start `test_hold_starting` left open, as installation does.
    pub(crate) fn test_finish_starting(&self, lease: &Lease) {
        lock_recover(&self.lifecycle)
            .install(lease, None)
            .expect("install");
    }

    /// Land a command-recording worker on a start `test_hold_starting` left open, as a resume
    /// does once its worker is ready, waking anyone waiting for it.
    pub(crate) async fn test_land_worker_cmd_recording(
        &self,
        session_id: &str,
        lease: &Lease,
    ) -> Arc<std::sync::Mutex<Vec<&'static str>>> {
        let (client, _tx, cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{session_id}")));
        let mut workers = self.workers.lock().await;
        lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        self.test_finish_starting(lease);
        workers.insert(
            session_id.to_string(),
            WorkerHandle {
                client: Arc::new(client),
                native_session_id: None,
                drain_task: tokio::spawn(async {}),
                restart_history: vec![],
                kind: WorkerKind::Attached,
                launch_epoch: lease.epoch(),
                lease: lease.clone(),
            },
        );
        drop(workers);
        self.worker_notify.notify_waiters();
        cmds
    }

    /// End a teardown `test_hold_stopping` left open.
    pub(crate) fn test_settle_stopping(&self, lease: &Lease) {
        lock_recover(&self.lifecycle).settle(lease, Settlement::Proven);
    }

    /// Reports each session a `wait_for_worker` call starts parking on.
    pub(crate) fn watch_worker_waits(&self) -> broadcast::Receiver<String> {
        self.worker_waits.subscribe()
    }

    pub(crate) async fn test_flush_worker_commands(&self, session_id: &str) {
        self.client_for_session(session_id)
            .await
            .unwrap()
            .test_flush_commands()
            .await;
    }

    pub(crate) async fn test_assert_installed_client(&self, id: &str, original: &Arc<AcpClient>) {
        let installed = self
            .client_for_session(id)
            .await
            .expect("effective installed client");
        assert!(
            Arc::ptr_eq(&installed, original),
            "installation replaced the original SDK client"
        );
    }

    pub(crate) fn test_bind_native_scope(&self, lease: &Lease, row: &crate::session::Instance) {
        assert_eq!(self.running_lease(&row.id).as_ref(), Some(lease));
        assert!(lease.admission().is_none(), "fixture already bound");
        let storage =
            Arc::new(crate::session::Storage::open_reference(&row.source_profile).unwrap());
        let scope = crate::acp::state::NativeObservationScope::capture(row, &storage).unwrap();
        lease.set_admission(Some(super::LaunchAdmission {
            store: storage,
            generation: row.lifecycle_generation,
            namespace: None,
            native_scope: Some(scope),
        }));
    }

    pub(crate) fn test_start_worker_pump(
        &self,
        id: &str,
        lease: Lease,
        events: tokio::sync::mpsc::Receiver<Event>,
    ) -> tokio::task::JoinHandle<()> {
        self.start_drain_task(id.to_owned(), lease, events, None)
    }

    /// Occupy a slot with a fake in-memory worker; returns its epoch.
    pub(crate) async fn test_insert_worker(&self, session_id: &str) -> u64 {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{session_id}")));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await
            .epoch()
    }

    pub(crate) async fn test_observe_native_ready(&self, session_id: &str) {
        self.workers
            .lock()
            .await
            .get(session_id)
            .expect("installed test worker")
            .client
            .test_observe_native_ready();
    }

    /// The turn tracker of an installed fake worker.
    pub(crate) async fn test_turns(&self, session_id: &str) -> Arc<TurnTracker> {
        let client = self
            .client_for_session(session_id)
            .await
            .expect("worker installed");
        Arc::clone(client.turns())
    }

    /// Admit a prompt without storing it, as `publish_user_prompt` does first.
    pub(crate) fn test_note_admission(
        &self,
        session_id: &str,
    ) -> Option<crate::acp::runner_lifecycle::AdmissionGuard> {
        lock_recover(&self.lifecycle).note_admission(session_id)
    }

    /// Occupy a slot with a fake worker already carrying what a real drain
    /// publishes before the assigned frame reaches the listener: the
    /// agent-assigned id, and the store the launch observed (#4127).
    pub(crate) async fn test_insert_worker_with_native_handoff(
        &self,
        session_id: &str,
        acp_session_id: &str,
        store: Option<crate::session::ExecutionBinding>,
    ) -> u64 {
        let (mut client, _tx) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{session_id}")));
        client.native_store = store;
        let lease = self
            .test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await;
        let mut workers = self.workers.lock().await;
        workers
            .get_mut(session_id)
            .expect("test worker")
            .native_session_id = Some(acp_session_id.to_string());
        lease.epoch()
    }

    /// Replace a fixture's client under a fresh respawn epoch, as a respawn does.
    pub(crate) async fn test_respawn_worker(&self, session_id: &str) -> u64 {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{session_id}")));
        let mut workers = self.workers.lock().await;
        let handle = workers.get_mut(session_id).expect("test worker");
        let (respawn, _) = lock_recover(&self.lifecycle)
            .begin_respawn(&handle.lease)
            .expect("fixture is running");
        lock_recover(&self.lifecycle)
            .install(&respawn, None)
            .expect("fixture installs its respawn");
        handle.client = Arc::new(client);
        handle.lease = respawn.clone();
        handle.native_session_id = None;
        respawn.epoch()
    }

    /// Leave a running fixture part-way through a respawn, so it reports `Resuming`.
    pub(crate) async fn test_begin_respawn(&self, session_id: &str) {
        let mut workers = self.workers.lock().await;
        let handle = workers.get_mut(session_id).expect("test worker");
        let (respawn, _) = lock_recover(&self.lifecycle)
            .begin_respawn(&handle.lease)
            .expect("fixture is running");
        handle.lease = respawn;
    }

    /// Parks an approval on the session's installed worker; see
    /// [`AcpClient::test_park_approval`].
    pub(crate) async fn test_park_approval(
        &self,
        session_id: &str,
        nonce: &str,
    ) -> tokio::sync::oneshot::Receiver<
        Option<(crate::acp::approvals::ApprovalDecision, Option<String>)>,
    > {
        let client = self
            .client_for_session(session_id)
            .await
            .expect("test worker");
        client.test_park_approval(Nonce(nonce.to_string())).await
    }

    /// A fake worker whose runner write fails for every named cancel.
    pub(crate) async fn test_insert_worker_cancel_write_fails(
        &self,
        row: &crate::session::Instance,
    ) {
        let (client, _tx) =
            AcpClient::fake_for_test_cancel_write_fails(AcpSessionId(format!("acp-{}", row.id)));
        self.test_install_native_fixture(row, client).await;
    }

    /// A fake worker whose command loop records every command it receives.
    pub(crate) async fn test_insert_worker_cmd_recording(
        &self,
        session_id: &str,
    ) -> Arc<std::sync::Mutex<Vec<&'static str>>> {
        let (client, _tx, cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{session_id}")));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await;
        cmds
    }

    /// A fake worker that records the text of every prompt it receives.
    pub(crate) async fn test_insert_worker_prompt_recording(
        &self,
        row: &crate::session::Instance,
    ) -> Arc<std::sync::Mutex<Vec<String>>> {
        let prompts = Arc::default();
        let (client, _tx, _cmds) = AcpClient::fake_for_test_cmd_recording_with_prompts(
            AcpSessionId(format!("acp-{}", row.id)),
            Arc::clone(&prompts),
        );
        self.test_install_native_fixture(row, client).await;
        prompts
    }

    async fn test_install_native_fixture(&self, row: &crate::session::Instance, client: AcpClient) {
        client.test_observe_native_ready();
        let lease = self
            .test_install_handle(&row.id, client, WorkerKind::Stdio, None)
            .await;
        let storage =
            Arc::new(crate::session::Storage::open_reference(&row.source_profile).unwrap());
        let scope = crate::acp::state::NativeObservationScope::capture(row, &storage).unwrap();
        lease.set_admission(Some(super::LaunchAdmission {
            store: storage,
            generation: row.lifecycle_generation,
            namespace: None,
            native_scope: Some(scope),
        }));
    }

    pub(crate) async fn test_insert_classified_worker(
        &self,
        session_id: &str,
        agent: &str,
    ) -> Arc<std::sync::Mutex<Vec<&'static str>>> {
        let (client, _tx, cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{session_id}")));
        let mut config = runner_config(std::path::PathBuf::new());
        config.agent_key = agent.into();
        self.test_install_handle(
            session_id,
            client,
            WorkerKind::Runner {
                spawn_config: Box::new(config),
            },
            None,
        )
        .await;
        cmds
    }

    /// The event a fresh worker publishes once attached; it clears a startup error.
    pub(crate) fn test_publish_worker_attached_in(
        &self,
        session_id: &str,
        context: Option<crate::acp::state::NativeEventContext>,
    ) {
        self.publish_next(
            session_id,
            &Event::AcpSessionAssigned {
                acp_session_id: format!("acp-{session_id}"),
                connection_ready: true,
                native_subject: context.map(|context| crate::acp::state::NativeEventSubject {
                    context,
                    owner: None,
                    kind: crate::acp::state::NativeSubjectEvent::ChannelReady,
                }),
            },
        );
    }

    pub(crate) async fn test_install_attached(&self, session_id: &str, identity: RunnerIdentity) {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.test_install_handle(session_id, client, WorkerKind::Attached, Some(identity))
            .await;
    }

    pub(super) async fn test_install_stdio(&self, session_id: &str) -> Lease {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await
    }

    pub(super) async fn test_install_runner(
        &self,
        session_id: &str,
        config: SpawnConfig,
        identity: Option<RunnerIdentity>,
    ) -> Lease {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        let kind = WorkerKind::Runner {
            spawn_config: Box::new(config),
        };
        self.test_install_handle(session_id, client, kind, identity)
            .await
    }

    /// Install a fake worker under a fresh lease, as `spawn_inner` would.
    pub(super) async fn test_install_handle(
        &self,
        session_id: &str,
        client: AcpClient,
        kind: WorkerKind,
        identity: Option<RunnerIdentity>,
    ) -> Lease {
        let mut workers = self.workers.lock().await;
        let lease = {
            let mut table = lock_recover(&self.lifecycle);
            let lease = table
                .admit(session_id, ResumeKind::Spawn)
                .expect("test fixture admits a fresh session");
            let prime = crate::process::worker_registry::load(session_id)
                .ok()
                .flatten()
                .filter(|record| identity.is_some_and(|identity| identity.owns_record(record)))
                .map(|record| crate::acp::runner_lifecycle::PrimeOwnership::from_record(&record))
                .unwrap_or_else(|| match &kind {
                    WorkerKind::Runner { spawn_config } if spawn_config.uses_native_prime() => {
                        crate::acp::runner_lifecycle::PrimeOwnership::Unresolved
                    }
                    _ => crate::acp::runner_lifecycle::PrimeOwnership::NotPrime,
                });
            lease.record_prime(prime);
            table
                .install(&lease, identity)
                .expect("test fixture installs its own lease");
            lease
        };
        workers.insert(
            session_id.to_string(),
            WorkerHandle {
                client: Arc::new(client),
                native_session_id: None,
                drain_task: tokio::spawn(async {}),
                restart_history: vec![],
                kind,
                launch_epoch: lease.epoch(),
                lease: lease.clone(),
            },
        );
        lease
    }

    /// Drop a fake worker, freeing its capacity slot.
    pub(crate) async fn test_remove_worker(&self, session_id: &str) {
        let mut workers = self.workers.lock().await;
        if let Some(handle) = workers.remove(session_id) {
            lock_recover(&self.lifecycle).release_running(&handle.lease);
        }
    }
}

/// In-memory sink that captures published frames.
#[derive(Default)]
pub(super) struct VecSink {
    pub(super) frames: std::sync::Mutex<Vec<(String, u64, Event)>>,
    pub(super) stale_nonces: std::sync::Mutex<Vec<Nonce>>,
    pub(super) stale_elicitation_nonces: std::sync::Mutex<Vec<Nonce>>,
    pub(super) stale_background_agent_ids: std::sync::Mutex<Vec<String>>,
}

impl VecSink {
    pub(super) fn new() -> Arc<Self> {
        Arc::default()
    }
}

impl BroadcastSink for VecSink {
    fn publish(&self, session_id: &str, seq: u64, event: &Event) {
        self.frames
            .lock()
            .unwrap()
            .push((session_id.to_string(), seq, event.clone()));
    }
    fn unresolved_approval_nonces(&self, _session_id: &str) -> Vec<Nonce> {
        self.stale_nonces.lock().unwrap().clone()
    }
    fn unresolved_elicitation_nonces(&self, _session_id: &str) -> Vec<Nonce> {
        self.stale_elicitation_nonces.lock().unwrap().clone()
    }
    fn unresolved_background_agent_ids(&self, _session_id: &str) -> Vec<String> {
        self.stale_background_agent_ids.lock().unwrap().clone()
    }
}

pub(super) fn stopped_reasons(sink: &VecSink, session_id: &str) -> Vec<String> {
    sink.frames
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _, _)| id == session_id)
        .filter_map(|(_, _, ev)| match ev {
            Event::Stopped { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn channel_sink() -> (
    Arc<ChannelSink>,
    Arc<EventStore>,
    broadcast::Receiver<crate::server::AcpBroadcastFrame>,
    tempfile::TempDir,
) {
    channel_sink_with_cache(Arc::new(crate::acp::control_cache::ControlStateCache::new()))
}

pub(super) fn channel_sink_with_cache(
    cache: Arc<crate::acp::control_cache::ControlStateCache>,
) -> (
    Arc<ChannelSink>,
    Arc<EventStore>,
    broadcast::Receiver<crate::server::AcpBroadcastFrame>,
    tempfile::TempDir,
) {
    let tmp = tempfile::TempDir::new().unwrap();
    let event_store = Arc::new(EventStore::open(&tmp.path().join("acp.db"), 1000).unwrap());
    let (tx, rx) = broadcast::channel(16);
    let sink = Arc::new(ChannelSink::new(tx, event_store.clone(), cache));
    (sink, event_store, rx, tmp)
}

/// Isolate HOME under a short `/tmp` path so runner socket paths stay valid.
pub(super) fn isolate_home() -> (crate::session::test_support::AppDirGuard, tempfile::TempDir) {
    let tmp = tempfile::TempDir::with_prefix_in("aoe-", "/tmp").unwrap();
    let home = crate::session::test_support::isolate_app_dir_at(tmp.path());
    (home, tmp)
}

/// A `work-codex` wrapper of `codex` with a declared store under a hook-supplied HOME. The
/// base `~/.codex` holds a conflicting `base` server; the wrapper store holds `account`.
pub(super) fn codex_wrapper_fixture() -> (
    crate::session::test_support::AppDirGuard,
    tempfile::TempDir,
    PathBuf,
) {
    let (home, temp) = isolate_home();
    let account = temp.path().join("account");
    let base = dirs::home_dir().unwrap().join(".codex");
    for (dir, name) in [(account.join(".codex-work"), "account"), (base, "base")] {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            format!("[mcp_servers.{name}]\ncommand = \"{name}\"\n"),
        )
        .unwrap();
    }
    let app_dir = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("config.toml"),
        format!(
            "[host_hooks]\nbefore_session = \"printf 'HOME={}\\n'\"\n\
             [session.agent_detect_as]\nwork-codex = \"codex\"\n\
             [session.agent_config_dir]\nwork-codex = \"~/.codex-work\"\n",
            account.display()
        ),
    )
    .unwrap();
    (home, temp, account)
}

pub(super) fn sandbox_info() -> crate::session::SandboxInfo {
    crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "alpine:latest".into(),
        container_name: "aoe-test-sandbox".into(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    }
}

pub(crate) fn spawn_request(session_id: &str) -> SpawnRequest {
    SpawnRequest {
        launch_admission: None,
        expected_lifecycle_generation: 0,
        provider: None,
        session_id: session_id.into(),
        agent: "claude-code".into(),
        tool: "claude-code".into(),
        cwd: std::env::temp_dir(),
        config_path: std::env::temp_dir(),
        additional_dirs: vec![],
        provider_env: vec![],
        model: None,
        effort: None,
        effort_explicit: false,
        model_config: Default::default(),
        stored_acp_session_id: None,
        fork_from: None,
        sandbox_continuation: super::SandboxContinuation::Persisted,
        seed_history_replay: false,
        prior_conversation: false,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        yolo_mode: false,
        acp_mode_id: None,
        agent_command_override: None,
        claude_store_pin: None,
        proxy: None,
    }
}

pub(super) fn runner_config(socket_path: PathBuf) -> SpawnConfig {
    SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: "/bin/true".into(),
            args: vec![],
            description: "test fixture".into(),
            env_allowlist: None,
        },
        cwd: std::env::temp_dir(),
        config_path: std::env::temp_dir(),
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: Some(socket_path),
        stored_acp_session_id: None,
        fork_from: None,
        seed_history_replay: false,
        prior_conversation: false,
        artifact_dir: None,
        proxy: None,
        degraded: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        generation: 0,
        claude_store_pin: None,
        base_host_environment: vec![],
    }
}

pub(super) fn worker_record(session_id: &str, pid: u32, socket: PathBuf) -> WorkerRecord {
    WorkerRecord::new(
        session_id.into(),
        pid,
        socket,
        "claude-agent-acp".into(),
        "claude-code".into(),
        std::env::temp_dir(),
        None,
        vec![],
        vec![],
        None,
        None,
    )
}

/// Record `agent` as the session's runner. A live record keeps its control socket bound for as
/// long as the returned listener lives; a dead one has no socket, as after an unclean death.
pub(crate) fn save_agent_record(
    session_id: &str,
    agent: &str,
    live: bool,
) -> Option<std::os::unix::net::UnixListener> {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, std::process::id(), socket.clone());
    record.agent_name = agent.into();
    record.agent_key = agent.into();
    worker_registry::save(&record).unwrap();
    live.then(|| {
        std::os::unix::net::UnixListener::bind(crate::process::worker::control_socket_sibling(
            &socket,
        ))
        .unwrap()
    })
}

pub(crate) fn save_record(session_id: &str, pid: u32, generation: u64) {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, pid, socket).with_generation(generation);
    record.runner_identity = None;
    worker_registry::save(&record).unwrap();
}

pub(crate) fn attested_test_birth(
    pid: u32,
    generation: u64,
) -> crate::process::ProcessBirthIdentity {
    crate::process::ProcessBirthIdentity {
        boot_id: "supervisor-test-boot".into(),
        start_id: format!("supervisor-test:{pid}:{generation}"),
    }
}

pub(crate) fn attested_test_identity(pid: u32, generation: u64) -> RunnerIdentity {
    RunnerIdentity {
        pid,
        generation,
        birth_fingerprint: Some(crate::process::process_birth_fingerprint(
            &attested_test_birth(pid, generation),
        )),
    }
}

pub(crate) fn save_attested_test_record(session_id: &str, pid: u32, generation: u64) {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, pid, socket).with_generation(generation);
    record.runner_identity = Some(attested_test_birth(pid, generation));
    record.scope = worker_registry::ScopeOwnership::Unscoped;
    worker_registry::save(&record).unwrap();
}

pub(crate) fn request_attested_test_stop(
    session_id: &str,
    identity: RunnerIdentity,
) -> worker_registry::StopIntent {
    save_attested_test_record(session_id, identity.pid, identity.generation);
    worker_registry::request_stop(&worker_registry::load_strict(session_id).unwrap().unwrap())
        .unwrap()
}

/// Holds a gated launch until the test opens it.
#[derive(Default)]
pub(crate) struct Gate {
    pub(crate) entered: Arc<tokio::sync::Notify>,
    pub(crate) open: Arc<tokio::sync::Notify>,
}

/// Freeze the fake producer's proof, then park before registry publication.
/// Event production remains alive until the fake SDK client is shut down.
pub(super) fn gated_launcher(gate: &Gate, pid: u32) -> Launcher {
    let entered = Arc::clone(&gate.entered);
    let open = Arc::clone(&gate.open);
    Arc::new(move |config: SpawnConfig, session_id: AcpSessionId| {
        let entered = Arc::clone(&entered);
        let open = Arc::clone(&open);
        Box::pin(async move {
            let lease = config
                .launch_lease
                .as_ref()
                .expect("supervisor retains its producer lease");
            lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
            assert!(lease.record_runner(attested_test_identity(pid, config.generation)));
            entered.notify_one();
            tokio::select! {
                biased;
                _ = lease.cancellation().cancelled() => {
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "constructor cancelled before registry publication".into(),
                    ))
                }
                _ = open.notified() => {
                    save_attested_test_record(&session_id.0, pid, config.generation);
                    let (client, producer) = AcpClient::fake_for_test(session_id);
                    Ok(client
                        .with_test_owned_event_producer(producer)
                        .with_runner_pid(pid))
                }
            }
        })
    })
}

/// Park after the runner record exists but before the handshake returns.
pub(crate) fn recording_gated_launcher(
    gate: &Gate,
    pid: u32,
    session_id: &str,
    native_id: &str,
    runner_identity: Option<crate::process::ProcessBirthIdentity>,
) -> (Launcher, Arc<std::sync::atomic::AtomicBool>) {
    let (client, producer, deleted) =
        AcpClient::fake_for_test_recording(AcpSessionId(session_id.into()));
    let client = Arc::new(std::sync::Mutex::new(Some(
        client.with_test_owned_event_producer(producer),
    )));
    let entered = gate.entered.clone();
    let open = gate.open.clone();
    let native_id = native_id.to_owned();
    let launcher: Launcher = Arc::new(move |config, session_id| {
        let client = client.clone();
        let entered = entered.clone();
        let open = open.clone();
        let native_id = native_id.clone();
        let runner_identity = runner_identity.clone();
        Box::pin(async move {
            let socket = worker_registry::socket_path_for(&session_id.0).unwrap();
            let mut record = worker_record(&session_id.0, pid, socket.clone())
                .with_generation(config.generation);
            record.stored_acp_session_id = Some(native_id);
            record.source_profile = config.source_profile;
            record.runner_identity = runner_identity;
            let lease = config
                .launch_lease
                .as_ref()
                .expect("supervisor retains its producer lease");
            lease.record_scope(record.scope.clone());
            assert!(lease.record_runner(RunnerIdentity::from_record(&record)));
            worker_registry::save(&record).unwrap();
            worker_registry::touch_live_socket(&socket);
            entered.notify_one();
            open.notified().await;
            let client = client.lock().unwrap().take().expect("one gated launch");
            Ok(client.with_runner_pid(pid))
        })
    });
    (launcher, deleted)
}

pub(super) fn reserve(
    outcome: Result<ResumeReservationOutcome, SupervisorError>,
) -> ResumeReservation {
    match outcome.expect("begin_resume must not error") {
        ResumeReservationOutcome::Reserved(r) => r,
        ResumeReservationOutcome::AlreadyPresent => panic!("expected a fresh reservation"),
    }
}

/// Records real process-group signals while treating fixture scope names as exact probes.
#[derive(Default)]
pub(crate) struct ObservedProcessControl {
    inner: crate::acp::runner_lifecycle::SystemProcessControl,
    signals: std::sync::Mutex<Vec<(RunnerIdentity, &'static str)>>,
    scopes: std::sync::Mutex<Vec<worker_registry::ScopeOwnership>>,
}

impl ObservedProcessControl {
    pub(crate) fn signals(&self) -> Vec<(RunnerIdentity, &'static str)> {
        self.signals.lock().unwrap().clone()
    }

    pub(crate) fn scopes(&self) -> Vec<worker_registry::ScopeOwnership> {
        self.scopes.lock().unwrap().clone()
    }
}

impl ProcessControl for ObservedProcessControl {
    fn is_alive(&self, identity: RunnerIdentity) -> bool {
        self.inner.is_alive(identity)
    }

    fn terminate_group(&self, identity: RunnerIdentity) {
        self.signals.lock().unwrap().push((identity, "TERM"));
        self.inner.terminate_group(identity);
    }

    fn kill_group(&self, identity: RunnerIdentity) {
        self.signals.lock().unwrap().push((identity, "KILL"));
        self.inner.kill_group(identity);
    }

    fn forget(&self, identity: RunnerIdentity) {
        self.inner.forget(identity);
    }

    fn release_scope(&self, _session_id: &str, scopes: &[worker_registry::ScopeOwnership]) -> bool {
        self.scopes.lock().unwrap().extend_from_slice(scopes);
        true
    }

    fn scopes_stopped(
        &self,
        _session_id: &str,
        _scopes: &[worker_registry::ScopeOwnership],
    ) -> bool {
        true
    }
}

enum AttachPeerMode {
    Normal,
    FailedMain,
    IncompatibleHello(Lease),
    RecordPrompt,
    ForkFailure { native: bool },
}

enum HeldChild {
    Retained(std::process::Child),
    Constructor(Option<tokio::process::Child>),
}

impl Drop for HeldChild {
    fn drop(&mut self) {
        match self {
            Self::Retained(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Self::Constructor(Some(child)) => {
                let _ = child.start_kill();
            }
            Self::Constructor(None) => {}
        }
    }
}

/// Retains the child-owned control endpoint while Rust scripts its frames.
pub(crate) struct RetainedControlPeer {
    pub(crate) record: WorkerRecord,
    pub(crate) identity: RunnerIdentity,
    child: HeldChild,
    _socket_dir: tempfile::TempDir,
}

impl RetainedControlPeer {
    pub(crate) async fn new(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        native_id: &str,
        scripted_control: std::path::PathBuf,
    ) -> Self {
        use std::os::unix::process::CommandExt as _;
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt as _, BufReader};

        let socket_dir = tempfile::TempDir::with_prefix_in("aoe-drain-", "/tmp").unwrap();
        let socket = socket_dir.path().join("runner.sock");
        let script = r#"
import select, socket, sys, threading
frontend, backend = sys.argv[1:]
def forward(client):
    with client, socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        try:
            peer.connect(backend)
            while True:
                ready, _, _ = select.select([client, peer], [], [])
                for source in ready:
                    data = source.recv(65536)
                    if not data:
                        return
                    (peer if source is client else client).sendall(data)
        except OSError:
            return
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(frontend)
listener.listen(8)
print("ready", flush=True)
while True:
    client, _ = listener.accept()
    threading.Thread(target=forward, args=(client,), daemon=True).start()
"#;
        let mut child = std::process::Command::new("python3")
            .args(["-u", "-c", script])
            .arg(crate::process::worker::control_socket_sibling(&socket))
            .arg(scripted_control)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let stdout = tokio::process::ChildStdout::from_std(child.stdout.take().unwrap()).unwrap();
        let child = HeldChild::Retained(child);
        let mut lines = BufReader::new(stdout).lines();
        let ready =
            tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await;
        assert!(
            matches!(&ready, Ok(Ok(Some(line))) if line == "ready"),
            "fixture child did not bind its control socket: {ready:?}"
        );
        let mut record = WorkerRecord::new(
            session_id.into(),
            pid,
            socket,
            "test-agent-acp".into(),
            "test-agent".into(),
            cwd.into(),
            None,
            vec![],
            vec![],
            Some(native_id.into()),
            None,
        )
        .with_generation(generation);
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        let identity = RunnerIdentity::from_record(&record);
        assert!(identity.birth_fingerprint.is_some());
        worker_registry::save(&record).unwrap();
        Self {
            record,
            identity,
            child,
            _socket_dir: socket_dir,
        }
    }

    pub(crate) fn exit_peer(&mut self) {
        let HeldChild::Retained(child) = &mut self.child else {
            unreachable!("the fixture retains its original child")
        };
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

/// A real child-owned control peer with causal handshake, replay and prompt gates.
pub(crate) struct HeldAttachRunner {
    pub(crate) record: WorkerRecord,
    pub(crate) identity: RunnerIdentity,
    entered: Option<tokio::sync::oneshot::Receiver<()>>,
    disconnected: Option<tokio::sync::oneshot::Receiver<()>>,
    completion: Option<std::process::ChildStdin>,
    resumed: mpsc::Receiver<String>,
    prompts: mpsc::Receiver<serde_json::Value>,
    trailer: bool,
    peer: tokio::task::JoinHandle<()>,
    child: HeldChild,
    _socket_dir: tempfile::TempDir,
}

impl HeldAttachRunner {
    pub(crate) async fn new(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
    ) -> Self {
        Self::with_initialize_hold(
            session_id,
            cwd,
            generation,
            profile,
            true,
            None,
            AttachPeerMode::Normal,
        )
        .await
    }

    /// Complete both real attach handshakes without an outstanding native prompt.
    pub(crate) async fn ready(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
        native_id: Option<&str>,
    ) -> Self {
        Self::with_initialize_hold(
            session_id,
            cwd,
            generation,
            profile,
            false,
            native_id,
            AttachPeerMode::Normal,
        )
        .await
    }

    pub(crate) async fn failed_main_replay(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
        native_id: &str,
    ) -> Self {
        Self::with_initialize_hold(
            session_id,
            cwd,
            generation,
            profile,
            false,
            Some(native_id),
            AttachPeerMode::FailedMain,
        )
        .await
    }

    pub(crate) async fn incompatible_hello(
        session_id: &str,
        cwd: &std::path::Path,
        lease: &Lease,
        profile: Option<&str>,
    ) -> Self {
        Self::with_initialize_hold(
            session_id,
            cwd,
            lease.epoch(),
            profile,
            false,
            None,
            AttachPeerMode::IncompatibleHello(lease.clone()),
        )
        .await
    }

    pub(crate) async fn rejected_fork(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        native: bool,
    ) -> Self {
        Self::with_initialize_hold(
            session_id,
            cwd,
            generation,
            Some("default"),
            false,
            Some("original-parent"),
            AttachPeerMode::ForkFailure { native },
        )
        .await
    }

    pub(crate) async fn recording_prompt(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
        native_id: &str,
    ) -> Self {
        Self::with_initialize_hold(
            session_id,
            cwd,
            generation,
            profile,
            false,
            Some(native_id),
            AttachPeerMode::RecordPrompt,
        )
        .await
    }

    async fn with_initialize_hold(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
        hold_first_initialize: bool,
        native_id: Option<&str>,
        mode: AttachPeerMode,
    ) -> Self {
        use std::os::unix::process::CommandExt as _;
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let socket_dir = tempfile::TempDir::with_prefix_in("aoe-attach-", "/tmp").unwrap();
        let socket = socket_dir.path().join("runner.sock");
        let native_id = native_id
            .map(str::to_owned)
            .unwrap_or_else(|| format!("native-{session_id}-{generation}"));
        // The child binds and serves the socket: its actual peer credentials,
        // not an unrelated sleeper, must match the retained registry owner.
        let script = r#"
import json, signal, socket, struct, sys
path, sid, native, version, hold, mode = sys.argv[1:]
version, hold, failed = int(version), hold == "true", mode == "failed"
holding_observer = False
termination_requested = False
def terminate(signum, frame):
    global termination_requested
    if holding_observer:
        termination_requested = True
    else:
        raise SystemExit(0)
signal.signal(signal.SIGTERM, terminate)
if mode == "incompatible":
    version -= 1
def read_exact(s, count):
    data = b""
    while len(data) < count:
        part = s.recv(count - len(data))
        if not part:
            assert not data, "partial fixture frame"
            return None
        data += part
    return data
def receive(s):
    size = read_exact(s, 4)
    if size is None:
        return None
    count = struct.unpack(">I", size)[0]
    assert count <= 64 * 1024 * 1024
    return json.loads(read_exact(s, count))
def send(s, body):
    data = json.dumps(body).encode()
    s.sendall(struct.pack(">I", len(data)) + data)
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(path)
listener.listen(2)
print("ready", flush=True)
for attempt in range(2):
    s, _ = listener.accept()
    with s:
        send(s, {"kind": "hello", "control_protocol_version": version, "session_id": sid})
        while True:
            frame = receive(s)
            if frame is None:
                if mode == "incompatible":
                    print("disconnected", flush=True)
                break
            kind = frame["kind"]
            if kind == "attach":
                assert frame["control_protocol_version"] == version
            elif kind == "initialize" and attempt == 0 and hold:
                holding_observer = True
                print("entered", flush=True)
                assert receive(s) is None, "observer retirement sent native management input"
                print("disconnected", flush=True)
                holding_observer = False
                if termination_requested:
                    raise SystemExit(0)
                break
            elif kind == "initialize":
                caps = {"promptCapabilities": {"image": True}} if mode == "record" else {}
                if mode.startswith("fork-"):
                    caps["sessionCapabilities"] = {"fork": {}}
                send(s, {"kind": "initialized", "result": {"protocolVersion": 1, "agentCapabilities": caps}})
            elif kind == "resume_session":
                send(s, {"kind": "session_ready", "acp_session_id": native,
                         "result": {}, "native_channel": {"state": "available"}, "adapter_frames": 0})
                send(s, {"kind": "notify", "method": "_aoe/session_replayed", "params": {}})
                print("resumed", flush=True)
                if failed:
                    send(s, {"kind": "prompt_completed", "prompt_req_id": 77,
                             "outcome": {"status": "error", "code": -32603,
                                         "message": "original failed main", "data": None}})
                    send(s, {"kind": "notify", "method": "session/update", "params": {
                        "sessionId": native, "update": {"sessionUpdate": "usage_update",
                        "used": 10, "size": 100, "cost": {"amount": 0.1, "currency": "USD"}}}})
                if hold:
                    completion = sys.stdin.readline()
                    assert completion in ("complete\n", "complete-trailer\n")
                    send(s, {"kind": "notify", "method": "session/update", "params": {
                        "sessionId": native, "update": {"sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "original producer completed"}}}})
                    send(s, {"kind": "prompt_completed", "prompt_req_id": 77,
                             "outcome": {"status": "completed", "stop_reason": "end_turn"}})
                    if completion == "complete-trailer\n":
                        send(s, {"kind": "notify", "method": "session/update", "params": {
                            "sessionId": native, "update": {"sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "after the retained completion"}}}})
            elif mode.startswith("fork-") and kind == "establish_session":
                assert frame["method"] == "session/fork", "never create a replacement or refork"
                assert frame["request"]["sessionId"] == native
                print("prompt:" + json.dumps(frame["request"]), flush=True)
                assert sys.stdin.readline() == "complete\n"
                send(s, {"kind": "handshake_failed", "method": "session/fork",
                         "origin": "native_response" if mode == "fork-native" else "local_transport",
                         "error": {"code": -32603, "message": "original fork rejected"}})
            elif mode == "record" and kind == "prompt":
                print("prompt:" + json.dumps(frame["request"]), flush=True)
                send(s, {"kind": "prompt_started", "prompt_req_id": 78})
                assert sys.stdin.readline() == "complete\n"
                send(s, {"kind": "prompt_completed", "prompt_req_id": 78,
                         "outcome": {"status": "completed", "stop_reason": "end_turn"}})
            elif failed and kind == "prompt":
                send(s, {"kind": "prompt_started", "prompt_req_id": 78})
                send(s, {"kind": "prompt_completed", "prompt_req_id": 78,
                         "outcome": {"status": "completed", "stop_reason": "end_turn"}})
            elif kind == "prompt":
                request = frame["request"]
                assert request["sessionId"] == native
                text = "".join(part["text"] for part in request["prompt"] if part.get("type") == "text")
                send(s, {"kind": "prompt_started", "prompt_req_id": 101})
                send(s, {"kind": "notify", "method": "session/update", "params": {
                    "sessionId": request["sessionId"], "update": {"sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "control peer received: " + text}}}})
                send(s, {"kind": "prompt_completed", "prompt_req_id": 101,
                    "outcome": {"status": "completed", "stop_reason": "end_turn"}})
            else:
                raise AssertionError("unexpected attach request: " + kind)
"#;
        let mut command = std::process::Command::new("python3");
        command
            .args(["-u", "-c", script])
            .arg(crate::process::worker::control_socket_sibling(&socket))
            .args([session_id, &native_id])
            .arg(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION.to_string())
            .arg(hold_first_initialize.to_string())
            .arg(match &mode {
                AttachPeerMode::Normal => "normal",
                AttachPeerMode::FailedMain => "failed",
                AttachPeerMode::IncompatibleHello(_) => "incompatible",
                AttachPeerMode::RecordPrompt => "record",
                AttachPeerMode::ForkFailure { native: true } => "fork-native",
                AttachPeerMode::ForkFailure { native: false } => "fork-local",
            })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0);
        let (mut child, pid, completion, stdout) =
            if matches!(&mode, AttachPeerMode::IncompatibleHello(_)) {
                let mut child = tokio::process::Command::from(command)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let pid = child.id().unwrap();
                let stdout = child.stdout.take().unwrap();
                (HeldChild::Constructor(Some(child)), pid, None, stdout)
            } else {
                let mut child = command.spawn().unwrap();
                let pid = child.id();
                let completion = child.stdin.take();
                let stdout =
                    tokio::process::ChildStdout::from_std(child.stdout.take().unwrap()).unwrap();
                (HeldChild::Retained(child), pid, completion, stdout)
            };
        let mut lines = BufReader::new(stdout).lines();
        let ready =
            tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await;
        if !matches!(&ready, Ok(Ok(Some(line))) if line == "ready") {
            match &mut child {
                HeldChild::Retained(child) => {
                    let _ = child.kill();
                    child
                        .wait()
                        .expect("reap original child before publication");
                }
                HeldChild::Constructor(Some(child)) => {
                    let _ = child.kill().await;
                    child
                        .wait()
                        .await
                        .expect("reap original constructor before publication");
                }
                HeldChild::Constructor(None) => unreachable!("original child has not transferred"),
            }
            panic!("fixture did not bind its actual child-owned socket: {ready:?}");
        }
        // Read kernel identity only after final startup, while retaining the original Child.
        // Ready is a scheduling barrier, not an ownership attestation.
        let mut record = WorkerRecord::new(
            session_id.into(),
            pid,
            socket,
            "test-agent-acp".into(),
            "test-agent".into(),
            cwd.into(),
            None,
            vec![],
            vec![],
            Some(native_id.clone()),
            profile.map(str::to_owned),
        )
        .with_generation(generation);
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        record.scope = worker_registry::ScopeOwnership::Owned {
            unit: format!("aoe-attach-{session_id}-{generation}.scope"),
        };
        let identity = RunnerIdentity::from_record(&record);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (disconnected_tx, disconnected) = tokio::sync::oneshot::channel();
        let (resumed_tx, resumed) = mpsc::channel(2);
        let (prompt_tx, prompts) = mpsc::channel(2);
        let peer = tokio::spawn(async move {
            let mut entered_tx = Some(entered_tx);
            let mut disconnected_tx = Some(disconnected_tx);
            while let Some(line) = lines.next_line().await.unwrap() {
                match line.as_str() {
                    "entered" => {
                        entered_tx.take().unwrap().send(()).unwrap();
                    }
                    "disconnected" => {
                        disconnected_tx.take().unwrap().send(()).unwrap();
                    }
                    "resumed" => {
                        resumed_tx.send(native_id.clone()).await.unwrap();
                    }
                    value if value.starts_with("prompt:") => {
                        prompt_tx
                            .send(serde_json::from_str(&value["prompt:".len()..]).unwrap())
                            .await
                            .unwrap();
                    }
                    _ => panic!("unexpected fixture observation: {line}"),
                }
            }
        });
        let mut runner = Self {
            record,
            identity,
            entered: Some(entered),
            disconnected: Some(disconnected),
            completion,
            resumed,
            prompts,
            trailer: false,
            peer,
            child,
            _socket_dir: socket_dir,
        };
        use futures_util::FutureExt as _;
        let prepared = std::panic::AssertUnwindSafe(async {
            assert!(identity.birth_fingerprint.is_some());
            if let AttachPeerMode::IncompatibleHello(lease) = &mode {
                let HeldChild::Constructor(child) = &mut runner.child else {
                    unreachable!()
                };
                lease.record_spawned_child(
                    child.take().unwrap(),
                    identity,
                    tokio::sync::watch::channel(None).0,
                );
            }
            worker_registry::save(&runner.record).unwrap();
        })
        .catch_unwind()
        .await;
        if let Err(panic) = prepared {
            if let AttachPeerMode::IncompatibleHello(lease) = &mode {
                runner.cleanup_constructor(lease).await;
            }
            std::panic::resume_unwind(panic);
        }
        runner
    }

    /// Sends one more chunk after the completion, so a test can wait on the frames
    /// being processed in order before asserting that the completion did nothing.
    pub(crate) fn with_trailing_chunk(mut self) -> Self {
        self.trailer = true;
        self
    }

    pub(crate) async fn entered(&mut self) {
        self.entered.take().unwrap().await.unwrap();
    }

    pub(crate) async fn disconnected(&mut self) {
        self.disconnected.take().unwrap().await.unwrap();
    }

    /// Observe an actual ResumeSession request after its SessionReady was written.
    pub(crate) async fn resumed_session(&mut self) -> String {
        self.resumed.recv().await.unwrap()
    }

    pub(crate) async fn next_prompt(&mut self) -> serde_json::Value {
        self.prompts.recv().await.unwrap()
    }

    pub(crate) fn complete_turn(&mut self) {
        use std::io::Write as _;
        self.completion
            .take()
            .unwrap()
            .write_all(if self.trailer {
                b"complete-trailer\n"
            } else {
                b"complete\n"
            })
            .unwrap();
    }

    pub(crate) async fn wait_for_constructor(&self, lease: &Lease) {
        let mut waited = lease.test_child_wait_completed();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            waited.wait_for(|outcome| outcome.is_some()),
        )
        .await
        .expect("the original production child waiter completes")
        .unwrap();
        assert_eq!(*outcome, Some(true), "the original child wait succeeds");
    }

    pub(crate) async fn cleanup_constructor(&mut self, lease: &Lease) {
        match &mut self.child {
            HeldChild::Constructor(Some(child)) => {
                let _ = child.kill().await;
                child
                    .wait()
                    .await
                    .expect("reap the untransferred original child");
            }
            HeldChild::Constructor(None) => {
                assert_eq!(lease.spawned_runner(), Some(self.identity));
                crate::acp::runner_lifecycle::SystemProcessControl::default()
                    .kill_group(self.identity);
                self.wait_for_constructor(lease).await;
            }
            HeldChild::Retained(_) => panic!("cleanup requires original constructor custody"),
        }
    }

    pub(crate) fn exit_peer(&mut self) {
        let HeldChild::Retained(child) = &mut self.child else {
            panic!("constructor has transferred its original child");
        };
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

/// Reproduce an owned constructor's genuine control refusal, retaining its
/// reservation at the exact boundary before Drop records producer completion.
pub(crate) async fn refused_owned_constructor<S: BroadcastSink>(
    supervisor: &Supervisor<S>,
    row: &crate::session::Instance,
) -> (ResumeReservation, HeldAttachRunner) {
    let mut reservation = supervisor
        .reserve_spawn(
            &row.id,
            ResumeKind::SpawnFirst,
            worker_registry::ResumeAuthority::Explicit,
        )
        .await
        .unwrap();
    let lease = reservation.lease().clone();
    let mut runner = HeldAttachRunner::incompatible_hello(
        &row.id,
        std::path::Path::new(&row.project_path),
        &lease,
        Some(&row.source_profile),
    )
    .await;
    use futures_util::FutureExt as _;
    let refused = std::panic::AssertUnwindSafe(async {
        runner.record.stored_acp_session_id = None;
        runner.record.scope = worker_registry::ScopeOwnership::Unscoped;
        worker_registry::save(&runner.record).unwrap();
        lease.record_scope(runner.record.scope.clone());
        lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        assert_eq!(lease.spawned_runner(), Some(runner.identity));
        let storage =
            Arc::new(crate::session::Storage::open_reference(&row.source_profile).unwrap());
        let scope = crate::acp::state::NativeObservationScope::capture(row, &storage).unwrap();
        lease.set_admission(Some(super::LaunchAdmission {
            store: storage,
            generation: row.lifecycle_generation,
            namespace: None,
            native_scope: Some(scope),
        }));
        let result = AcpClient::attach(
            runner.record.socket_path.clone(),
            PathBuf::from(&row.project_path),
            Vec::new(),
            String::new(),
            false,
            false,
            AcpSessionId(row.id.clone()),
            None,
            runner.record.agent_key.clone(),
            Some(row.source_profile.clone()),
            Some(tokio::time::Instant::now() + std::time::Duration::from_secs(3)),
            Some(lease.clone()),
            None,
            None,
            false,
        )
        .await;
        let crate::acp::acp_client::AcpError::RetainedRuntimeUnavailable(refusal) = result
            .err()
            .expect("the actual child greets with the prior private protocol")
        else {
            panic!("expected a typed retained control refusal");
        };
        assert_eq!(
            refusal.reason,
            worker_registry::ControlRefusalReason::ProtocolIncompatible
        );
        assert_eq!(refusal.owner, Some(runner.identity));
        tokio::time::timeout(std::time::Duration::from_secs(10), runner.disconnected())
            .await
            .expect("the refused observer closes without native initialization");
        reservation.preserve_refused_owner();
    })
    .catch_unwind()
    .await;
    if let Err(panic) = refused {
        runner.cleanup_constructor(&lease).await;
        std::panic::resume_unwind(panic);
    }
    (reservation, runner)
}

impl Drop for HeldAttachRunner {
    fn drop(&mut self) {
        self.peer.abort();
        if let HeldChild::Constructor(None) = &self.child {
            crate::acp::runner_lifecycle::SystemProcessControl::default().kill_group(self.identity);
        }
    }
}

/// A native JSON-RPC peer, used through the real SDK and optionally a real runner.
pub(crate) struct ScriptedAcpAgent {
    _directory: tempfile::TempDir,
    script: PathBuf,
    capture: PathBuf,
    pid_file: PathBuf,
    leases: Arc<std::sync::Mutex<Vec<Lease>>>,
    native: std::sync::Mutex<
        Option<(
            u32,
            crate::process::ProcessBirthIdentity,
            crate::process::CapturedProcess,
        )>,
    >,
}

impl ScriptedAcpAgent {
    pub(crate) fn new() -> Self {
        let directory = tempfile::TempDir::with_prefix_in("aoe-native-", "/tmp").unwrap();
        let script = directory.path().join("agent.py");
        let capture = directory.path().join("requests.ndjson");
        let pid_file = directory.path().join("native.pid");
        std::fs::write(
            &script,
            r#"
import json, os, sys
if "--version" in sys.argv:
    print("0.99.1")
    sys.exit(0)
capture, pid_file = sys.argv[1:3]
with open(pid_file, "w") as output:
    output.write(str(os.getpid()))
native = None
new_count = 0
modes = {"currentModeId": "default", "availableModes": [
    {"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]}
def send(frame):
    print(json.dumps(frame), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    with open(capture, "a") as output:
        output.write(json.dumps(dict(request, native_pid=os.getpid())) + "\n")
    method, params = request.get("method"), request.get("params", {})
    if "id" not in request:
        continue
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method == "session/new":
        new_count += 1
        native = "native-%s-%s" % (os.getpid(), new_count)
        result = {"sessionId": native, "modes": modes}
    elif method == "session/load":
        native = params["sessionId"]
        result = {"modes": modes}
    elif method == "session/prompt":
        assert params["sessionId"] == native
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": native, "update": {"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "native acknowledged this prompt"}}}})
        result = {"stopReason": "end_turn"}
    elif method == "session/set_mode":
        assert params["sessionId"] == native
        result = {}
    elif method == "session/set_config_option":
        assert params["sessionId"] == native
        result = {"configOptions": []}
    elif method == "session/set_model":
        assert params["sessionId"] == native
        result = {}
    else:
        send({"jsonrpc": "2.0", "id": request["id"],
              "error": {"code": -32601, "message": "unsupported fixture method: " + str(method)}})
        continue
    send({"jsonrpc": "2.0", "id": request["id"], "result": result})
"#,
        )
        .unwrap();
        Self {
            _directory: directory,
            script,
            capture,
            pid_file,
            leases: Default::default(),
            native: Default::default(),
        }
    }

    pub(crate) fn launcher(&self, owned_runner: bool) -> Launcher {
        let script = self.script.clone();
        let capture = self.capture.clone();
        let pid_file = self.pid_file.clone();
        let leases = self.leases.clone();
        let executable = owned_runner.then(cargo_runner_executable);
        Arc::new(move |mut config, session_id| {
            let script = script.clone();
            let capture = capture.clone();
            let pid_file = pid_file.clone();
            let executable = executable.clone();
            if let Some(lease) = config.launch_lease.as_ref() {
                leases.lock().unwrap().push(lease.clone());
            }
            Box::pin(async move {
                config.spec = AgentSpec {
                    command: "python3".into(),
                    args: vec![
                        "-u".into(),
                        script.to_string_lossy().into_owned(),
                        capture.to_string_lossy().into_owned(),
                        pid_file.to_string_lossy().into_owned(),
                    ],
                    description: "native JSON-RPC fixture".into(),
                    env_allowlist: None,
                };
                config.socket_path = if owned_runner {
                    Some(worker_registry::socket_path_for(&session_id.0).unwrap())
                } else {
                    None
                };
                match executable {
                    Some(executable) => {
                        AcpClient::spawn_with_test_runner(config, session_id, executable).await
                    }
                    None => AcpClient::spawn(config, session_id).await,
                }
            })
        })
    }

    pub(crate) fn calls(&self) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(&self.capture).unwrap_or_default();
        let Some((complete, _)) = text.rsplit_once('\n') else {
            return Vec::new();
        };
        complete
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub(crate) async fn started(&self) -> (u32, crate::process::ProcessBirthFingerprint) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let pid = std::fs::read_to_string(&self.pid_file)
                    .ok()
                    .and_then(|pid| pid.parse::<u32>().ok());
                if let Some(pid) = pid {
                    if let Some(birth) = crate::process::process_birth_identity(pid).unwrap() {
                        if let Some(process) =
                            crate::process::CapturedProcess::capture(pid, &birth).unwrap()
                        {
                            let fingerprint = crate::process::process_birth_fingerprint(&birth);
                            let mut native = self.native.lock().unwrap();
                            if let Some((original, original_birth, _)) = native.as_ref() {
                                assert_eq!(
                                    (
                                        *original,
                                        crate::process::process_birth_fingerprint(original_birth),
                                    ),
                                    (pid, fingerprint),
                                    "the native actor was replaced"
                                );
                            } else {
                                *native = Some((pid, birth, process));
                            }
                            return (pid, fingerprint);
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the actual native peer started")
    }

    pub(crate) async fn wait_for_call(&self, method: &str, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while self
                .calls()
                .iter()
                .filter(|call| call["method"] == method)
                .count()
                < count
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("native peer did not receive {count} {method} calls"));
    }

    pub(crate) fn owned_runner(&self) -> RunnerIdentity {
        self.leases
            .lock()
            .unwrap()
            .last()
            .and_then(Lease::spawned_runner)
            .expect("the real constructor captured its physical runner")
    }

    pub(crate) async fn registered_runner<'a>(
        &self,
        id: &'a str,
    ) -> (worker_registry::RegistryGuard<'a>, WorkerRecord) {
        let owner = self.owned_runner();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                {
                    match worker_registry::try_registry_lock(id) {
                        Ok(Some(registry)) => match registry.record() {
                            Ok(Some(record)) => {
                                assert!(
                                    owner.owns_record(&record),
                                    "registration belongs to a different physical runner"
                                );
                                return (registry, record);
                            }
                            Ok(None) => {}
                            Err(error) => panic!("reading registered runner: {error:#}"),
                        },
                        Ok(None) => {}
                        Err(error) if error.is::<worker_registry::RegistryBusy>() => {}
                        Err(error) => panic!("observing runner registry: {error:#}"),
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the exact original runner registered within the fixture budget")
    }

    pub(crate) fn native_reaped(&self) -> bool {
        let identity = self
            .native
            .lock()
            .unwrap()
            .as_ref()
            .map(|(pid, birth, _)| (*pid, crate::process::process_birth_fingerprint(birth)));
        identity.is_some_and(|(pid, birth)| !original_process_present(pid, birth))
    }

    pub(crate) async fn settle<S: BroadcastSink>(&self, supervisor: &Supervisor<S>, id: &str) {
        // A captured signal is fallback cleanup; the qualified wait below proves settlement.
        let _ = supervisor
            .shutdown_and_wait(id, std::time::Duration::from_secs(5))
            .await;
        let native = {
            let native = self.native.lock().unwrap();
            native.as_ref().map(|(pid, birth, process)| {
                let fingerprint = crate::process::process_birth_fingerprint(birth);
                if original_process_present(*pid, fingerprint) {
                    let _ = process.signal(libc::SIGKILL);
                }
                (*pid, fingerprint)
            })
        };
        if let Some((pid, birth)) = native {
            wait_original_reaped(pid, birth).await;
        }
        let owners: Vec<_> = self
            .leases
            .lock()
            .unwrap()
            .iter()
            .filter_map(Lease::spawned_runner)
            .collect();
        let control = crate::acp::runner_lifecycle::SystemProcessControl::default();
        for owner in owners {
            let birth = owner
                .birth_fingerprint
                .expect("fixture runner birth is attested");
            if original_process_present(owner.pid, birth) {
                control.terminate_group(owner);
                let exited = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while original_process_present(owner.pid, birth) {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .is_ok();
                if !exited {
                    control.kill_group(owner);
                }
            }
            wait_original_reaped(owner.pid, birth).await;
        }
        self.native.lock().unwrap().take();
        self.leases.lock().unwrap().clear();
    }
}

impl Drop for ScriptedAcpAgent {
    fn drop(&mut self) {
        if let Some((_, _, process)) = self.native.lock().unwrap().as_ref() {
            let _ = process.signal(libc::SIGKILL);
        }
        for lease in self.leases.lock().unwrap().iter() {
            if let Some(owner) = lease.spawned_runner() {
                crate::acp::runner_lifecycle::SystemProcessControl::default().kill_group(owner);
            }
        }
    }
}

fn cargo_runner_executable() -> PathBuf {
    let candidate = std::env::var_os("AOE_TEST_ACP_RUNNER_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let executable = std::env::current_exe().expect("current Cargo test executable");
            let deps = executable.parent().expect("Cargo test executable parent");
            assert_eq!(
                deps.file_name(),
                Some(std::ffi::OsStr::new("deps")),
                "set AOE_TEST_ACP_RUNNER_EXE to this candidate's freshly built aoe binary"
            );
            let profile = deps.parent().expect("Cargo profile directory");
            let binary = format!("aoe{}", std::env::consts::EXE_SUFFIX);
            if let Some(target) = std::env::var_os("CARGO_TARGET_DIR") {
                let target = PathBuf::from(target);
                let target = if target.is_absolute() {
                    target
                } else {
                    std::env::current_dir()
                        .expect("Cargo test working directory")
                        .join(target)
                };
                target.join(profile.file_name().unwrap()).join(binary)
            } else {
                profile.join(binary)
            }
        });
    assert!(candidate.is_file(),
        "real owned-runner fixture requires this candidate's aoe binary at {}; run cargo build --bin aoe before a targeted --lib run, or supply AOE_TEST_ACP_RUNNER_EXE; full cargo test/nextest builds the integration binary",
        candidate.display());
    candidate
}

pub(crate) fn pause_owned_installation() -> (
    tokio::sync::oneshot::Receiver<Arc<AcpClient>>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    *super::launch::OWNED_INSTALL_GATE.lock().unwrap() = Some((entered, released));
    (waiting, release)
}

fn original_process_present(pid: u32, birth: crate::process::ProcessBirthFingerprint) -> bool {
    crate::process::process_birth_identity(pid)
        .expect("qualified fixture process observation")
        .is_some_and(|current| crate::process::process_birth_fingerprint(&current) == birth)
}

async fn wait_original_reaped(pid: u32, birth: crate::process::ProcessBirthFingerprint) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while original_process_present(pid, birth) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("captured fixture process {pid} was not reaped"));
}

pub(crate) async fn runner_record(id: &str) -> Option<WorkerRecord> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match worker_registry::load_strict(id) {
                Ok(record) => return record,
                Err(error) if error.is::<worker_registry::RegistryBusy>() => {}
                Err(error) => panic!("reading fixture runner record: {error:#}"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture registry observation did not become readable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::AcpWorkerState;
    use tokio::sync::oneshot;

    #[tokio::test]
    #[serial_test::serial]
    async fn stop_request_observes_a_gated_respawn_install_as_running() {
        let supervisor = Arc::new(Supervisor::new(VecSink::new()));
        let id = "gated-respawn-install".to_owned();
        supervisor.test_install_stdio(&id).await;
        let respawning_lease = {
            let mut workers = supervisor.workers.lock().await;
            let handle = workers.get_mut(&id).expect("test worker");
            let (lease, _) = lock_recover(&supervisor.lifecycle)
                .begin_respawn(&handle.lease)
                .expect("running worker can begin a respawn");
            handle.lease = lease.clone();
            lease
        };
        assert_eq!(supervisor.worker_state(&id).await, AcpWorkerState::Resuming);

        let workers_gate = supervisor.workers.lock().await;
        let (install_started_tx, install_started_rx) = oneshot::channel();
        let installing = {
            let supervisor = Arc::clone(&supervisor);
            let id = id.clone();
            tokio::spawn(async move {
                let (client, _events) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{id}")));
                install_started_tx.send(()).expect("test is waiting");
                let mut workers = supervisor.workers.lock().await;
                lock_recover(&supervisor.lifecycle)
                    .install(&respawning_lease, None)
                    .expect("the gated respawn installs before stop admission");
                let handle = workers.get_mut(&id).expect("test worker");
                handle.client = Arc::new(client);
                handle.lease = respawning_lease;
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), install_started_rx)
            .await
            .expect("respawn reaches its gated install")
            .expect("install task remains alive");

        let stopping = {
            let supervisor = Arc::clone(&supervisor);
            let id = id.clone();
            tokio::spawn(async move {
                supervisor
                    .begin_stop_request(&id, "user_stopped", None, false)
                    .await
            })
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !lock_recover(&supervisor.spawn_requests)
            .stop_fences
            .contains_key(&id)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "stop request did not register its fence"
            );
            tokio::task::yield_now().await;
        }
        drop(workers_gate);

        tokio::time::timeout(std::time::Duration::from_secs(3), installing)
            .await
            .expect("respawn install completes")
            .expect("install task does not panic");
        let stop_request = tokio::time::timeout(std::time::Duration::from_secs(3), stopping)
            .await
            .expect("stop request observes the installed worker")
            .expect("stop request task does not panic");
        assert_eq!(supervisor.worker_state(&id).await, AcpWorkerState::Running);
        assert!(!stop_request.cancelled_launch());
        drop(stop_request);
        supervisor.test_remove_worker(&id).await;
    }
}
