//! Supervisor lifecycle hooks and managed runner fixtures.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::broadcast;

use super::{
    lock_recover, BroadcastSink, ChannelSink, Launcher, ResumeKind, ResumeReservation,
    SpawnRequest, Supervisor, SupervisorError, WorkerHandle, WorkerKind,
};
use crate::acp::acp_client::{AcpClient, AcpError, SpawnConfig, TestRunner, TurnTracker};
use crate::acp::agent_registry::AgentSpec;
use crate::acp::approvals::Nonce;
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
        row: &crate::session::Instance,
        lease: &Lease,
    ) -> Arc<std::sync::Mutex<Vec<&'static str>>> {
        let (client, _tx, cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{}", row.id)));
        client.test_observe_native_ready();
        let mut workers = self.workers.lock().await;
        lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        self.test_finish_starting(lease);
        self.test_bind_native_scope(lease, row);
        workers.insert(
            row.id.clone(),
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
    /// Pause only the exact installed worker's next dequeue, never publication alone.
    pub async fn test_pause_drain(
        &self,
        expected: &Lease,
        expected_client: &Arc<AcpClient>,
    ) -> anyhow::Result<super::teardown::TestDrainPause> {
        let (pause, acknowledged) = {
            let workers = self.workers.lock().await;
            let handle = workers
                .get(expected.session_id())
                .ok_or_else(|| anyhow::anyhow!("original worker is no longer installed"))?;
            anyhow::ensure!(
                handle.lease == *expected && Arc::ptr_eq(&handle.client, expected_client),
                "receive pause cannot substitute a replacement worker"
            );
            handle.lease.retirement().request_test_receive_pause()?
        };
        // The release guard already exists; cancellation while awaiting ACK cannot strand recv.
        acknowledged
            .await
            .map_err(|_| anyhow::anyhow!("original drain ended before receive-boundary ACK"))?;
        Ok(pause)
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

    /// The drain's minimal requeue signal; it does not grant native creation.
    pub fn note_startup_requeue(&self, session_id: &str) {
        lock_recover(&self.startup_requeues).insert(session_id.to_string(), None);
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

    pub fn test_with_lifecycle_lock(&self, f: impl FnOnce()) {
        let _lifecycle = lock_recover(&self.lifecycle);
        f();
    }

    pub fn test_abandon_attach(&self, session_id: &str) {
        let mut lifecycle = lock_recover(&self.lifecycle);
        let lease = lifecycle
            .admit(session_id, ResumeKind::Attach)
            .expect("admit attach");
        assert!(lifecycle.abandon(&lease));
    }

    pub fn test_set_max_concurrent_workers(&mut self, limit: u32) {
        self.max_concurrent_workers = limit;
    }
    /// What the drain task records for a worker that failed before establishing a session.
    pub fn note_startup_failure(&self, session_id: &str) {
        lock_recover(&self.startup_failures).insert(session_id.to_string());
    }
    pub fn test_gate_prompt_publish(&self, gate: Arc<tokio::sync::Barrier>) {
        *self.prompt_publish_gate.lock().unwrap() = Some(gate);
    }

    pub fn test_gate_agent_key(&self, gate: AgentKeyGate) {
        *self.agent_key_gate.lock().unwrap() = Some(gate);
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
        let client = self
            .workers
            .lock()
            .await
            .get(session_id)
            .expect("installed worker under test")
            .client
            .clone();
        client.test_flush_commands().await;
    }

    pub async fn test_assert_installed_client(&self, id: &str, original: &Arc<AcpClient>) {
        let installed = self
            .client_for_session(id)
            .await
            .expect("effective installed client");
        assert!(
            Arc::ptr_eq(&installed, original),
            "installation replaced the original SDK client"
        );
    }

    pub fn test_bind_native_scope(&self, lease: &Lease, row: &crate::session::Instance) {
        assert_eq!(self.running_lease(&row.id).as_ref(), Some(lease));
        assert!(lease.admission().is_none(), "fixture already bound");
        let storage =
            Arc::new(crate::session::Storage::open_reference(&row.source_profile).unwrap());
        let scope = crate::acp::state::NativeObservationScope::capture(row, &storage).unwrap();
        lease.set_admission(Some(super::LaunchAdmission {
            establishment: None,
            store: storage,
            generation: row.lifecycle_generation,
            namespace: None,
            native_scope: Some(scope),
        }));
    }

    /// Occupy a slot with a fake in-memory worker; returns its epoch.
    pub async fn test_insert_worker(&self, session_id: &str) -> u64 {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(format!("acp-{session_id}")));
        self.test_install_handle(session_id, client, WorkerKind::Stdio, None)
            .await
            .epoch()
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

    /// Make an installed fake worker's proxy claim `rate_limit`.
    #[cfg(any(test, debug_assertions))]
    pub async fn test_claim_rate_limit(&self, session_id: &str) {
        self.client_for_session(session_id)
            .await
            .expect("worker installed")
            .test_claim_rate_limit();
    }

    /// Admit a prompt without storing it, as `publish_user_prompt` does first.
    pub fn test_note_admission(
        &self,
        session_id: &str,
    ) -> Option<crate::acp::runner_lifecycle::AdmissionGuard> {
        lock_recover(&self.lifecycle).note_admission(session_id)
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

    /// The turn tracker of an installed fake worker.
    pub async fn test_turns(&self, session_id: &str) -> Arc<TurnTracker> {
        let client = self
            .client_for_session(session_id)
            .await
            .expect("worker installed");
        Arc::clone(client.turns())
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
    pub async fn test_insert_worker_cancel_write_fails(&self, row: &crate::session::Instance) {
        let (client, _tx) =
            AcpClient::fake_for_test_cancel_write_fails(AcpSessionId(format!("acp-{}", row.id)));
        self.test_install_native_fixture(row, client).await;
    }

    pub async fn test_insert_worker_reset_error(
        &self,
        row: &crate::session::Instance,
        outcome: crate::acp::acp_client::ResetSessionOutcome,
    ) {
        let (client, _tx) =
            AcpClient::fake_for_test_reset_error(AcpSessionId(format!("acp-{}", row.id)), outcome);
        self.test_install_native_fixture(row, client).await;
    }

    pub async fn test_insert_native_worker_cmd_recording(
        &self,
        row: &crate::session::Instance,
    ) -> Arc<std::sync::Mutex<Vec<&'static str>>> {
        let (client, _tx, cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{}", row.id)));
        self.test_install_native_fixture(row, client).await;
        cmds
    }

    /// A usable Native command recorder owned by an attested fixture runner.
    pub async fn test_insert_attested_native_worker_cmd_recording(
        &self,
        row: &crate::session::Instance,
        identity: RunnerIdentity,
    ) -> Arc<std::sync::Mutex<Vec<&'static str>>> {
        let (client, _tx, cmds) =
            AcpClient::fake_for_test_cmd_recording(AcpSessionId(format!("acp-{}", row.id)));
        client.test_observe_native_ready();
        let lease = self
            .test_install_handle(&row.id, client, WorkerKind::Attached, Some(identity))
            .await;
        self.test_bind_native_scope(&lease, row);
        cmds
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

    /// Parks a prompt publish, journaled or not, on the gate's two waits.
    pub(super) async fn pass_prompt_publish_gate(&self) {
        let gate = self.prompt_publish_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.wait().await;
            gate.wait().await;
        }
    }

    /// A fake worker that records the text of every prompt it receives.
    pub async fn test_insert_worker_prompt_recording(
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

    pub fn test_publish_legacy_launch(&self, session_id: &str, launch: Event) {
        self.publish_next(session_id, launch);
    }

    /// The event a fresh worker publishes once attached; it clears a startup error.
    pub fn test_publish_worker_attached(&self, session_id: &str) {
        self.publish_next(
            session_id,
            Event::AcpSessionAssigned {
                connection_ready: true,
                native_subject: None,
                acp_session_id: format!("acp-{session_id}"),
            },
        );
    }
    async fn test_install_native_fixture(&self, row: &crate::session::Instance, client: AcpClient) {
        client.test_observe_native_ready();
        let lease = self
            .test_install_handle(&row.id, client, WorkerKind::Stdio, None)
            .await;
        self.test_bind_native_scope(&lease, row);
    }

    pub async fn test_install_attached(&self, session_id: &str, identity: RunnerIdentity) {
        let (client, _tx) = AcpClient::fake_for_test(AcpSessionId(session_id.into()));
        self.test_install_handle(session_id, client, WorkerKind::Attached, Some(identity))
            .await;
    }

    /// Install a ready attached worker with an applied receipt and a saved Native transcript.
    pub async fn test_install_saved_attached(
        &self,
        row: &crate::session::Instance,
        identity: RunnerIdentity,
        agent: &str,
        attempt: crate::acp::establishment::EstablishmentAttempt,
    ) -> (Lease, tempfile::TempDir) {
        use crate::acp::establishment::{
            EstablishmentPostimage, NativeEstablishmentOutcome, NativeEstablishmentReceipt,
            NativeReplayClosure,
        };
        use crate::session::capture::store;

        let sid = row.acp_session_id.as_deref().unwrap();
        let saved = tempfile::tempdir().unwrap();
        let layout = store::transcript_layout(agent).unwrap();
        let transcript = store::transcript_path(layout, saved.path(), &row.project_path, sid);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(transcript, b"{\"type\":\"user\"}\n").unwrap();
        let postimage = EstablishmentPostimage {
            attempt_id: attempt.id,
            context: attempt.context,
            choice: crate::acp::state::NativeBindingState::capture(row),
        };
        let receipt = Arc::new(NativeEstablishmentReceipt {
            attempt: Arc::new(attempt),
            owner: identity,
            store: Some(crate::session::ExecutionBinding {
                agent: agent.into(),
                stores: vec![saved.path().into()],
                configuration: Vec::new(),
                cwd: row.project_path.clone().into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            transcript_shared_with_cli: None,
            outcome: NativeEstablishmentOutcome::Succeeded {
                session_id: sid.into(),
            },
            replay: NativeReplayClosure {
                notifications: 0,
                closed: true,
                lost: false,
            },
        });
        let (client, _events) = AcpClient::fake_for_test(AcpSessionId(sid.into()));
        let client = client.with_test_applied_receipt(receipt, postimage);
        client.test_observe_native_ready();
        let lease = self
            .test_install_handle(&row.id, client, WorkerKind::Attached, Some(identity))
            .await;
        self.test_bind_native_scope(&lease, row);
        (lease, saved)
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

#[cfg(test)]
pub(super) use capture::{stopped_reasons, VecSink};
pub fn channel_sink() -> (
    Arc<ChannelSink>,
    Arc<EventStore>,
    broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
    tempfile::TempDir,
) {
    channel_sink_with_cache(Arc::new(crate::acp::control_cache::ControlStateCache::new()))
}

pub fn channel_sink_with_cache(
    cache: Arc<crate::acp::control_cache::ControlStateCache>,
) -> (
    Arc<ChannelSink>,
    Arc<EventStore>,
    broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
    tempfile::TempDir,
) {
    let tmp = tempfile::TempDir::new().unwrap();
    let event_store = Arc::new(EventStore::open(&tmp.path().join("acp.db"), 1000, cache).unwrap());
    let (tx, rx) = broadcast::channel(16);
    let sink = Arc::new(ChannelSink::new(tx, event_store.clone()));
    (sink, event_store, rx, tmp)
}

/// Isolate HOME under a short `/tmp` path so runner socket paths stay valid.
pub fn isolate_home() -> (crate::session::test_support::AppDirGuard, tempfile::TempDir) {
    let tmp = tempfile::TempDir::with_prefix_in("aoe-", "/tmp").unwrap();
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

pub fn runner_config(socket_path: PathBuf) -> SpawnConfig {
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
        transcript_cli_agent: None,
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

pub fn worker_record(session_id: &str, pid: u32, socket: PathBuf) -> WorkerRecord {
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
    let child = RecordedChild(
        std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, child.0.id(), socket);
    record.runner_identity = None;
    worker_registry::save(&record).unwrap();
    child
}

pub fn save_record(session_id: &str, pid: u32, generation: u64) {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, pid, socket).with_generation(generation);
    record.runner_identity = None;
    worker_registry::save(&record).unwrap();
}

pub fn attested_test_birth(pid: u32, generation: u64) -> crate::process::ProcessBirthIdentity {
    crate::process::ProcessBirthIdentity {
        boot_id: "supervisor-test-boot".into(),
        start_id: format!("supervisor-test:{pid}:{generation}"),
    }
}

pub fn attested_test_identity(pid: u32, generation: u64) -> RunnerIdentity {
    RunnerIdentity {
        pid,
        generation,
        birth_fingerprint: Some(crate::process::process_birth_fingerprint(
            &attested_test_birth(pid, generation),
        )),
    }
}

pub fn save_attested_test_record(session_id: &str, pid: u32, generation: u64) {
    let socket = worker_registry::socket_path_for(session_id).unwrap();
    let mut record = worker_record(session_id, pid, socket).with_generation(generation);
    record.runner_identity = Some(attested_test_birth(pid, generation));
    record.scope = worker_registry::ScopeOwnership::Unscoped;
    worker_registry::save(&record).unwrap();
}

pub fn request_attested_test_stop(
    session_id: &str,
    identity: RunnerIdentity,
) -> worker_registry::StopIntent {
    save_attested_test_record(session_id, identity.pid, identity.generation);
    worker_registry::request_stop(&worker_registry::load_strict(session_id).unwrap().unwrap())
        .unwrap()
}

/// Holds a gated launch until the test opens it.
#[derive(Default)]
pub struct Gate {
    pub entered: Arc<tokio::sync::Notify>,
    pub open: Arc<tokio::sync::Notify>,
}

/// Freeze the fake producer's proof, then park before registry publication.
/// Event production remains alive until the fake SDK client is shut down.
pub fn gated_launcher(gate: &Gate, pid: u32) -> Launcher {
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
pub fn recording_gated_launcher(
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

pub fn reserve(outcome: Result<Option<ResumeReservation>, SupervisorError>) -> ResumeReservation {
    match outcome.expect("begin_resume must not error") {
        Some(r) => r,
        None => panic!("expected a fresh reservation"),
    }
}

/// Records real process-group signals and exact scope release or emptiness probes.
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

    pub fn scopes(&self) -> Vec<worker_registry::ScopeOwnership> {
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

    fn release_scope(&self, session_id: &str, scopes: &[worker_registry::ScopeOwnership]) -> bool {
        self.scopes.lock().unwrap().extend_from_slice(scopes);
        self.inner.release_scope(session_id, scopes)
    }

    fn scopes_stopped(&self, session_id: &str, scopes: &[worker_registry::ScopeOwnership]) -> bool {
        self.scopes.lock().unwrap().extend_from_slice(scopes);
        self.inner.scopes_stopped(session_id, scopes)
    }
}

enum AttachPeerMode {
    Normal,
    IncompatibleHello(Lease),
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

/// Real child-owned control peer for negative physical-owner and Hello-refusal boundaries.
pub struct HeldAttachRunner {
    pub record: WorkerRecord,
    pub identity: RunnerIdentity,
    disconnected: Option<tokio::sync::oneshot::Receiver<()>>,
    peer: tokio::task::JoinHandle<()>,
    child: HeldChild,
    _retirement_input: Option<tokio::process::ChildStdin>,
    _socket_dir: tempfile::TempDir,
}

impl HeldAttachRunner {
    pub async fn new(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
    ) -> Self {
        Self::physical_peer(session_id, cwd, generation, profile, AttachPeerMode::Normal).await
    }

    pub async fn incompatible_hello(
        session_id: &str,
        cwd: &std::path::Path,
        lease: &Lease,
        profile: Option<&str>,
    ) -> Self {
        Self::physical_peer(
            session_id,
            cwd,
            lease.epoch(),
            profile,
            AttachPeerMode::IncompatibleHello(lease.clone()),
        )
        .await
    }

    async fn physical_peer(
        session_id: &str,
        cwd: &std::path::Path,
        generation: u64,
        profile: Option<&str>,
        mode: AttachPeerMode,
    ) -> Self {
        use std::os::unix::process::CommandExt as _;
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let socket_dir = tempfile::TempDir::with_prefix_in("aoe-attach-", "/tmp").unwrap();
        let socket = socket_dir.path().join("runner.sock");
        // Child socket credentials must match its retained registry owner.
        let script = r#"
import json, socket, struct, sys
path, sid, version, mode = sys.argv[1:]
version = int(version)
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
listener.listen(1)
print("ready", flush=True)
s, _ = listener.accept()
with s:
    send(s, {"kind": "hello", "control_protocol_version": version, "session_id": sid})
    while True:
        frame = receive(s)
        if frame is None:
            print("disconnected", flush=True)
            if mode == "incompatible":
                # Observer EOF does not retire the original owned constructor.
                assert not sys.stdin.read(1), "retirement gate accepts no commands"
            break
        kind = frame["kind"]
        if kind == "attach":
            assert frame["control_protocol_version"] == version
        else:
            raise AssertionError("negative peer cannot establish Native state: " + kind)
    "#;
        let constructor = matches!(&mode, AttachPeerMode::IncompatibleHello(_));
        let mut command = std::process::Command::new("python3");
        command
            .args(["-u", "-c", script])
            .arg(crate::process::worker::control_socket_sibling(&socket))
            .arg(session_id)
            .arg(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION.to_string())
            .arg(match &mode {
                AttachPeerMode::Normal => "normal",
                AttachPeerMode::IncompatibleHello(_) => "incompatible",
            })
            .stdin(if constructor {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .process_group(0);
        let (mut child, pid, stdout, retirement_input) = if constructor {
            let mut child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            let stdout = child.stdout.take().unwrap();
            // Child::wait closes its own stdin. Keep this real EOF gate outside
            // the waiter so only physical retirement can end the refused child.
            let retirement_input = child.stdin.take().unwrap();
            (
                HeldChild::Constructor(Some(child)),
                pid,
                stdout,
                Some(retirement_input),
            )
        } else {
            let mut child = command.spawn().unwrap();
            let pid = child.id();
            let stdout =
                tokio::process::ChildStdout::from_std(child.stdout.take().unwrap()).unwrap();
            (HeldChild::Retained(child), pid, stdout, None)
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
        // Keep original Child custody until its final executable is ready.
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
            None,
            profile.map(str::to_owned),
        )
        .with_generation(generation);
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        let identity = RunnerIdentity::from_record(&record);

        let (disconnected_tx, disconnected) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut disconnected_tx = Some(disconnected_tx);
            while let Some(line) = lines.next_line().await.unwrap() {
                match line.as_str() {
                    "disconnected" => {
                        disconnected_tx.take().unwrap().send(()).unwrap();
                    }
                    _ => panic!("unexpected fixture observation: {line}"),
                }
            }
        });
        let mut runner = Self {
            record,
            identity,
            disconnected: Some(disconnected),
            peer,
            child,
            _retirement_input: retirement_input,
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

    pub async fn disconnected(&mut self) {
        self.disconnected.take().unwrap().await.unwrap();
    }

    pub async fn wait_for_constructor(&self, lease: &Lease) {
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

    pub async fn cleanup_constructor(&mut self, lease: &Lease) {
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
}

/// Reproduce an owned constructor's genuine control refusal, retaining its
/// reservation at the exact boundary before Drop records producer completion.
pub async fn refused_owned_constructor<S: BroadcastSink>(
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
        worker_registry::save(&runner.record).unwrap();
        lease.record_scope(runner.record.scope.clone());
        lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        assert_eq!(lease.spawned_runner(), Some(runner.identity));
        let storage =
            Arc::new(crate::session::Storage::open_reference(&row.source_profile).unwrap());
        let scope = crate::acp::state::NativeObservationScope::capture(row, &storage).unwrap();
        lease.set_admission(Some(super::LaunchAdmission {
            establishment: None,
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
            None, // Hello is refused before any native establishment/store claim.
            None,
            false,
            None,
            None,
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
pub struct ScriptedAcpAgent {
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

impl Default for ScriptedAcpAgent {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedAcpAgent {
    pub fn new() -> Self {
        let directory = tempfile::TempDir::with_prefix_in("aoe-native-", "/tmp").unwrap();
        let script = directory.path().join("agent.py");
        let capture = directory.path().join("requests.ndjson");
        let pid_file = directory.path().join("native.pid");
        std::fs::write(
            &script,
            r#"
import json, os, sys, time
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
        rejection = os.environ.get("AOE_TEST_LOAD_REJECTION")
        if rejection:
            release = os.environ["AOE_TEST_LOAD_RELEASE"]
            deadline = time.monotonic() + 10
            while not os.path.exists(release):
                if time.monotonic() >= deadline:
                    raise RuntimeError("original load rejection was not released")
                time.sleep(0.005)
            send({"jsonrpc": "2.0", "id": request["id"], "error": json.loads(rejection)})
            continue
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

    pub fn launcher(&self, owned_runner: bool) -> Launcher {
        self.launcher_with_runner(owned_runner.then(|| cargo_runner_executable().into()))
    }

    pub fn managed_launcher(&self) -> Launcher {
        let thread = std::thread::current();
        let (command, _) =
            crate::process::runner::test_support::managed_runner::RunnerInspection::prepare(
                self._directory.path(),
                thread.name().expect("managed libtest name"),
            );
        self.launcher_with_runner(Some(command.into()))
    }

    fn launcher_with_runner(&self, runner: Option<TestRunner>) -> Launcher {
        let owned_runner = runner.is_some();
        let script = self.script.clone();
        let capture = self.capture.clone();
        let pid_file = self.pid_file.clone();
        let leases = self.leases.clone();
        Arc::new(move |mut config, session_id| {
            let script = script.clone();
            let capture = capture.clone();
            let pid_file = pid_file.clone();
            let runner = runner.clone();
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
                    plugin_env: None,
                    env_allowlist: None,
                    plugin_adapter: None,
                };
                config.socket_path = if owned_runner {
                    Some(worker_registry::socket_path_for(&session_id.0).unwrap())
                } else {
                    None
                };
                match runner {
                    Some(runner) => {
                        AcpClient::spawn_with_test_runner(config, session_id, runner).await
                    }
                    None => AcpClient::spawn(config, session_id).await,
                }
            })
        })
    }

    pub fn calls(&self) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(&self.capture).unwrap_or_default();
        let Some((complete, _)) = text.rsplit_once('\n') else {
            return Vec::new();
        };
        complete
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub async fn started(&self) -> (u32, crate::process::ProcessBirthFingerprint) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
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
                                        crate::process::process_birth_fingerprint(original_birth)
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

    pub async fn wait_for_call(&self, method: &str, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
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

    pub fn owned_runner(&self) -> RunnerIdentity {
        self.leases
            .lock()
            .unwrap()
            .last()
            .and_then(Lease::spawned_runner)
            .expect("the real constructor captured its physical runner")
    }

    pub async fn registered_runner<'a>(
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

    pub fn native_reaped(&self) -> bool {
        let identity = self
            .native
            .lock()
            .unwrap()
            .as_ref()
            .map(|(pid, birth, _)| (*pid, crate::process::process_birth_fingerprint(birth)));
        identity.is_some_and(|(pid, birth)| !original_process_present(pid, birth))
    }

    pub async fn settle<S: BroadcastSink>(&self, supervisor: &Supervisor<S>, id: &str) {
        // A captured signal is fallback cleanup; the qualified wait below proves settlement.
        let _ = supervisor
            .shutdown_and_wait(id, std::time::Duration::from_secs(5))
            .await;
        let native = {
            let native = self.native.lock().unwrap();
            native.as_ref().map(|(pid, birth, process)| {
                if original_process_present(*pid, crate::process::process_birth_fingerprint(birth))
                {
                    let _ = process.signal(libc::SIGKILL);
                }
                (*pid, crate::process::process_birth_fingerprint(birth))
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
            let directory = executable.parent().expect("Cargo test executable parent");
            let profile = match directory.file_name().and_then(std::ffi::OsStr::to_str) {
                Some("deps") => directory.parent(),
                Some("out") => directory
                    .ancestors()
                    .skip(1)
                    .find(|path| path.file_name() == Some(std::ffi::OsStr::new("build")))
                    .and_then(std::path::Path::parent),
                _ => None,
            }
            .expect("set AOE_TEST_ACP_RUNNER_EXE to this candidate's freshly built aoe binary");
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

pub fn pause_owned_installation() -> (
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

pub async fn wait_original_reaped(pid: u32, birth: crate::process::ProcessBirthFingerprint) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while original_process_present(pid, birth) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("captured fixture process {pid} was not reaped"));
}

pub async fn runner_record(id: &str) -> Option<WorkerRecord> {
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
mod capture {
    use super::*;
    type ReplayPublicationObserver = Arc<dyn Fn(&Event) + Send + Sync>;

    /// Capture completed publications through the actual production persistence path.
    pub(in crate::acp::supervisor) struct VecSink {
        pub(in crate::acp::supervisor) frames: std::sync::Mutex<Vec<(String, u64, Event)>>,
        pub(in crate::acp::supervisor) stale_nonces: std::sync::Mutex<Vec<Nonce>>,
        pub(in crate::acp::supervisor) stale_elicitation_nonces: std::sync::Mutex<Vec<Nonce>>,
        pub(in crate::acp::supervisor) stale_background_agent_ids: std::sync::Mutex<Vec<String>>,
        pub(in crate::acp::supervisor) durable: ChannelSink,
        pub(in crate::acp::supervisor) completed:
            std::sync::Mutex<broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>>,
        pub(in crate::acp::supervisor) before_orphan_query:
            std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        pub(in crate::acp::supervisor) wrap_worker: std::sync::Mutex<
            Option<
                Box<
                    dyn FnOnce(
                            crate::acp::supervisor::WorkerPublication,
                        ) -> crate::acp::supervisor::WorkerPublication
                        + Send,
                >,
            >,
        >,
        pub(in crate::acp::supervisor) worker_queued:
            std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        pub(in crate::acp::supervisor) before_replay:
            std::sync::Mutex<Option<ReplayPublicationObserver>>,
    }

    impl Default for VecSink {
        fn default() -> Self {
            let store =
                Arc::new(EventStore::temporary_for_test(1000).expect("observer event store"));
            let (tx, completed) = broadcast::channel(16);
            Self {
                frames: Default::default(),
                stale_nonces: Default::default(),
                stale_elicitation_nonces: Default::default(),
                stale_background_agent_ids: Default::default(),
                durable: ChannelSink::new(tx, store),
                completed: std::sync::Mutex::new(completed),
                before_orphan_query: Default::default(),
                wrap_worker: Default::default(),
                worker_queued: Default::default(),
                before_replay: Default::default(),
            }
        }
    }

    impl VecSink {
        pub(in crate::acp::supervisor) fn new() -> Arc<Self> {
            Arc::default()
        }

        fn capture_completed(&self) {
            let mut completed = self.completed.lock().unwrap();
            let mut frames = self.frames.lock().unwrap();
            loop {
                match completed.try_recv() {
                    Ok(frame) => {
                        frames.push((frame.session_id, frame.seq, frame.event.as_ref().clone()))
                    }
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(error) => panic!("actual completed observer publication was lost: {error}"),
                }
            }
        }
    }

    impl BroadcastSink for VecSink {
        fn publish(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
        ) {
            self.durable.publish(session_id, seq, data);
            self.capture_completed();
        }
        fn publish_persisted(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
        ) -> bool {
            let stored = self.durable.publish_persisted(session_id, seq, data);
            self.capture_completed();
            stored
        }
        fn queue_persisted(
            &self,
            session_id: &str,
            next_seqs: Arc<crate::acp::supervisor::SeqMap>,
            data: crate::acp::event_sender::AcpEventData,
            expected_seq: Option<u64>,
        ) -> crate::acp::supervisor::Persisted {
            let receipt = self
                .durable
                .queue_persisted(session_id, next_seqs, data, expected_seq);
            self.durable.flush();
            self.capture_completed();
            receipt
        }
        fn queue_prompt(
            &self,
            session_id: &str,
            next_seqs: Arc<crate::acp::supervisor::SeqMap>,
            attachments: &[crate::acp::event_store::AttachmentBlob],
            data: crate::acp::event_sender::AcpEventData,
        ) -> crate::acp::supervisor::Persisted {
            let receipt = self
                .durable
                .queue_prompt(session_id, next_seqs, attachments, data);
            self.durable.flush();
            self.capture_completed();
            receipt
        }
        async fn publish_from_worker(
            &self,
            publication: crate::acp::supervisor::WorkerPublication,
        ) -> Option<crate::acp::supervisor::WorkerPublication> {
            let wrap = self.wrap_worker.lock().unwrap().take();
            let publication = match wrap {
                Some(wrap) => wrap(publication),
                None => publication,
            };
            let result = self.durable.publish_from_worker(publication).await;
            if result.is_none() {
                let queued = self.worker_queued.lock().unwrap().take();
                if let Some(queued) = queued {
                    queued();
                }
            }
            result
        }
        fn publish_replay_from_worker(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
            generation: u64,
            subject: Option<crate::acp::state::NativeEventSubject>,
            replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
        ) -> (u64, bool) {
            let probe = self.before_replay.lock().unwrap().clone();
            if let Some(probe) = probe {
                probe(data.event.as_ref());
            }
            let stored = self
                .durable
                .publish_replay_from_worker(session_id, seq, data, generation, subject, replay);
            self.capture_completed();
            stored
        }
        fn append_contiguous_from_worker(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
        ) -> anyhow::Result<Option<crate::time::Timestamp>> {
            self.durable
                .append_contiguous_from_worker(session_id, seq, data)
        }
        fn broadcast_contiguous_from_worker(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
            generation: u64,
            at: crate::time::Timestamp,
        ) {
            self.durable
                .broadcast_contiguous_from_worker(session_id, seq, data, generation, at);
            self.capture_completed();
        }
        fn establishment_store(&self) -> Option<Arc<EventStore>> {
            self.durable.establishment_store()
        }
        fn clear_session_events(
            &self,
            session_id: &str,
            next_seqs: Arc<crate::acp::supervisor::SeqMap>,
        ) -> anyhow::Result<()> {
            self.durable.clear_session_events(session_id, next_seqs)
        }
        fn unsuccessful_main(
            &self,
            session_id: &str,
        ) -> anyhow::Result<crate::acp::event_store::ControlKnowledge<bool>> {
            self.durable.unsuccessful_main(session_id)
        }
        fn unresolved_background_task_ids(&self, session_id: &str) -> Vec<String> {
            self.durable.unresolved_background_task_ids(session_id)
        }
        fn unresolved_workflow_run_ids(&self, session_id: &str) -> Vec<String> {
            self.durable.unresolved_workflow_run_ids(session_id)
        }
        fn unresolved_background_task_launches(
            &self,
            session_id: &str,
        ) -> anyhow::Result<Vec<crate::acp::state::BackgroundTaskLaunch>> {
            self.durable.unresolved_background_task_launches(session_id)
        }
        fn unresolved_background_agent_launches(
            &self,
            session_id: &str,
        ) -> anyhow::Result<Vec<crate::acp::event_store::UnresolvedBackgroundAgentLaunch>> {
            self.durable
                .unresolved_background_agent_launches(session_id)
        }
        fn record_attachment(
            &self,
            session_id: &str,
            seq: u64,
            blob: &crate::acp::event_store::AttachmentBlob,
        ) -> bool {
            self.durable.record_attachment(session_id, seq, blob)
        }
        fn delete_attachments_for_seq(&self, session_id: &str, seq: u64) {
            self.durable.delete_attachments_for_seq(session_id, seq);
        }
        fn unresolved_approval_nonces(&self, session_id: &str) -> Vec<Nonce> {
            let probe = self.before_orphan_query.lock().unwrap().take();
            if let Some(probe) = probe {
                probe();
            }
            let mut unresolved = self.durable.unresolved_approval_nonces(session_id);
            for nonce in self.stale_nonces.lock().unwrap().iter() {
                if !unresolved.contains(nonce) {
                    unresolved.push(nonce.clone());
                }
            }
            unresolved
        }
        fn unresolved_elicitation_nonces(&self, session_id: &str) -> Vec<Nonce> {
            let mut unresolved = self.durable.unresolved_elicitation_nonces(session_id);
            for nonce in self.stale_elicitation_nonces.lock().unwrap().iter() {
                if !unresolved.contains(nonce) {
                    unresolved.push(nonce.clone());
                }
            }
            unresolved
        }
        fn unresolved_background_agent_ids(&self, session_id: &str) -> Vec<String> {
            let mut unresolved = self.durable.unresolved_background_agent_ids(session_id);
            for id in self.stale_background_agent_ids.lock().unwrap().iter() {
                if !unresolved.contains(id) {
                    unresolved.push(id.clone());
                }
            }
            unresolved
        }
    }

    pub(in crate::acp::supervisor) fn stopped_reasons(
        sink: &VecSink,
        session_id: &str,
    ) -> Vec<String> {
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
}
