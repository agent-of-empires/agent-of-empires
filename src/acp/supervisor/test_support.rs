//! Test hooks and fixtures for driving supervisor lifecycles without real runners.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use super::{
    lock_recover, BroadcastSink, Launcher, ResumeKind, SpawnRequest, Supervisor, WorkerHandle,
    WorkerKind,
};
#[cfg(test)]
use super::{ChannelSink, Persisted, ResumeReservation, ResumeReservationOutcome, SupervisorError};
#[cfg(test)]
use crate::acp::acp_client::SpawnConfig;
use crate::acp::acp_client::{AcpClient, AcpError, TurnTracker};
#[cfg(test)]
use crate::acp::agent_registry::AgentSpec;
use crate::acp::approvals::Nonce;
#[cfg(test)]
use crate::acp::event_store::EventStore;
use crate::acp::runner_lifecycle::{Lease, ProcessControl, RunnerIdentity, Settlement};
use crate::acp::state::{AcpSessionId, Event};
use crate::process::worker_registry::{self, WorkerRecord};

/// A launcher that counts its calls and fails every launch.
pub fn counting_failing_launcher() -> (Launcher, Arc<AtomicUsize>) {
    let launches = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&launches);
    let launcher: Launcher = Arc::new(move |_config, _id| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err::<AcpClient, _>(AcpError::Spawn("test launcher".into())) })
    });
    (launcher, launches)
}

pub struct AgentKeyGate {
    pub before_read: Arc<tokio::sync::Barrier>,
    pub after_read: Arc<tokio::sync::Barrier>,
}

impl<S: BroadcastSink> Supervisor<S> {
    pub fn test_gate_prompt_publish(&self, gate: Arc<tokio::sync::Barrier>) {
        *self.prompt_publish_gate.lock().unwrap() = Some(gate);
    }

    /// Parks a prompt publish, journaled or not, on the gate's two waits.
    #[cfg(any(test, debug_assertions))]
    pub(super) async fn pass_prompt_publish_gate(&self) {
        let gate = self.prompt_publish_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.wait().await;
            gate.wait().await;
        }
    }

    pub fn test_gate_agent_key(&self, gate: AgentKeyGate) {
        *self.agent_key_gate.lock().unwrap() = Some(gate);
    }

    pub fn with_process_control(mut self, control: Arc<dyn ProcessControl>) -> Self {
        self.process_control = control;
        self
    }

    /// A test's home is deleted under a running `npm ci`, which then fills it again.
    pub fn without_adapter_installs(mut self) -> Self {
        self.adapter_installer = None;
        self
    }

    pub fn with_launcher(mut self, launcher: Launcher) -> Self {
        self.launcher = launcher;
        self.adapter_installer = None;
        self
    }

    pub fn with_adapter_installer(mut self, installer: super::AdapterInstaller) -> Self {
        self.adapter_installer = Some(installer);
        self
    }

    pub fn test_cancel_requested(&self, lease: &Lease) -> bool {
        lock_recover(&self.lifecycle)
            .cancel_requested(lease)
            .is_some()
    }

    /// What the drain task records for a worker that failed before establishing a session.
    pub fn note_startup_failure(&self, session_id: &str) {
        lock_recover(&self.startup_failures).insert(session_id.to_string());
    }

    /// Leave the session mid-teardown, where an unproven settlement parks it.
    pub fn test_hold_stopping(&self, session_id: &str) -> Option<Lease> {
        lock_recover(&self.lifecycle).adopt_for_stop(session_id)
    }

    /// Leave the session mid-start, as an explicit resume does before its worker is ready.
    pub fn test_hold_starting(&self, session_id: &str) -> Lease {
        lock_recover(&self.lifecycle)
            .admit(session_id, ResumeKind::Spawn)
            .expect("admit")
    }

    /// Finish a start `test_hold_starting` left open, as installation does.
    pub fn test_finish_starting(&self, lease: &Lease) {
        lock_recover(&self.lifecycle)
            .install(lease, None)
            .expect("install");
    }

    /// Land a command-recording worker on a start `test_hold_starting` left open, as a resume
    /// does once its worker is ready, waking anyone waiting for it.
    pub async fn test_land_worker_cmd_recording(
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
                container: None,
                pinned: None,
            },
        );
        drop(workers);
        self.worker_notify.notify_waiters();
        cmds
    }

    /// End a teardown `test_hold_stopping` left open.
    pub fn test_settle_stopping(&self, lease: &Lease) {
        lock_recover(&self.lifecycle).settle(lease, Settlement::Proven);
    }

    /// Reports each session a `wait_for_worker` call starts parking on.
    pub fn watch_worker_waits(&self) -> broadcast::Receiver<String> {
        self.worker_waits.subscribe()
    }

    pub async fn test_flush_worker_commands(&self, session_id: &str) {
        self.client_for_session(session_id)
            .await
            .unwrap()
            .test_flush_commands()
            .await;
    }

    /// Occupy a slot with a fake in-memory worker; returns its epoch.
    pub async fn test_insert_worker(&self, session_id: &str) -> u64 {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{session_id}")));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await
            .epoch()
    }

    /// Make an installed fake worker's proxy claim `rate_limit`.
    #[cfg(any(test, debug_assertions))]
    pub async fn test_claim_rate_limit(&self, session_id: &str) {
        self.client_for_session(session_id)
            .await
            .expect("worker installed")
            .test_claim_rate_limit();
    }

    /// The turn tracker of an installed fake worker.
    pub async fn test_turns(&self, session_id: &str) -> Arc<TurnTracker> {
        let client = self
            .client_for_session(session_id)
            .await
            .expect("worker installed");
        Arc::clone(client.turns())
    }

    /// Admit a prompt without storing it, as `publish_user_prompt` does first.
    pub fn test_note_admission(
        &self,
        session_id: &str,
    ) -> Option<crate::acp::runner_lifecycle::AdmissionGuard> {
        lock_recover(&self.lifecycle).note_admission(session_id)
    }

    /// Occupy a slot with a fake worker already carrying what a real drain
    /// publishes before the assigned frame reaches the listener: the
    /// agent-assigned id, and the store the launch observed (#4127).
    pub async fn test_insert_worker_with_native_handoff(
        &self,
        session_id: &str,
        acp_session_id: &str,
        store: Option<crate::session::ExecutionBinding>,
    ) -> u64 {
        let (mut client, _tx) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{session_id}")));
        client.conversation_store = store.as_ref().map(|store| store.stores[0].clone());
        client.native_store = store;
        lock_recover(&self.assigned_origins)
            .insert(session_id.to_string(), client.origin_of(acp_session_id));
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

    /// Drop a running fixture's worker and release its lease, as a rate-limit park does.
    pub async fn test_park_worker(&self, session_id: &str) {
        let handle = self.workers.lock().await.remove(session_id);
        let lease = handle.expect("test worker").lease;
        assert!(lock_recover(&self.lifecycle).release_running(&lease));
    }

    /// Replace a fixture's client under a fresh respawn epoch, as a respawn does.
    pub async fn test_respawn_worker(&self, session_id: &str) -> u64 {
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
    pub async fn test_begin_respawn(&self, session_id: &str) {
        let mut workers = self.workers.lock().await;
        let handle = workers.get_mut(session_id).expect("test worker");
        let (respawn, _) = lock_recover(&self.lifecycle)
            .begin_respawn(&handle.lease)
            .expect("fixture is running");
        handle.lease = respawn;
    }

    /// Parks an approval on the session's installed worker; see
    /// `AcpClient::test_park_approval`.
    pub async fn test_park_approval(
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
    pub async fn test_insert_worker_cancel_write_fails(&self, session_id: &str) {
        let (client, _tx) =
            AcpClient::fake_for_test_cancel_write_fails(AcpSessionId(format!("acp-{session_id}")));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await;
    }

    pub async fn test_insert_worker_reset_error(
        &self,
        session_id: &str,
        outcome: crate::acp::acp_client::ResetSessionOutcome,
    ) {
        let (client, _tx) = AcpClient::fake_for_test_reset_error(
            AcpSessionId(format!("acp-{session_id}")),
            outcome,
        );
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await;
    }

    /// Pin `execution` for `agent` on the session's installed fixture worker.
    pub async fn test_pin(
        &self,
        session_id: &str,
        agent: &str,
        execution: crate::acp::agent_profiles::Execution,
    ) {
        self.workers
            .lock()
            .await
            .get_mut(session_id)
            .unwrap()
            .pinned = Some(super::Classified {
            agent: agent.into(),
            execution,
        });
    }

    /// A fake worker whose command loop records every command it receives.
    pub async fn test_insert_worker_cmd_recording(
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
    pub async fn test_insert_worker_prompt_recording(
        &self,
        session_id: &str,
    ) -> Arc<std::sync::Mutex<Vec<String>>> {
        let prompts = Arc::default();
        let (client, _tx, _cmds) = AcpClient::fake_for_test_cmd_recording_with_prompts(
            AcpSessionId(format!("acp-{session_id}")),
            Arc::clone(&prompts),
        );
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await;
        prompts
    }

    /// A fake worker whose session is not assigned yet, as in a fresh start.
    pub async fn test_insert_unassigned_worker(&self, session_id: &str) {
        let (client, _tx, _cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{session_id}")));
        self.test_install_handle(
            session_id,
            client.unassigned_for_test(),
            WorkerKind::Stdio,
            None,
        )
        .await;
    }

    /// Owes `session_id` a `Stopped` with `reason`, as a failed teardown write leaves it.
    pub fn test_owe_stop(&self, session_id: &str, reason: &'static str) {
        lock_recover(&self.orphan_stops)
            .insert(session_id.into(), super::teardown::OrphanStop::owed(reason));
    }

    pub fn test_current_lease(&self, session_id: &str) -> Option<Lease> {
        lock_recover(&self.lifecycle).current_lease(session_id)
    }

    pub async fn test_mark_worker_assigned(&self, session_id: &str) {
        self.client_for_session(session_id)
            .await
            .expect("worker installed")
            .mark_assigned_for_test();
    }

    /// The event a fresh worker publishes once attached; it clears a startup error.
    pub fn test_publish_worker_attached(&self, session_id: &str) {
        self.publish_next(
            session_id,
            &Event::AcpSessionAssigned {
                acp_session_id: format!("acp-{session_id}"),
            },
        );
    }

    pub async fn test_install_attached(&self, session_id: &str, identity: RunnerIdentity) {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.test_install_handle(session_id, client, WorkerKind::Attached, Some(identity))
            .await;
    }

    #[cfg(test)]
    pub(super) async fn test_install_attached_in_container(
        &self,
        session_id: &str,
        identity: RunnerIdentity,
        container: &str,
    ) -> Lease {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.install_test_handle(
            session_id,
            client,
            WorkerKind::Attached,
            Some(identity),
            Some(container.to_string()),
        )
        .await
    }

    pub async fn test_install_attached_without_runner(&self, session_id: &str) {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.test_install_handle(session_id, client, WorkerKind::Attached, None)
            .await;
    }

    #[cfg(test)]
    pub(super) async fn test_install_stdio(&self, session_id: &str) -> Lease {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await
    }

    #[cfg(test)]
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
        let container = match &kind {
            WorkerKind::Runner { spawn_config } => {
                super::launch::enabled_container(spawn_config.sandbox_info.as_ref())
            }
            _ => None,
        };
        self.install_test_handle(session_id, client, kind, identity, container)
            .await
    }

    async fn install_test_handle(
        &self,
        session_id: &str,
        client: AcpClient,
        kind: WorkerKind,
        identity: Option<RunnerIdentity>,
        container: Option<String>,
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
        // As at a real launch, the lease keeps the client for its drain and retirement.
        let client = Arc::new(client);
        lease.retirement().record_client(&client, false);
        workers.insert(
            session_id.to_string(),
            WorkerHandle {
                client,
                native_session_id: None,
                drain_task: tokio::spawn(async {}),
                restart_history: vec![],
                kind,
                launch_epoch: lease.epoch(),
                lease: lease.clone(),
                container,
                pinned: None,
            },
        );
        lease
    }

    /// Drop a fake worker, freeing its capacity slot.
    pub async fn test_remove_worker(&self, session_id: &str) {
        let mut workers = self.workers.lock().await;
        if let Some(handle) = workers.remove(session_id) {
            lock_recover(&self.lifecycle).release_running(&handle.lease);
        }
    }
}

/// In-memory sink that captures published frames.
#[cfg(test)]
#[derive(Default)]
pub(super) struct VecSink {
    pub(super) frames: std::sync::Mutex<Vec<(String, u64, Event)>>,
    pub(super) stale_nonces: std::sync::Mutex<Vec<Nonce>>,
    pub(super) stale_elicitation_nonces: std::sync::Mutex<Vec<Nonce>>,
}

#[cfg(test)]
impl VecSink {
    pub(super) fn new() -> Arc<Self> {
        Arc::default()
    }
}

#[cfg(test)]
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
}

#[cfg(test)]
pub(super) fn stopped_reasons(sink: &VecSink, session_id: &str) -> Vec<String> {
    sink.frames
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _, _)| id == session_id)
        .filter_map(|(_, _, ev)| match ev {
            Event::Stopped { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

/// Runs `hook` when a `Stopped` is written.
#[cfg(test)]
pub(super) struct StoppedHook {
    pub(super) inner: Arc<ChannelSink>,
    pub(super) hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The write the hook ran for is reported as failed.
    pub(super) fail_hooked_write: bool,
}

#[cfg(test)]
impl BroadcastSink for StoppedHook {
    fn publish(&self, id: &str, seq: u64, event: &Event) {
        self.inner.publish(id, seq, event);
    }

    fn publish_persisted(&self, id: &str, seq: u64, event: &Event) -> bool {
        if matches!(event, Event::Stopped { .. }) {
            if let Some(hook) = self.hook.lock().unwrap().take() {
                hook();
            }
        }
        self.inner.publish_persisted(id, seq, event)
    }

    /// Runs the write off the caller's thread, so a hook that blocks it
    /// does not hold the session's seq lock.
    fn queue_persisted(&self, id: &str, seq: u64, event: &Event) -> Persisted {
        let (done, wait) = std::sync::mpsc::channel();
        let hook = if matches!(event, Event::Stopped { .. }) {
            self.hook.lock().unwrap().take()
        } else {
            None
        };
        let fail = hook.is_some() && self.fail_hooked_write;
        let inner = Arc::clone(&self.inner);
        let (id, event) = (id.to_string(), event.clone());
        std::thread::spawn(move || {
            if let Some(hook) = hook {
                hook();
            }
            let _ = done.send(!fail && inner.publish_persisted(&id, seq, &event));
        });
        Persisted::pending(wait)
    }
}

#[cfg(test)]
pub(super) fn channel_sink() -> (
    Arc<ChannelSink>,
    Arc<EventStore>,
    broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
    tempfile::TempDir,
) {
    channel_sink_with_cache(Arc::new(crate::acp::control_cache::ControlStateCache::new()))
}

#[cfg(test)]
pub(super) fn channel_sink_with_cache(
    cache: Arc<crate::acp::control_cache::ControlStateCache>,
) -> (
    Arc<ChannelSink>,
    Arc<EventStore>,
    broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
    tempfile::TempDir,
) {
    let tmp = tempfile::TempDir::new().unwrap();
    let event_store = Arc::new(EventStore::open(&tmp.path().join("acp.db"), 1000).unwrap());
    let (tx, rx) = broadcast::channel(16);
    let sink = Arc::new(ChannelSink::new(tx, event_store.clone(), cache));
    (sink, event_store, rx, tmp)
}

/// Isolate HOME under a short `/tmp` path so runner socket paths stay valid.
pub fn isolate_home() -> (crate::session::test_support::AppDirGuard, tempfile::TempDir) {
    let tmp = tempfile::TempDir::with_prefix_in("aoe-lease-", "/tmp").unwrap();
    let home = crate::session::test_support::isolate_app_dir_at(tmp.path());
    (home, tmp)
}

/// A `work-codex` wrapper of `codex` with a declared store under a hook-supplied HOME. The
/// base `~/.codex` holds a conflicting `base` server; the wrapper store holds `account`.
#[cfg(test)]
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

#[cfg(test)]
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
        // None makes attach ask the host container runtime (#7021).
        container_workdir: Some("/workspace/aoe-test-sandbox".into()),
        workspace_root_identity: None,
    }
}

pub fn spawn_request(session_id: &str) -> SpawnRequest {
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
        fork_origin: None,
        fork_child: None,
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
        account: None,
        minted_host_env: None,
    }
}

#[cfg(test)]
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
            plugin_env: None,
            plugin_adapter: None,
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
pub fn save_agent_record(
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

/// A `sleep` child recorded as the session's runner, in its own process group so stopping the
/// runner signals only the child. Dropping it reaps the child.
pub struct RecordedChild(pub std::process::Child);

impl Drop for RecordedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn save_child_record(session_id: &str) -> RecordedChild {
    use std::os::unix::process::CommandExt;
    let child = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, child.id(), socket);
    record.runner_identity = None;
    worker_registry::save(&record).unwrap();
    RecordedChild(child)
}

#[cfg(test)]
pub(crate) fn save_record(session_id: &str, pid: u32, generation: u64) {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, pid, socket).with_generation(generation);
    record.runner_identity = None;
    worker_registry::save(&record).unwrap();
}

#[cfg(test)]
pub(crate) fn attested_test_birth(
    pid: u32,
    generation: u64,
) -> crate::process::ProcessBirthIdentity {
    crate::process::ProcessBirthIdentity {
        boot_id: "supervisor-test-boot".into(),
        start_id: format!("supervisor-test:{pid}:{generation}"),
    }
}

#[cfg(test)]
pub(crate) fn attested_test_identity(pid: u32, generation: u64) -> RunnerIdentity {
    RunnerIdentity {
        pid,
        generation,
        birth_fingerprint: Some(crate::process::process_birth_fingerprint(
            &attested_test_birth(pid, generation),
        )),
    }
}

#[cfg(test)]
pub(crate) fn save_attested_test_record(session_id: &str, pid: u32, generation: u64) {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, pid, socket).with_generation(generation);
    record.runner_identity = Some(attested_test_birth(pid, generation));
    record.scope = worker_registry::ScopeOwnership::Unscoped;
    worker_registry::save(&record).unwrap();
}

/// Holds a gated launch until the test opens it.
#[derive(Default)]
pub struct Gate {
    pub entered: Arc<tokio::sync::Notify>,
    pub open: Arc<tokio::sync::Notify>,
}

/// Freeze the fake producer's proof, then park before registry publication.
/// Event senders are retained so drains never see a close.
#[cfg(test)]
pub(super) fn gated_launcher(gate: &Gate, pid: u32) -> Launcher {
    let entered = Arc::clone(&gate.entered);
    let open = Arc::clone(&gate.open);
    let senders: Arc<std::sync::Mutex<Vec<mpsc::Sender<Event>>>> = Default::default();
    Arc::new(move |config: SpawnConfig, session_id: AcpSessionId| {
        let entered = Arc::clone(&entered);
        let open = Arc::clone(&open);
        let senders = Arc::clone(&senders);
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
                    let (client, tx) = AcpClient::fake_for_test(session_id);
                    senders.lock().unwrap().push(tx);
                    Ok(client.with_runner_pid(pid))
                }
            }
        })
    })
}

/// Park after the runner record exists but before the handshake returns.
pub fn recording_gated_launcher(
    gate: &Gate,
    pid: u32,
    session_id: &str,
    native_id: &str,
    runner_identity: Option<crate::process::ProcessBirthIdentity>,
) -> (Launcher, Arc<std::sync::atomic::AtomicBool>) {
    let (client, sender, deleted) =
        AcpClient::fake_for_test_recording(AcpSessionId(session_id.into()));
    let client = Arc::new(std::sync::Mutex::new(Some(client)));
    let entered = gate.entered.clone();
    let open = gate.open.clone();
    let native_id = native_id.to_owned();
    let launcher: Launcher = Arc::new(move |config, session_id| {
        let client = client.clone();
        let entered = entered.clone();
        let open = open.clone();
        let native_id = native_id.clone();
        let sender = sender.clone();
        let runner_identity = runner_identity.clone();
        Box::pin(async move {
            let _sender = sender;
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

#[cfg(test)]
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
pub struct ObservedProcessControl {
    inner: crate::acp::runner_lifecycle::SystemProcessControl,
    signals: std::sync::Mutex<Vec<(RunnerIdentity, &'static str)>>,
    scopes: std::sync::Mutex<Vec<worker_registry::ScopeOwnership>>,
}

impl ObservedProcessControl {
    pub fn signals(&self) -> Vec<(RunnerIdentity, &'static str)> {
        self.signals.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn scopes(&self) -> Vec<worker_registry::ScopeOwnership> {
        self.scopes.lock().unwrap().clone()
    }
}

impl ProcessControl for ObservedProcessControl {
    fn is_alive(&self, identity: RunnerIdentity) -> bool {
        self.inner.is_alive(identity)
    }

    fn terminate_group(&self, identity: RunnerIdentity) -> bool {
        self.signals.lock().unwrap().push((identity, "TERM"));
        self.inner.terminate_group(identity)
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

/// A real child identity and compatible control socket. The first initialize stays
/// unanswered until its exact connection closes. The second resumes the same turn.
pub struct HeldAttachRunner {
    pub record: WorkerRecord,
    pub identity: RunnerIdentity,
    entered: Option<tokio::sync::oneshot::Receiver<()>>,
    disconnected: Option<tokio::sync::oneshot::Receiver<()>>,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
    resumed: mpsc::Receiver<String>,
    trailer: Arc<std::sync::atomic::AtomicBool>,
    peer: tokio::task::JoinHandle<()>,
    child: std::process::Child,
    _socket_dir: tempfile::TempDir,
}

impl HeldAttachRunner {
    pub fn new(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
    ) -> Self {
        Self::with_initialize_hold(session_id, cwd, generation, profile, true)
    }

    /// Complete both real attach handshakes without an outstanding native prompt.
    pub fn ready(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
    ) -> Self {
        Self::with_initialize_hold(session_id, cwd, generation, profile, false)
    }

    fn with_initialize_hold(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
        hold_first_initialize: bool,
    ) -> Self {
        use crate::acp::control_protocol::{self, ControlBody, PromptOutcome};
        use std::os::unix::process::CommandExt as _;

        let socket_dir = tempfile::TempDir::with_prefix_in("aoe-attach-", "/tmp").unwrap();
        let socket = socket_dir.path().join("runner.sock");
        let listener =
            tokio::net::UnixListener::bind(crate::process::worker::control_socket_sibling(&socket))
                .unwrap();
        let child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let native_id = format!("native-{session_id}-{generation}");
        let mut record = WorkerRecord::new(
            session_id.into(),
            child.id(),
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
        record.scope = worker_registry::ScopeOwnership::Owned {
            unit: format!("aoe-attach-{session_id}-{generation}.scope"),
        };
        let identity = RunnerIdentity::from_record(&record);
        assert!(identity.birth_fingerprint.is_some());
        worker_registry::save(&record).unwrap();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (disconnected_tx, disconnected) = tokio::sync::oneshot::channel();
        let (completion, completion_rx) = tokio::sync::oneshot::channel();
        let (resumed_tx, resumed) = mpsc::channel(2);
        let trailer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let peer_trailer = trailer.clone();
        let id = session_id.to_owned();
        let peer = tokio::spawn(async move {
            let mut entered_tx = Some(entered_tx);
            let mut disconnected_tx = Some(disconnected_tx);
            let mut completion_rx = Some(completion_rx);
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                control_protocol::write_frame(
                    &mut stream,
                    &ControlBody::Hello {
                        control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                        session_id: id.clone(),
                    },
                )
                .await
                .unwrap();
                while let Some(frame) = control_protocol::read_frame(&mut stream).await.unwrap() {
                    match frame {
                        ControlBody::Attach {
                            control_protocol_version,
                        } => {
                            assert_eq!(
                                control_protocol_version,
                                control_protocol::CONTROL_PROTOCOL_VERSION
                            );
                        }
                        ControlBody::Initialize { .. } if attempt == 0 && hold_first_initialize => {
                            entered_tx.take().unwrap().send(()).unwrap();
                            // A failed observation may close only this connection.
                            assert_eq!(
                                control_protocol::read_frame(&mut stream).await.unwrap(),
                                None,
                                "timeout/drop must not cancel, close, or delete the producer turn"
                            );
                            disconnected_tx.take().unwrap().send(()).unwrap();
                            break;
                        }
                        ControlBody::Initialize { .. } => {
                            control_protocol::write_frame(
                                &mut stream,
                                &ControlBody::Initialized {
                                    result: serde_json::json!({
                                        "protocolVersion": 1,
                                        "agentCapabilities": {}
                                    }),
                                },
                            )
                            .await
                            .unwrap();
                        }
                        ControlBody::ResumeSession => {
                            control_protocol::write_frame(
                                &mut stream,
                                &ControlBody::SessionReady {
                                    acp_session_id: native_id.clone(),
                                    result: serde_json::json!({}),
                                    adapter_frames: 0,
                                    turn_signals_kept: true,
                                },
                            )
                            .await
                            .unwrap();
                            resumed_tx.send(native_id.clone()).await.unwrap();
                            if !hold_first_initialize {
                                continue;
                            }
                            completion_rx.take().unwrap().await.unwrap();
                            control_protocol::write_frame(
                                &mut stream,
                                &ControlBody::Notify {
                                    method: "session/update".into(),
                                    params: serde_json::json!({
                                        "sessionId": native_id,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": {
                                                "type": "text",
                                                "text": "original producer completed"
                                            }
                                        }
                                    }),
                                },
                            )
                            .await
                            .unwrap();
                            control_protocol::write_frame(
                                &mut stream,
                                &ControlBody::PromptCompleted {
                                    prompt_req_id: 77,
                                    outcome: PromptOutcome::Completed {
                                        stop_reason: Some("end_turn".into()),
                                    },
                                },
                            )
                            .await
                            .unwrap();
                            if peer_trailer.load(std::sync::atomic::Ordering::SeqCst) {
                                control_protocol::write_frame(
                                    &mut stream,
                                    &ControlBody::Notify {
                                        method: "session/update".into(),
                                        params: serde_json::json!({
                                            "sessionId": native_id,
                                            "update": {
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": {
                                                    "type": "text",
                                                    "text": "after the retained completion"
                                                }
                                            }
                                        }),
                                    },
                                )
                                .await
                                .unwrap();
                            }
                        }
                        frame => panic!("unexpected attach request: {frame:?}"),
                    }
                }
            }
        });
        Self {
            record,
            identity,
            entered: Some(entered),
            disconnected: Some(disconnected),
            completion: Some(completion),
            resumed,
            trailer,
            peer,
            child,
            _socket_dir: socket_dir,
        }
    }

    /// Sends one more chunk after the completion, so a test can wait on the frames
    /// being processed in order before asserting that the completion did nothing.
    pub fn with_trailing_chunk(self) -> Self {
        self.trailer
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    pub async fn entered(&mut self) {
        self.entered.take().unwrap().await.unwrap();
    }

    pub async fn disconnected(&mut self) {
        self.disconnected.take().unwrap().await.unwrap();
    }

    /// Observe an actual ResumeSession request after its SessionReady was written.
    pub async fn resumed_session(&mut self) -> String {
        self.resumed.recv().await.unwrap()
    }

    pub fn complete_turn(&mut self) {
        self.completion.take().unwrap().send(()).unwrap();
    }
}

impl Drop for HeldAttachRunner {
    fn drop(&mut self) {
        self.peer.abort();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
