//! The drain task: pumps a worker's events into the sink and respawns the
//! worker when its connection ends, within the restart budget.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::agents::{launch_keys, log_wrapper_substitution};

use super::launch::{
    admit_durable_launch, admit_stored_row, apply_claude_store_pin, apply_declared_config_dir,
    await_resume_to_completion, before_session_env, discovery_key, fall_back_after_failure,
    overlay_env, prepare_crash_reload, proxy_degraded_notice, publish_rejection,
    refresh_spawn_model_effort, resolve_mcp_servers, set_up_current, AdapterSetup, McpAgent,
    McpHostEnv, McpPaths, McpSandboxScope, Readmission,
};
use super::teardown::{
    settle_sweeping_if_owed, tear_down_runner, wait_for_exit, OrphanStop, OrphanStops,
};
use super::{
    lock_recover, with_publication_seq, BroadcastSink, Launcher, PendingContextReset,
    ResumeReservation, SeqMap, SharedSet, Supervisor, SupervisorError, WorkerKind, Workers,
    MAX_RESPAWNS_IN_WINDOW, RESPAWN_BACKOFF, RESTART_WINDOW,
};
use crate::acp::acp_client::{AcpClient, AcpError, ControlLoss, SpawnConfig};
use crate::acp::event_sender::{is_provider_observation, AcpEventData, EventScope, SdkEvent};
use crate::acp::mcp_stamp::McpStamp;
use crate::acp::provider_switch::{
    ProviderSwitchCommand, ProviderSwitchFence, ProviderSwitchOutcome, ProviderSwitchReason,
};
use crate::acp::runner_lifecycle::{
    InstallError, Lease, LifecycleTable, PrimeOwnership, ProcessControl, RunnerIdentity,
    SwitchConversation, WorkerPhase,
};

use crate::acp::state::{
    AcpSessionId, Event, IntegrationLostReason, NativeEventOrigin, StartupCause,
};
use crate::process::worker_registry;

/// Bounds recovery of a live runner whose control channel closed.
const CONTROL_REATTACH_ATTEMPTS: u32 = 3;
const CONTROL_REATTACH_DEADLINE: Duration = Duration::from_secs(3);

/// Keep reading through a slow append without unbounded per-session buffering.
const READ_AHEAD_CAPACITY: usize = 256;

#[cfg(any(test, debug_assertions))]
pub static DEFERRED_REGISTRY_OBSERVED: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

#[cfg(any(test, debug_assertions))]
pub struct AdoptedRestartFlockObservation {
    pub lease: Lease,
    pub before_lock: crate::acp::acp_client::SdkTestGate,
    pub contended: tokio::sync::oneshot::Sender<()>,
}

#[cfg(any(test, debug_assertions))]
pub static ADOPTED_RESTART_FLOCK_OBSERVER: std::sync::Mutex<
    Option<AdoptedRestartFlockObservation>,
> = std::sync::Mutex::new(None);

#[cfg(any(test, debug_assertions))]
pub struct PublicationFlockObservation {
    pub session_id: String,
    pub message: &'static str,
    pub before_lock: Option<(
        tokio::sync::oneshot::Sender<(
            EventScope,
            Option<crate::acp::state::NativeObservationScope>,
        )>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub contended: std::sync::mpsc::Sender<std::path::PathBuf>,
}

#[cfg(any(test, debug_assertions))]
impl PublicationFlockObservation {
    fn matches(&self, session_id: &str, event: &Event) -> bool {
        self.session_id == session_id
            && matches!(event, Event::PromptRuntimeError { message, .. } if message == self.message)
    }
}

#[cfg(any(test, debug_assertions))]
pub static PUBLICATION_FLOCK_OBSERVER: std::sync::Mutex<Option<PublicationFlockObservation>> =
    std::sync::Mutex::new(None);

#[cfg(any(test, debug_assertions))]
static RESPAWN_BACKOFF_OBSERVED: std::sync::Mutex<
    Option<(String, tokio::sync::oneshot::Sender<()>)>,
> = std::sync::Mutex::new(None);

impl<S: BroadcastSink> Supervisor<S> {
    pub(super) fn start_drain_task(
        &self,
        session_id: String,
        lease: Lease,
        inbound: mpsc::Receiver<SdkEvent>,
        context_reset: Option<PendingContextReset>,
    ) -> JoinHandle<()> {
        self.spawn_drain(session_id, lease, inbound, context_reset, false, None)
    }

    pub(super) fn start_retiring_drain(
        &self,
        session_id: String,
        lease: Lease,
        inbound: mpsc::Receiver<SdkEvent>,
        context_reset: Option<PendingContextReset>,
    ) {
        let (ready, registered) = tokio::sync::oneshot::channel();
        let task = self.spawn_drain(
            session_id,
            lease.clone(),
            inbound,
            context_reset,
            true,
            Some(registered),
        );
        lease.retirement().record_construction_drain(task);
        _ = ready.send(());
    }

    fn spawn_drain(
        &self,
        session_id: String,
        lease: Lease,
        inbound: mpsc::Receiver<SdkEvent>,
        context_reset: Option<PendingContextReset>,
        identity_only: bool,
        registered: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> JoinHandle<()> {
        // A retiring drain only settles receipts; its events are never switch evidence.
        let (provider_fence, restored_candidate) = lock_recover(&self.provider_switch_launches)
            .get(&session_id)
            .filter(|launch| !identity_only && launch.epoch == lease.epoch())
            .map(|launch| {
                (
                    launch.fence.clone().map(Arc::new),
                    launch.restored_candidate,
                )
            })
            .unwrap_or_default();
        let drain = Drain {
            history_scope: lease.native_scope().ok().flatten(),
            projection: lease.retirement().establishment_projection(),
            session_id,
            provider_fence,
            restored_candidate,
            restored_candidate_completed: false,
            unstored_invalidations: HashSet::new(),
            reset_published: false,
            startup_error: std::sync::Mutex::default(),
            sink: Arc::clone(&self.sink),
            workers: Arc::clone(&self.workers),
            next_seqs: Arc::clone(&self.next_seqs),
            incompatible_binaries: Arc::clone(&self.incompatible_binaries),
            lifecycle: Arc::clone(&self.lifecycle),
            process_control: Arc::clone(&self.process_control),
            launcher: Arc::clone(&self.launcher),
            adapter_installer: self.adapter_installer.clone(),
            notify: Arc::clone(&self.worker_notify),
            startup_requeues: Arc::clone(&self.startup_requeues),
            startup_failures: Arc::clone(&self.startup_failures),
            orphan_stops: Arc::clone(&self.orphan_stops),
            rate_limit_wake: Arc::clone(&self.rate_limit_wake),
            recovery: None,
            pending_context_resets: Arc::clone(&self.pending_context_resets),
            context_reset: if identity_only { None } else { context_reset },
            identity_only,
            respawned_in_place: Arc::clone(&self.respawned_in_place),
            #[cfg(any(test, debug_assertions))]
            receive_owner: (!identity_only).then(|| lease.retirement().begin_test_receive()),
        };
        crate::task_util::spawn_supervised(
            "supervisor.drain",
            crate::task_util::PanicPolicy::Log,
            async move {
                if let Some(registered) = registered {
                    if registered.await.is_err() {
                        return;
                    }
                }
                drain.run(lease, inbound).await;
            },
        )
    }
}

pub(super) struct Drain<S> {
    session_id: String,
    provider_fence: Option<Arc<ProviderSwitchFence>>,
    /// The request a recovered launch still expects a genuine response for.
    restored_candidate: Option<i64>,
    restored_candidate_completed: bool,
    unstored_invalidations: HashSet<i64>,
    /// Whether this connection published a context reset.
    reset_published: bool,
    /// Why the agent ended before it had a session, for the switch that started it.
    startup_error: std::sync::Mutex<Option<AcpError>>,
    identity_only: bool,
    history_scope: Option<crate::acp::state::NativeObservationScope>,
    projection: Option<Arc<crate::acp::event_sender::ProjectionState>>,
    sink: Arc<S>,
    workers: Workers,
    next_seqs: Arc<SeqMap>,
    incompatible_binaries: Arc<std::sync::Mutex<HashMap<String, String>>>,
    lifecycle: Arc<std::sync::Mutex<LifecycleTable>>,
    process_control: Arc<dyn ProcessControl>,
    launcher: Launcher,
    adapter_installer: Option<super::AdapterInstaller>,
    notify: Arc<tokio::sync::Notify>,
    startup_requeues: SharedSet,
    startup_failures: SharedSet,
    orphan_stops: Arc<OrphanStops>,
    rate_limit_wake: Arc<tokio::sync::Notify>,
    recovery: Option<Recovery>,
    pending_context_resets: SharedSet,
    context_reset: Option<PendingContextReset>,
    respawned_in_place: SharedSet,
    #[cfg(any(test, debug_assertions))]
    receive_owner: Option<super::teardown::TestDrainReceiveOwner>,
}

impl<S> Drain<S> {
    fn reservation_for_lease(&self, lease: Lease) -> super::ResumeReservation {
        let constructor = Some(lease.begin_original_constructor(self.notify.clone()));
        super::ResumeReservation {
            lease,
            expected_lifecycle_generation: None,
            manual_rate_limit_resume: None,
            establishment: None,
            attach_record: None,
            preserve_owner: false,
            registry_deadline: tokio::time::Instant::now() + Duration::from_secs(3),
            resume_stop: None,
            resume_authority: worker_registry::ResumeAuthority::Automatic,
            lifecycle: Arc::clone(&self.lifecycle),
            notify: Arc::clone(&self.notify),
            deferred: None,
            deferred_claim: false,
            deferred_gate: None,
            constructor,
        }
    }
}

/// What a worker's event stream said before it closed.
#[derive(Default)]
struct StreamEnd {
    agent_unresponsive: bool,
    escalated_stop: Option<NativeEventOrigin>,
    rate_limited: bool,
    startup_failed: bool,
    superseded: bool,
    established: bool,
    /// The exact switch attempt was checkpointed without establishing a conversation.
    switch_failure_checkpointed: bool,
    /// The connection may stay open, but a switch takes nothing more from it.
    switch_abandoned: bool,
}

struct Recovery {
    loss: ControlLoss,
    attempts: u32,
}

/// Only the authority and persistence inputs travel to the shared writer.
struct PublicationAuthority<S> {
    session_id: String,
    identity_only: bool,
    history_scope: Option<crate::acp::state::NativeObservationScope>,
    sink: Arc<S>,
    workers: Workers,
    next_seqs: Arc<SeqMap>,
    lifecycle: Arc<std::sync::Mutex<LifecycleTable>>,
}

type OwnedReplay = (u64, crate::acp::event_store::ReplayCommit);

struct PendingPublication<'a>(&'a Lease);
impl Drop for PendingPublication<'_> {
    fn drop(&mut self) {
        self.0.retirement().finish_publication();
    }
}

async fn receive_incoming<'a>(
    mut inbound: mpsc::Receiver<SdkEvent>,
    lease: &'a Lease,
    #[cfg(any(test, debug_assertions))] owner: Option<&'a super::teardown::TestDrainReceiveOwner>,
) -> (
    mpsc::Receiver<SdkEvent>,
    Option<(SdkEvent, PendingPublication<'a>)>,
) {
    let item = {
        let receive = async {
            #[cfg(any(test, debug_assertions))]
            if let Some(owner) = owner {
                return owner.recv(&mut inbound).await;
            }
            inbound.recv().await
        };
        tokio::pin!(receive);
        tokio::select! {
            biased;
            _ = lease.retirement().detach.cancelled() => None,
            item = std::future::poll_fn(|cx| {
                // A probe must see activity before an item leaves the receiver.
                let retirement = lease.retirement();
                retirement.pending_publications.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                match std::future::Future::poll(receive.as_mut(), cx) {
                    std::task::Poll::Ready(Some(item)) => {
                        std::task::Poll::Ready(Some((item, PendingPublication(lease))))
                    }
                    other => {
                        retirement.cancel_publication_poll();
                        other.map(|_| None)
                    }
                }
            }) => item,
        }
    };
    (inbound, item)
}

enum ClosedHandle {
    Done,
    DetachWork,
    Retire(Lease, bool),
}

enum OwnedPublication {
    Published { current: bool },
    Discarded,
    Failed,
    Superseded,
}

pub(super) enum PublicationWait {
    Workers(Workers),
    Lifecycle(Arc<std::sync::Mutex<LifecycleTable>>),
    Native(Arc<crate::session::NativeInputFence>),
    Observation(Arc<crate::session::NativeInputFence>),
    InitialPrompt(Arc<AcpClient>),
    Registry(String),
    Request {
        context: Arc<crate::acp::establishment::NativeRequestContext>,
        id: String,
    },
    StopTerminal {
        context: Arc<crate::acp::establishment::NativeRequestContext>,
        id: String,
    },
    Constructor {
        context: Arc<crate::acp::establishment::NativeConstructorObservation>,
        id: String,
    },
    PendingRequest {
        context: Arc<crate::acp::acp_client::pending::PendingRequestPublication>,
        id: String,
    },
}

impl PublicationWait {
    pub(super) async fn settled(
        self,
        #[cfg(any(test, debug_assertions))] observer: Option<
            std::sync::mpsc::Sender<std::path::PathBuf>,
        >,
    ) -> bool {
        if let Self::Workers(workers) = self {
            drop(workers.lock().await);
            return true;
        }
        matches!(
            tokio::task::spawn_blocking(move || {
                #[cfg(any(test, debug_assertions))]
                let _observer = observer.map(crate::session::observe_lock_contention_for_test);
                let (result, id) = match self {
                    Self::Workers(_) => unreachable!("workers wait uses the async lock"),
                    Self::Lifecycle(lifecycle) => {
                        drop(lock_recover(&lifecycle));
                        return Ok(());
                    }
                    Self::Native(fence) => return fence.lock_original_history().map(drop),
                    Self::Observation(fence) => return fence.lock_observation().map(drop),
                    Self::InitialPrompt(client) => {
                        client.wait_for_initial_prompt_slot();
                        return Ok(());
                    }
                    Self::Registry(id) => {
                        #[cfg(any(test, debug_assertions))]
                        if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                            _ = entered.send(());
                        }
                        return worker_registry::acquire_registry_lock(&id).map(drop);
                    }
                    Self::Request { context, id } => (context.effect_guard().map(drop), id),
                    Self::StopTerminal { context, id } => {
                        (context.stop_terminal_guard(false).map(drop), id)
                    }
                    Self::Constructor { context, id } => {
                        (context.publication_guard().map(drop), id)
                    }
                    Self::PendingRequest { context, id } => {
                        (context.publication_guard().map(drop), id)
                    }
                };
                match result {
                    Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                        #[cfg(any(test, debug_assertions))]
                        if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                            _ = entered.send(());
                        }
                        worker_registry::acquire_registry_lock(&id).map(drop)
                    }
                    _ => Ok(()),
                }
            })
            .await,
            Ok(Ok(()))
        )
    }
}

#[derive(Clone, Copy)]
enum EscalatedExit {
    Child(RunnerIdentity),
    Attached(RunnerIdentity),
}

#[derive(Debug)]
enum RestartDecision {
    Respawn(Box<SpawnConfig>),
    BudgetBurned,
    /// An `Attached` connection died without a spawn config. Reconsider its
    /// canonical selection through the reconciler's normal admission guards.
    LeaveToReconciler,
    /// The handle was removed (shutdown or delete).
    Gone,
    /// A typed, physically attested stop claim owns this runner.
    UserStopped,
    /// Unknown registry state closes admission without granting retirement.
    Fenced,
}

impl<S: BroadcastSink> Drain<S> {
    fn publish(&self, event: Event) {
        let _receipt = self.sink.queue_persisted(
            &self.session_id,
            Arc::clone(&self.next_seqs),
            AcpEventData::from_host(event),
            None,
        );
    }

    async fn run(self, lease: Lease, inbound: mpsc::Receiver<SdkEvent>) {
        let original = lease.clone();
        let drain = self.run_to_the_end(lease, inbound).await;
        // Nothing is left that could still start the agent. A stop has answered already.
        let error = lock_recover(&drain.startup_error).take();
        original.answer_switch(Err(Some(error.unwrap_or(AcpError::AgentExited))));
    }

    async fn run_to_the_end(
        mut self,
        mut lease: Lease,
        mut inbound: mpsc::Receiver<SdkEvent>,
    ) -> Self {
        loop {
            let (returned, end) = self.pump(inbound, &lease).await;
            self = returned;
            let detaching = lease
                .retirement()
                .detaching
                .load(std::sync::atomic::Ordering::Acquire);
            if detaching || end.superseded {
                lease.answer_switch(Err(None));
                return self;
            }
            if end.switch_failure_checkpointed {
                // After a diagnostic or SDK EOF, the switch request still owns this
                // exact worker's retirement and rollback, not background EOF recovery.
                return self;
            }
            if self.identity_only
                || lease.retirement().binding_checkpoint().is_some()
                || (lease.cancellation().is_cancelled()
                    && lease.retirement().establishment_projection().is_some())
            {
                return self;
            }
            warn!(
                target: "acp.supervisor",
                session = %self.session_id,
                agent_unresponsive = end.agent_unresponsive,
                "drain channel closed (agent connection task ended); evaluating respawn"
            );
            if end.agent_unresponsive {
                let identity = lock_recover(&self.lifecycle)
                    .running(&self.session_id)
                    .filter(|(current, _)| current == &lease)
                    .and_then(|(_, identity)| identity);
                kill_wedged_runner(&*self.process_control, &self.session_id, identity).await;
            }
            if end.rate_limited {
                {
                    let lifecycle = lock_recover(&self.lifecycle);
                    if lifecycle.current_lease(&self.session_id).as_ref() != Some(&lease) {
                        drop(lifecycle);
                        return self;
                    }
                    if let Some(carried) = lease.carried_prompts() {
                        carried.clear();
                    }
                }
                info!(
                    target: "acp.supervisor",
                    session = %self.session_id,
                    "worker rate-limited; leaving continuation to the quota governor"
                );
                self.interrupt_after_eof(&lease).await;
                self.drop_handle(&lease).await;
                self.rate_limit_wake.notify_one();
                return self;
            }
            let probe = self.probe_container(&lease).await;
            if matches!(probe, Some((ContainerState::Gone, _))) {
                self.interrupt_after_eof(&lease).await;
                let switching = lease.switch_awaits_start();
                // The stop below would answer that the user ended it.
                lease.answer_switch(Err(Some(AcpError::AgentExited)));
                self.retire_closed_handle(&lease, true, switching).await;
                return self;
            }
            let reload_unconfirmed =
                self.projection.is_some() && McpStamp::reload_held(&self.session_id);
            if end.startup_failed && self.recovery.is_none() {
                self.interrupt_after_eof(&lease).await;
                // A failed original Load retains its durable authority; do not
                // enqueue another automatic launch while the reload holds it.
                if reload_unconfirmed {
                    self.drop_handle(&lease).await;
                    return self;
                }
                info!(
                    target: "acp.supervisor",
                    session = %self.session_id,
                    "startup failed before a session was established; leaving the retry to the reconciler"
                );
                {
                    let workers = self.workers.lock().await;
                    let lifecycle = lock_recover(&self.lifecycle);
                    if lifecycle.current_lease(&self.session_id).as_ref() != Some(&lease)
                        || !workers
                            .get(&self.session_id)
                            .is_some_and(|handle| handle.lease == lease)
                    {
                        drop(lifecycle);
                        drop(workers);
                        return self;
                    }
                    lock_recover(&self.startup_failures).insert(self.session_id.clone());
                    lock_recover(&self.startup_requeues).insert(self.session_id.clone());
                }
                self.drop_handle(&lease).await;
                return self;
            }
            if !end.agent_unresponsive {
                let (returned, next_inbound) = self.recover_control_loss(&lease, &end).await;
                self = returned;
                if let Some(next_inbound) = next_inbound {
                    inbound = next_inbound;
                    continue;
                }
            }
            // A same-runner reattach above keeps pending evidence; a replacement cannot.
            self.interrupt_after_eof(&lease).await;
            self.recovery = None;
            let carried = lease.carried_prompts();
            if reload_unconfirmed {
                if let Some(carried) = carried {
                    carried.clear();
                }
                self.drop_handle(&lease).await;
                return self;
            }
            let escalated_exit = self.escalated_exit(&lease, end.escalated_stop).await;
            let (returned, config) = self.approve_respawn(&lease, escalated_exit).await;
            self = returned;
            let Some(config) = config else {
                if let Some(carried) = carried {
                    carried.clear();
                }
                return self;
            };
            // Keep the relaunch frame out of every drain, including ordinary attachment.
            match Box::pin(self.respawn(&lease, config, probe, end.escalated_stop)).await {
                Some((next_lease, next_inbound)) => {
                    #[cfg(any(test, debug_assertions))]
                    {
                        self.receive_owner = Some(next_lease.retirement().begin_test_receive());
                    }
                    lease = next_lease;
                    inbound = next_inbound;
                    self.history_scope = lease.native_scope().ok().flatten();
                    self.provider_fence = None;
                    self.restored_candidate = None;
                    self.restored_candidate_completed = false;
                    self.unstored_invalidations.clear();
                }
                None => {
                    if let Some(carried) = carried {
                        carried.clear();
                    }
                    return self;
                }
            }
        }
    }

    fn provider_fence_for(&self, lease: &Lease) -> Option<&Arc<ProviderSwitchFence>> {
        self.provider_fence
            .as_ref()
            .filter(|fence| fence.attachment.lease_epoch == lease.epoch())
    }

    /// Runs a ledger command behind every earlier publication of this drain.
    /// `None` when `lease` no longer owns the session.
    async fn provider_command(
        &self,
        lease: &Lease,
        command: ProviderSwitchCommand,
    ) -> Option<anyhow::Result<Option<ProviderSwitchOutcome>>> {
        {
            let workers = self.workers.lock().await;
            let lifecycle = lock_recover(&self.lifecycle);
            if lifecycle.current_lease(&self.session_id).as_ref() != Some(lease) {
                return None;
            }
            let owned = match workers.get(&self.session_id) {
                Some(handle) => handle.lease == *lease,
                None => {
                    matches!(
                        lifecycle.phase(&self.session_id),
                        WorkerPhase::Running | WorkerPhase::Stopping
                    ) && lease.retirement().has_retained_drain()
                }
            };
            if !owned {
                return None;
            }
        }
        let life = super::sequence_slot(&self.next_seqs, &self.session_id).life;
        let receipt = self
            .sink
            .provider_switch_command(&self.session_id, life, command);
        Some(
            tokio::task::spawn_blocking(move || receipt.wait())
                .await
                .unwrap_or_else(|error| Err(error.into())),
        )
    }

    /// Consumes a private prompt observation; it never reaches history.
    async fn observe_provider_prompt(&mut self, lease: &Lease, event: &Event, end: &mut StreamEnd) {
        let Some(fence) = self.provider_fence_for(lease) else {
            return;
        };
        let (command, request_id) = match event {
            Event::ProviderPromptStarted { candidate } => (
                ProviderSwitchCommand::Candidate {
                    fence: (**fence).clone(),
                    candidate: candidate.clone(),
                },
                candidate.request_id,
            ),
            Event::ProviderPromptInvalidated { request_id } => (
                ProviderSwitchCommand::InvalidateCandidate {
                    fence: (**fence).clone(),
                    request_id: *request_id,
                },
                *request_id,
            ),
            Event::ProviderPromptRefused { request_id } => (
                ProviderSwitchCommand::RefusePrompt {
                    fence: (**fence).clone(),
                    request_id: *request_id,
                },
                *request_id,
            ),
            Event::ProviderPromptCompleted { request_id } => {
                if self.restored_candidate == Some(*request_id) {
                    self.restored_candidate_completed = true;
                }
                return;
            }
            _ => return,
        };
        match self.provider_command(lease, command).await {
            None => end.superseded = true,
            Some(Ok(outcome)) => {
                if outcome.is_some() && matches!(event, Event::ProviderPromptStarted { .. }) {
                    self.restored_candidate = None;
                    self.restored_candidate_completed = false;
                }
            }
            Some(Err(error)) => {
                if matches!(event, Event::ProviderPromptInvalidated { .. }) {
                    self.unstored_invalidations.insert(request_id);
                }
                warn!(target: "acp.supervisor", session = %self.session_id, request_id, %error, "provider prompt observation was not stored");
            }
        }
    }

    async fn interrupt_after_eof(&self, lease: &Lease) {
        if self.provider_fence_for(lease).is_none() {
            return;
        }
        let stopping =
            lock_recover(&self.lifecycle).phase(&self.session_id) == WorkerPhase::Stopping;
        let reason = if stopping || worker_registry::stop_requested(&self.session_id) {
            ProviderSwitchReason::SessionStopped
        } else {
            ProviderSwitchReason::WorkerReplaced
        };
        self.interrupt_provider_outcome(lease, reason).await;
    }

    async fn interrupt_provider_outcome(&self, lease: &Lease, reason: ProviderSwitchReason) {
        // Startup failures are answered to the switch caller, which records Failed
        // after rollback. They must not be preempted by a drain interruption.
        if lease.retiring_for_switch()
            || (lease.switch_awaits_start() && reason != ProviderSwitchReason::SessionStopped)
        {
            return;
        }
        let Some(fence) = self.provider_fence_for(lease) else {
            return;
        };
        let command = ProviderSwitchCommand::Interrupt {
            fence: (**fence).clone(),
            reason,
        };
        if let Some(Err(error)) = self.provider_command(lease, command).await {
            warn!(target: "acp.supervisor", session = %self.session_id, %error, "provider outcome interruption was not stored");
        }
    }

    /// The switch reports these itself: the session goes back to the agent it had, which neither
    /// has this error nor may be parked on this limit. Whether `event` was one.
    fn capture_switch_failure(&self, event: &Event, end: &mut StreamEnd) -> bool {
        let error = match event {
            Event::RateLimit { info } => Some(AcpError::RateLimited(Box::new(info.clone()))),
            Event::AgentStartupError { cause, message, .. } => Some(match cause {
                Some(StartupCause::AuthRequired) => AcpError::AuthRequired(message.clone()),
                _ => AcpError::Spawn(message.clone()),
            }),
            Event::Stopped { reason, .. } if reason == "rate_limited" => None,
            Event::IntegrationLost { .. } => {
                end.switch_abandoned = true;
                Some(AcpError::Spawn(
                    "the agent's plugin integration was lost".into(),
                ))
            }
            _ => return false,
        };
        end.startup_failed = true;
        if let Some(error) = error {
            *lock_recover(&self.startup_error) = Some(error);
            end.switch_abandoned |= end.switch_failure_checkpointed;
        }
        true
    }

    fn publication_authority(&self) -> Arc<PublicationAuthority<S>> {
        Arc::new(PublicationAuthority {
            session_id: self.session_id.clone(),
            identity_only: self.identity_only,
            history_scope: self.history_scope.clone(),
            sink: Arc::clone(&self.sink),
            workers: Arc::clone(&self.workers),
            next_seqs: Arc::clone(&self.next_seqs),
            lifecycle: Arc::clone(&self.lifecycle),
        })
    }

    /// Current effects require captured authority; history retains its physical fence.
    async fn publish_owned(
        &self,
        authority: &Arc<PublicationAuthority<S>>,
        lease: &Lease,
        mut data: AcpEventData,
        mut replay: Option<OwnedReplay>,
        control_loss: Option<(&Arc<AcpClient>, ControlLoss)>,
    ) -> (AcpEventData, Option<OwnedReplay>, OwnedPublication) {
        #[cfg(any(test, debug_assertions))]
        let mut submission = super::sink::TestSdkSubmission::from_data(&self.session_id, &data);
        #[cfg(any(test, debug_assertions))]
        if matches!(data.event.as_ref(), Event::PromptRuntimeError { .. }) {
            let gate = PUBLICATION_FLOCK_OBSERVER
                .lock()
                .unwrap()
                .as_mut()
                .filter(|observer| observer.matches(&self.session_id, data.event.as_ref()))
                .and_then(|observer| observer.before_lock.take());
            if let Some((entered, release)) = gate {
                _ = entered.send((data.metadata.scope, self.history_scope.clone()));
                _ = release.await;
            }
        }
        loop {
            let attempt = Arc::clone(authority);
            let original = lease.clone();
            let loss = control_loss.map(|(client, loss)| (Arc::clone(client), loss));
            let (returned_data, returned_replay, result) = super::sink::write_worker(
                self.sink.as_ref(),
                move || {
                    let result = attempt.try_publish_owned(
                        &original,
                        &mut data,
                        replay.as_mut().map(|(ordinal, replay)| (*ordinal, replay)),
                        loss.as_ref().map(|(client, loss)| (client.as_ref(), *loss)),
                    );
                    (data, replay, result)
                },
                #[cfg(any(test, debug_assertions))]
                submission.take(),
            )
            .await
            .expect("event writer dropped SDK publication attempt");
            data = returned_data;
            replay = returned_replay;
            match result {
                Ok(result) => {
                    if matches!(result, OwnedPublication::Published { current: true }) {
                        if let Event::AcpSessionAssigned {
                            acp_session_id,
                            connection_ready,
                            ..
                        } = data.event.as_ref()
                        {
                            let mut workers = self.workers.lock().await;
                            let lifecycle = lock_recover(&self.lifecycle);
                            if lifecycle.current_lease(&self.session_id).as_ref() == Some(lease) {
                                if let Some(handle) = workers
                                    .get_mut(&self.session_id)
                                    .filter(|handle| handle.lease == *lease)
                                {
                                    let certified = handle
                                        .client
                                        .establishment_projection()
                                        .and_then(|projection| projection.applied())
                                        .is_some_and(|postimage| {
                                            postimage.choice.acp_session_id.as_deref()
                                                == Some(acp_session_id.as_str())
                                                && data.metadata.native_origin.is_some_and(
                                                    |origin| {
                                                        origin.attempt_id == postimage.attempt_id
                                                    },
                                                )
                                        });
                                    if certified {
                                        handle.native_session_id = Some(acp_session_id.clone());
                                        if let WorkerKind::Runner { spawn_config } =
                                            &mut handle.kind
                                        {
                                            spawn_config.stored_acp_session_id =
                                                Some(acp_session_id.clone());
                                            spawn_config.seed_history_replay = false;
                                            spawn_config.fork_from = None;
                                            if *connection_ready
                                                && spawn_config.require_load
                                                && !McpStamp::reload_held(&self.session_id)
                                            {
                                                spawn_config.require_load = false;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !matches!(result, OwnedPublication::Published { .. }) {
                        if let Some(publication) = &data.pending_request {
                            publication.abandon_unpublished().await;
                        }
                    }
                    return (data, replay, result);
                }
                Err(wait) => {
                    // No publication exclusion survives the physical-fence wait.
                    #[cfg(any(test, debug_assertions))]
                    let observer = PUBLICATION_FLOCK_OBSERVER
                        .lock()
                        .unwrap()
                        .as_ref()
                        .filter(|observer| observer.matches(&self.session_id, data.event.as_ref()))
                        .map(|observer| observer.contended.clone());
                    if !wait
                        .settled(
                            #[cfg(any(test, debug_assertions))]
                            observer,
                        )
                        .await
                    {
                        if let Some(publication) = &data.pending_request {
                            publication.abandon_unpublished().await;
                        }
                        return (data, replay, OwnedPublication::Superseded);
                    }
                }
            }
        }
    }
}

impl<S: BroadcastSink> PublicationAuthority<S> {
    fn try_publish_owned(
        &self,
        lease: &Lease,
        data: &mut AcpEventData,
        replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
        control_loss: Option<(&AcpClient, ControlLoss)>,
    ) -> Result<OwnedPublication, PublicationWait> {
        let workers = self
            .workers
            .try_lock()
            .map_err(|_| PublicationWait::Workers(Arc::clone(&self.workers)))?;
        let lifecycle = super::try_lock_recover(&self.lifecycle)
            .ok_or_else(|| PublicationWait::Lifecycle(Arc::clone(&self.lifecycle)))?;
        let installed = lifecycle.current_lease(&self.session_id).as_ref() == Some(lease)
            && workers
                .get(&self.session_id)
                .is_some_and(|handle| handle.lease == *lease)
            && !self.identity_only
            && lease.retirement().identity_scope().is_none()
            && lease.retirement().binding_checkpoint().is_none();
        let request = data.current_scope.clone();
        let constructor = data.constructor_scope.clone();
        let pending_request = data.pending_request.clone();
        let retained = !installed
            && !workers.contains_key(&self.session_id)
            && lease.retirement().has_retained_drain()
            && lifecycle.current_lease(&self.session_id).as_ref() == Some(lease);
        if !installed
            && !retained
            && pending_request.is_none()
            && data.metadata.native_origin.is_none()
        {
            return Ok(OwnedPublication::Superseded);
        }
        if data.metadata.observes_native_idle_boundary()
            && matches!(
                data.event.as_ref(),
                Event::RateLimit { .. } | Event::Stopped { .. }
            )
            && (!installed
                || lease.has_unsettled_admission()
                || lease.cancellation().is_cancelled())
        {
            return Ok(OwnedPublication::Discarded);
        }
        if let Some((client, _)) = control_loss {
            if !installed
                || !lifecycle
                    .running(&self.session_id)
                    .is_some_and(|(current, _)| current == *lease)
                || lease.cancellation().is_cancelled()
                || worker_registry::stop_requested(&self.session_id)
                || !workers.get(&self.session_id).is_some_and(|handle| {
                    handle.lease == *lease && std::ptr::eq(handle.client.as_ref(), client)
                })
            {
                return Ok(OwnedPublication::Superseded);
            }
        }
        drop(lifecycle);
        let stop_guard = if let Some(context) = request
            .as_ref()
            .filter(|context| context.is_submitted_stop_terminal())
        {
            let origin = context.origin();
            if !installed
                || lease.cancellation().is_cancelled()
                || !crate::acp::operation_effect::ControlKind::from_event(&data.event)
                    .is_submitted_stop_terminal()
                || data.metadata.scope != EventScope::OperationCurrent
                || data.metadata.native_origin != origin
                || data.metadata.operation.is_none_or(|operation| {
                    Some(operation.correlation) != context.correlation()
                        || operation.outcome.is_some()
                })
                || !workers.get(&self.session_id).is_some_and(|handle| {
                    handle.client.connected_runner() == origin.and_then(|origin| origin.owner)
                })
                || !context
                    .receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.attempt.session_id == self.session_id)
            {
                return Ok(OwnedPublication::Discarded);
            }
            match context.stop_terminal_guard(true) {
                Ok(guard) => Some(guard),
                Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                    return Err(PublicationWait::StopTerminal {
                        context: Arc::clone(context),
                        id: self.session_id.clone(),
                    });
                }
                Err(_) => return Ok(OwnedPublication::Discarded),
            }
        } else {
            None
        };
        let pending_guard = if let Some(publication) = &pending_request {
            if !Arc::ptr_eq(publication.event(), &data.event)
                || publication.metadata() != data.metadata
                || (!publication.is_original() && !installed)
            {
                return Ok(OwnedPublication::Discarded);
            }
            match publication.try_publication_guard() {
                Ok(guard) => Some(guard),
                Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                    return Err(PublicationWait::PendingRequest {
                        context: Arc::clone(publication),
                        id: self.session_id.clone(),
                    });
                }
                Err(_) => return Ok(OwnedPublication::Discarded),
            }
        } else {
            None
        };
        let current_guard = if stop_guard.is_none()
            && pending_request.is_none()
            && installed
            && (matches!(
                data.metadata.scope,
                EventScope::SessionCurrent | EventScope::OperationCurrent
            ) || data
                .metadata
                .native_autonomous
                .as_ref()
                .is_some_and(|autonomous| autonomous.qualified))
        {
            match (request.as_ref(), constructor.as_ref()) {
                (Some(request), None) => match request.try_effect_guard() {
                    Ok(guard) => Some(guard),
                    Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                        return Err(PublicationWait::Request {
                            context: Arc::clone(request),
                            id: self.session_id.clone(),
                        });
                    }
                    Err(_) => None,
                },
                (None, Some(constructor)) => match constructor.try_publication_guard() {
                    Ok(guard) => Some(guard),
                    Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                        return Err(PublicationWait::Constructor {
                            context: Arc::clone(constructor),
                            id: self.session_id.clone(),
                        });
                    }
                    Err(_) => None,
                },
                _ => None,
            }
        } else {
            None
        };
        let current = stop_guard.is_some()
            || current_guard.is_some()
            || pending_request
                .as_ref()
                .is_some_and(|publication| !publication.is_original());
        if !current && pending_request.is_none() {
            // Evidence that cannot prove its claimed authority moves no switch outcome.
            if matches!(
                data.metadata.scope,
                EventScope::SessionCurrent | EventScope::OperationCurrent
            ) {
                data.provider_fence = None;
            }
            data.metadata.make_historical();
            data.current_scope = None;
            data.constructor_scope = None;
        }
        let _history = if current || pending_guard.is_some() {
            None
        } else if let Some(scope) = &self.history_scope {
            match scope.fence.try_lock_original_history() {
                Ok(Some(guard)) => Some(guard),
                Ok(None) => return Err(PublicationWait::Native(Arc::clone(&scope.fence))),
                Err(_) => return Ok(OwnedPublication::Superseded),
            }
        } else if data.metadata.native_origin.is_some() {
            return Ok(OwnedPublication::Discarded);
        } else {
            None
        };
        let lifecycle = super::try_lock_recover(&self.lifecycle)
            .ok_or_else(|| PublicationWait::Lifecycle(Arc::clone(&self.lifecycle)))?;
        let same_lease = lifecycle.current_lease(&self.session_id).as_ref() == Some(lease);
        if let Some(stop) = &stop_guard {
            if !same_lease || lease.cancellation().is_cancelled() {
                return Ok(OwnedPublication::Discarded);
            }
            // Normalize only the host terminal's row provenance. Keep the
            // original Stop correlation, prompt window, and absence of an outcome.
            data.metadata.native_origin = Some(stop.origin);
            data.metadata.stopped_prompt = Some(stop.prompt);
        }
        if current && !same_lease {
            data.metadata.make_historical();
            data.current_scope = None;
            data.constructor_scope = None;
            return match &self.history_scope {
                Some(scope) => Err(PublicationWait::Native(Arc::clone(&scope.fence))),
                None => Ok(OwnedPublication::Superseded),
            };
        }
        if let Some((client, loss)) = control_loss {
            if !installed
                || !lifecycle
                    .running(&self.session_id)
                    .is_some_and(|(current, _)| current == *lease)
                || lease.cancellation().is_cancelled()
                || worker_registry::stop_requested(&self.session_id)
                || !workers.get(&self.session_id).is_some_and(|handle| {
                    handle.lease == *lease && std::ptr::eq(handle.client.as_ref(), client)
                })
            {
                return Ok(OwnedPublication::Superseded);
            }
            if matches!(data.event.as_ref(), Event::Stopped { .. }) && !client.claim_lost_turn(loss)
            {
                return Ok(OwnedPublication::Discarded);
            }
        }
        if let Event::PromptRuntimeError {
            evidence: Some(_), ..
        } = data.event.as_ref()
        {
            if let Event::PromptRuntimeError {
                evidence: Some(evidence),
                ..
            } = Arc::make_mut(&mut data.event)
            {
                evidence.generation = Some(crate::session::ErrorEvidenceGeneration::AcpWorker(
                    lease.epoch(),
                ));
            }
        }
        let native_subject = data.event.native_subject();
        let degraded = if current
            && matches!(
                data.event.as_ref(),
                Event::AcpSessionAssigned {
                    connection_ready: true,
                    ..
                }
            ) {
            native_subject
                .filter(|subject| {
                    subject.kind == crate::acp::state::NativeSubjectEvent::ChannelReady
                })
                .and_then(|subject| subject.owner)
                .and_then(|owner| {
                    worker_registry::load(&self.session_id)
                        .ok()
                        .flatten()
                        .filter(|record| owner.owns_record(record))
                })
                .and_then(|record| record.degraded)
        } else {
            None
        };
        // The current constructor guard keeps the replacement's Native and
        // registry authority through the append. Only its Applied, ready assignment
        // can promote the candidate; a retained or historical publisher cannot.
        let reload_receipt = match data.event.as_ref() {
            Event::AcpSessionAssigned {
                acp_session_id,
                connection_ready: true,
                ..
            } if constructor.is_some()
                && current_guard.is_some()
                && McpStamp::reload_held(&self.session_id) =>
            {
                workers
                    .get(&self.session_id)
                    .and_then(|handle| handle.client.establishment_projection())
                    .and_then(|projection| {
                        let applied = projection.applied()?;
                        let receipt = projection.delivery()?.receipt.clone()?;
                        let origin = crate::acp::state::NativeEventOrigin::owned_attempt(
                            &receipt.attempt,
                            Some(receipt.owner),
                        );
                        (applied.attempt_id == receipt.attempt.id
                            && applied.choice.acp_session_id.as_deref()
                                == Some(acp_session_id.as_str())
                            && data
                                .metadata
                                .native_origin
                                .is_some_and(|actual| Some(actual) == origin)
                            && lifecycle.running(&self.session_id).is_some_and(
                                |(current, owner)| {
                                    current == *lease && owner == Some(receipt.owner)
                                },
                            ))
                        .then_some(receipt)
                    })
            }
            _ => None,
        };
        let (slot, seq) =
            super::with_session_sequence(&self.next_seqs, &self.session_id, |slot, current| {
                *current = current.saturating_add(1);
                (Arc::clone(slot), *current)
            });
        drop(lifecycle);
        drop(workers);
        // The original native/request/history exclusions survive the append.
        let (stored_seq, persisted) = self.sink.publish_replay_from_worker(
            &self.session_id,
            seq,
            data,
            lease.epoch(),
            native_subject,
            replay,
        );
        if persisted && stored_seq < seq {
            slot.rollback(seq);
        }
        if persisted {
            if let Some(receipt) = reload_receipt {
                McpStamp::establish_reload(&self.session_id, &receipt);
            }
        }
        if persisted
            && current
            && matches!(
                data.event.as_ref(),
                Event::AcpSessionAssigned {
                    connection_ready: true,
                    ..
                }
            )
        {
            lease
                .retirement()
                .assigned_seq
                .store(stored_seq, std::sync::atomic::Ordering::Release);
        }
        // The certified assignment clears the keyed notice. Reassert it in this
        // ordered writer turn, under the same native publication exclusion.
        if persisted {
            if let Some(name) = degraded {
                let notice = AcpEventData::from_host(proxy_degraded_notice(&name));
                let seq = with_publication_seq(&self.next_seqs, &self.session_id, |seq| seq);
                self.sink.publish_replay_from_worker(
                    &self.session_id,
                    seq,
                    &notice,
                    lease.epoch(),
                    None,
                    None,
                );
            }
        }
        Ok(if persisted {
            OwnedPublication::Published { current }
        } else {
            OwnedPublication::Failed
        })
    }
}

impl<S: BroadcastSink> Drain<S> {
    async fn publish_connection_loss(
        &self,
        authority: &Arc<PublicationAuthority<S>>,
        lease: &Lease,
        mut loss: crate::acp::event_sender::ControlPlaneLoss,
    ) {
        loop {
            let attempt = Arc::clone(authority);
            let original = lease.clone();
            let (returned_loss, result) = super::sink::write_worker(
                self.sink.as_ref(),
                move || {
                    let result = attempt.try_publish_connection_loss(&original, &loss);
                    (loss, result)
                },
                #[cfg(any(test, debug_assertions))]
                None,
            )
            .await
            .expect("event writer dropped connection loss publication attempt");
            loss = returned_loss;
            match result {
                Ok(()) => {
                    #[cfg(any(test, debug_assertions))]
                    {
                        let gate = loss
                            .connection
                            .test_connection_loss_published
                            .lock()
                            .unwrap()
                            .take();
                        if let Some((entered, release)) = gate {
                            _ = entered.send(());
                            _ = release.await;
                        }
                    }
                    return;
                }
                Err(wait) => {
                    if !wait
                        .settled(
                            #[cfg(any(test, debug_assertions))]
                            None,
                        )
                        .await
                    {
                        return;
                    }
                }
            }
        }
    }
}

impl<S: BroadcastSink> PublicationAuthority<S> {
    fn try_publish_connection_loss(
        &self,
        lease: &Lease,
        loss: &crate::acp::event_sender::ControlPlaneLoss,
    ) -> Result<(), PublicationWait> {
        let workers = self
            .workers
            .try_lock()
            .map_err(|_| PublicationWait::Workers(Arc::clone(&self.workers)))?;
        let Some(handle) = workers
            .get(&self.session_id)
            .filter(|handle| handle.lease == *lease)
        else {
            return Ok(());
        };
        if !handle
            .client
            .owns_connection_loss(&loss.connection, loss.observation)
        {
            return Ok(());
        }
        let Some(origin) = loss.origin else {
            return Ok(());
        };
        let Some(owner) = origin
            .owner
            .filter(|owner| owner.birth_fingerprint.is_some())
        else {
            return Ok(());
        };
        if handle.client.connected_runner() != Some(owner) {
            return Ok(());
        }
        let Some(scope) = &self.history_scope else {
            return Ok(());
        };
        let captured = scope
            .fence
            .try_lock_original_history_project(|row, storage| {
                anyhow::ensure!(
                    origin.same_physical_row(row, storage)?,
                    crate::acp::establishment::EstablishmentRefusal::Superseded
                );
                crate::acp::state::NativeEventContext::capture(row, storage)
            });
        let (_physical, context) = match captured {
            Ok(Some(captured)) => captured,
            Ok(None) => return Err(PublicationWait::Native(Arc::clone(&scope.fence))),
            Err(_) => return Ok(()),
        };
        let registry = match worker_registry::try_registry_lock(&self.session_id) {
            Ok(Some(registry)) => registry,
            Ok(None) => return Err(PublicationWait::Registry(self.session_id.clone())),
            Err(_) => return Ok(()),
        };
        match registry.record() {
            Ok(Some(record)) if !owner.owns_record(&record) => return Ok(()),
            Err(_) => return Ok(()),
            _ => {}
        }
        let lifecycle = super::try_lock_recover(&self.lifecycle)
            .ok_or_else(|| PublicationWait::Lifecycle(Arc::clone(&self.lifecycle)))?;
        if lifecycle.current_lease(&self.session_id).as_ref() != Some(lease)
            || !handle
                .client
                .owns_connection_loss(&loss.connection, loss.observation)
        {
            return Ok(());
        }
        let observed = loss.observation;
        let proxy_exited = observed.source == crate::acp::state::AcpConnectionSource::Native
            && handle.client.verified_proxy()
            && matches!(registry.stop(), Ok(None))
            && worker_registry::peek_restart_marker(&self.session_id) != Some(owner.generation);
        let subject = crate::acp::state::NativeEventSubject {
            context,
            owner: Some(owner),
            kind: crate::acp::state::NativeSubjectEvent::ChannelUnavailable(observed),
        };
        let mut data = AcpEventData::from_history(Event::AcpConnectionUnavailable {
            source: observed.source,
            cause: observed.cause,
            phase: observed.phase,
            native_subject: Some(subject),
        });
        data.metadata.scope = EventScope::SessionCurrent;
        data.metadata.availability_denial = true;
        data.metadata.native_origin = Some(origin);
        let seq = with_publication_seq(&self.next_seqs, &self.session_id, |seq| seq);
        drop(lifecycle);
        drop(workers);
        let (_, persisted) = self.sink.publish_replay_from_worker(
            &self.session_id,
            seq,
            &data,
            lease.epoch(),
            Some(subject),
            None,
        );
        if persisted && proxy_exited {
            let (notice, subject) =
                if loss.connection.proxy_sign_in_reported() && subject.context == origin.context {
                    let mut notice = AcpEventData::from_history(proxy_sign_in_error(Some(subject)));
                    notice.metadata.scope = EventScope::SessionCurrent;
                    notice.metadata.native_origin = Some(origin);
                    (notice, Some(subject))
                } else {
                    (
                        AcpEventData::from_host(Event::IntegrationLost {
                            reason: IntegrationLostReason::ProxyExited,
                        }),
                        None,
                    )
                };
            let seq = with_publication_seq(&self.next_seqs, &self.session_id, |seq| seq);
            self.sink.publish_replay_from_worker(
                &self.session_id,
                seq,
                &notice,
                lease.epoch(),
                subject,
                None,
            );
        }
        Ok(())
    }
}

impl<S: BroadcastSink> Drain<S> {
    async fn resolve_establishment(
        &self,
        lease: &Lease,
        delivery: &Arc<crate::acp::event_sender::EstablishmentDelivery>,
    ) -> crate::acp::event_sender::EstablishmentResolution {
        use crate::acp::establishment::EstablishmentRefusal;
        use crate::acp::event_sender::EstablishmentResolution;
        let Some(projection) = self.projection.clone() else {
            return EstablishmentResolution::Unconfirmed;
        };
        if !projection
            .delivery()
            .as_ref()
            .is_some_and(|original| Arc::ptr_eq(original, delivery))
        {
            return EstablishmentResolution::Superseded;
        }
        let (source, destination, admission) = {
            let workers = self.workers.lock().await;
            let lifecycle = lock_recover(&self.lifecycle);
            if lifecycle.current_lease(&self.session_id).as_ref() != Some(lease) {
                return EstablishmentResolution::Superseded;
            }
            if let Some(receipt) = &delivery.receipt {
                let owned = workers
                    .get(&self.session_id)
                    .filter(|handle| handle.lease == *lease)
                    .is_some_and(|handle| handle.client.connected_runner() == Some(receipt.owner))
                    || lease.retirement().retains_original_client(receipt.owner);
                if !owned
                    || receipt.owner.birth_fingerprint.is_none()
                    || !receipt.attempt.same_source(&delivery.attempt)
                {
                    return EstablishmentResolution::Superseded;
                }
            }
            let Ok(Some(source)) = lease.native_scope() else {
                return EstablishmentResolution::Unconfirmed;
            };
            let Some(admission) = lease.admission() else {
                return EstablishmentResolution::Unconfirmed;
            };
            let destination = lease
                .retirement()
                .binding_checkpoint()
                .map(|checkpoint| checkpoint.destination.clone())
                .or_else(|| {
                    lease
                        .retirement()
                        .identity_scope()
                        .map(|custody| custody.scope.clone())
                })
                .unwrap_or_else(|| source.clone());
            (source, destination, admission)
        };
        let sink = Arc::clone(&self.sink);
        let store = admission.store;
        let id = self.session_id.clone();
        let lifecycle = Arc::clone(&self.lifecycle);
        let original = lease.clone();
        let identity_only = self.identity_only;
        let checkpoint = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let _native = store.storage().acquire_instance_lifecycle_lock(&id)?;
            let (resolution, destination, generation) =
                if identity_only || original.cancellation().is_cancelled() {
                    projection.retirement_checkpoint_under_native_lock(
                        store.as_ref(),
                        sink.as_ref(),
                        &destination,
                    )?
                } else {
                    projection.checkpoint_under_native_lock(
                        store.as_ref(),
                        sink.as_ref(),
                        &destination,
                    )?
                };
            let current = lock_recover(&lifecycle);
            anyhow::ensure!(
                current.current_lease(&id).as_ref() == Some(&original)
                    && original.resolve_establishment_scope(&source, destination, generation),
                EstablishmentRefusal::Superseded
            );
            Ok(resolution)
        })
        .await;
        let resolution = match checkpoint {
            Ok(Ok(resolution)) => resolution,
            Ok(Err(error)) if error.is::<EstablishmentRefusal>() => {
                return if matches!(
                    error.downcast_ref::<EstablishmentRefusal>(),
                    Some(EstablishmentRefusal::Superseded)
                ) {
                    EstablishmentResolution::Superseded
                } else {
                    EstablishmentResolution::Unconfirmed
                };
            }
            error => {
                warn!(target: "acp.establishment", session = %self.session_id,
                    ?error, "original establishment checkpoint remains unconfirmed");
                return EstablishmentResolution::Unconfirmed;
            }
        };
        if self.identity_only || lease.cancellation().is_cancelled() {
            EstablishmentResolution::Retiring
        } else {
            resolution
        }
    }

    async fn acknowledge_original_context_reset(
        &mut self,
        lease: &Lease,
        delivery: &crate::acp::event_sender::EstablishmentDelivery,
        postimage: &crate::acp::establishment::EstablishmentPostimage,
    ) -> bool {
        let Some(pending) = self.context_reset.clone() else {
            return true;
        };
        let Some(receipt) = delivery.receipt.as_ref() else {
            return false;
        };
        let client = {
            let workers = self.workers.lock().await;
            let Some(handle) = workers
                .get(&self.session_id)
                .filter(|handle| handle.lease == *lease)
            else {
                return false;
            };
            Arc::clone(&handle.client)
        };
        let Some(context) = client.original_request_context().map(Arc::new) else {
            return false;
        };
        if context.receipt.as_ref() != Some(receipt)
            || receipt.attempt.profile != pending.profile
            || receipt.postimage(receipt.attempt.context).ok().as_ref() != Some(postimage)
        {
            return false;
        }
        let Some(admission) = lease.admission() else {
            return false;
        };
        let store = admission.store;
        let workers = Arc::clone(&self.workers);
        let lifecycle = Arc::clone(&self.lifecycle);
        let original = lease.clone();
        let id = self.session_id.clone();
        let proof = Arc::clone(&context);
        let reason = pending.reason;
        let acknowledged =
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let receipt = proof
                    .receipt
                    .as_ref()
                    .ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?;
                let assigned = receipt
                    .session_id()
                    .ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?;
                anyhow::ensure!(
                    store.storage().profile() == pending.profile,
                    crate::acp::establishment::EstablishmentRefusal::Superseded
                );
                loop {
                    drop(workers.blocking_lock());
                    let _effect = match proof.effect_guard() {
                        Ok(guard) => guard,
                        Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                            drop(worker_registry::acquire_registry_lock(&id)?);
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    let Ok(mut installed) = workers.try_lock() else {
                        continue;
                    };
                    let handle = installed
                        .get_mut(&id)
                        .filter(|handle| {
                            handle.lease == original && Arc::ptr_eq(&handle.client, &client)
                        })
                        .ok_or(crate::acp::establishment::EstablishmentRefusal::Superseded)?;
                    {
                        let current = lock_recover(&lifecycle);
                        anyhow::ensure!(
                            current.current_lease(&id).as_ref() == Some(&original)
                                && !original.cancellation().is_cancelled(),
                            crate::acp::establishment::EstablishmentRefusal::Superseded
                        );
                    }
                    crate::migrations::v033_isolate_sandbox_content::acknowledge_context_reset(
                    store.storage(), &id,
                    crate::migrations::v033_isolate_sandbox_content::NativeContextView::Structured,
                    original.epoch(), &pending.transactions, Some(assigned),
                )?;
                    let current = lock_recover(&lifecycle);
                    anyhow::ensure!(
                        current.current_lease(&id).as_ref() == Some(&original),
                        crate::acp::establishment::EstablishmentRefusal::Superseded
                    );
                    handle.native_session_id = Some(assigned.to_owned());
                    if let WorkerKind::Runner { spawn_config } = &mut handle.kind {
                        spawn_config.stored_acp_session_id = Some(assigned.to_owned());
                        spawn_config.seed_history_replay = false;
                        spawn_config.fork_from = None;
                    }
                    return Ok(());
                }
            })
            .await;
        if !matches!(acknowledged, Ok(Ok(()))) {
            warn!(target: "acp.establishment", session = %self.session_id, ?acknowledged,
                "sandbox acknowledgment failed; native receipt remains committed");
            return false;
        }
        self.context_reset = None;
        self.clear_pending_context_reset();
        self.notify.notify_waiters();
        let mut notice = AcpEventData::from_history(Event::SessionContextReset { reason });
        notice.metadata.native_origin = context.origin();
        notice.metadata.scope = EventScope::SessionCurrent;
        notice.current_scope = Some(context);
        notice.provider_fence = self.provider_fence_for(lease).cloned();
        let published = matches!(
            self.publish_owned(&self.publication_authority(), lease, notice, None, None)
                .await
                .2,
            OwnedPublication::Published { .. }
        );
        self.reset_published |= published;
        published
    }

    async fn pump(self, inbound: mpsc::Receiver<SdkEvent>, lease: &Lease) -> (Self, StreamEnd) {
        let mut drain = self;
        drain.reset_published = false;
        let authority = drain.publication_authority();
        let mut end = StreamEnd::default();
        let mut established = false;
        #[cfg(any(test, debug_assertions))]
        let receive_owner = drain.receive_owner.take();
        {
            let mut buffered = VecDeque::new();
            let mut eof = false;
            let receive = |inbound| {
                receive_incoming(
                    inbound,
                    lease,
                    #[cfg(any(test, debug_assertions))]
                    receive_owner.as_ref(),
                )
            };
            let read = receive(inbound);
            tokio::pin!(read);
            loop {
                if lease.retirement().detach.is_cancelled() || end.switch_abandoned {
                    break;
                }
                let (incoming, _pending) = match buffered.pop_front() {
                    Some(item) => item,
                    None if eof => break,
                    None => {
                        let (inbound, item) = read.as_mut().await;
                        let Some(item) = item else { break };
                        read.set(receive(inbound));
                        item
                    }
                };
                #[cfg(any(test, debug_assertions))]
                if matches!(&incoming, SdkEvent::Data(data) if matches!(data.event.as_ref(), Event::UsageUpdated { .. }))
                {
                    crate::acp::startup_claim::retry_test_gate::RevertGate::wait(&format!(
                        "{}#sdk-usage",
                        drain.session_id
                    ))
                    .await;
                }
                // Complete exactly one item at a time: later reads cannot run its
                // authority checks, advance replay, or resolve acknowledgments.
                let complete = drain.complete_incoming(
                    &authority,
                    incoming,
                    lease,
                    &mut end,
                    &mut established,
                );
                tokio::pin!(complete);
                loop {
                    tokio::select! {
                        biased;
                        () = &mut complete => break,
                        (inbound, item) = &mut read, if !eof && buffered.len() < READ_AHEAD_CAPACITY => {
                            if let Some(item) = item {
                                buffered.push_back(item);
                                read.set(receive(inbound));
                            } else {
                                eof = true;
                            }
                        }
                    }
                }
            }
        }
        #[cfg(any(test, debug_assertions))]
        {
            drain.receive_owner = receive_owner;
        }
        end.established = established;
        (drain, end)
    }

    async fn complete_incoming(
        &mut self,
        authority: &Arc<PublicationAuthority<S>>,
        incoming: SdkEvent,
        lease: &Lease,
        end: &mut StreamEnd,
        established: &mut bool,
    ) {
        use crate::acp::event_sender::EstablishmentResolution;
        let data = match incoming {
            SdkEvent::EstablishmentClosed { delivery } => {
                let mut resolution = self.resolve_establishment(lease, &delivery).await;
                if matches!(
                    &resolution,
                    EstablishmentResolution::Blocked | EstablishmentResolution::Restored
                ) && delivery.original
                    && delivery.attempt.switch_source.is_some()
                    && lease.switch_awaits_start()
                {
                    end.switch_failure_checkpointed = true;
                    if matches!(&resolution, EstablishmentResolution::Restored)
                        && delivery.complete
                        && delivery.refused()
                        && matches!(
                            &delivery.attempt.target,
                            crate::acp::establishment::EstablishmentTarget::Load { .. }
                        )
                    {
                        lease.note_switch_refusal();
                    }
                }
                if !delivery.complete && !matches!(&resolution, EstablishmentResolution::Superseded)
                {
                    // A durable blocked row can end the switch wait, but an incomplete
                    // SDK delivery still gets the original Unconfirmed acknowledgement.
                    resolution = EstablishmentResolution::Unconfirmed;
                }
                if let EstablishmentResolution::Applied(postimage) = &resolution {
                    if !self
                        .acknowledge_original_context_reset(lease, &delivery, postimage)
                        .await
                    {
                        resolution = EstablishmentResolution::Unconfirmed;
                        end.startup_failed = true;
                        if lease.switch_awaits_start() {
                            *lock_recover(&self.startup_error) = Some(AcpError::Spawn(
                                "Could not commit the isolated native context".into(),
                            ));
                        }
                    }
                }
                delivery.resolve(resolution);
                return;
            }
            SdkEvent::ControlPlaneLoss(loss) => {
                let observation = loss.observation;
                self.publish_connection_loss(authority, lease, loss).await;
                if end.switch_failure_checkpointed
                    && lease.switch_awaits_start()
                    && observation.source == crate::acp::state::AcpConnectionSource::Native
                {
                    // Native EOF is a channel loss, not proof that the runner died.
                    *lock_recover(&self.startup_error) =
                        Some(AcpError::ConnectionUnavailable(observation));
                    end.switch_abandoned = true;
                }
                return;
            }
            SdkEvent::Data(data) => data,
        };
        let mut data = data;
        if is_provider_observation(&data.event) {
            self.observe_provider_prompt(lease, &data.event, end).await;
            return;
        }
        // A failed private write cannot make a rejected reply qualifying.
        if matches!(data.event.as_ref(), Event::Stopped { prompt_response: Some(response), .. }
            if self.unstored_invalidations.contains(&response.request_id))
        {
            if let Event::Stopped {
                prompt_response, ..
            } = Arc::make_mut(&mut data.event)
            {
                *prompt_response = None;
            }
        }
        data.provider_fence = self.provider_fence_for(lease).cloned();
        let restored_evidence_gap = data.provider_fence.is_some()
            && self.restored_candidate.is_some()
            && !self.restored_candidate_completed
            && matches!(
                data.event.as_ref(),
                Event::Stopped {
                    prompt_response: None,
                    ..
                }
            );
        let projection = self.projection.clone();
        let mut processed = projection
            .as_deref()
            .and_then(|state| state.received_event());
        let ordinal = processed.as_ref().map(|event| event.ordinal());
        let replay = projection.as_ref().and_then(|state| {
            let (attempt, first) = state.original_window()?;
            let ordinal = ordinal.filter(|ordinal| state.original_range_contains(*ordinal))?;
            let replay = state
                .take_replay()
                .unwrap_or_else(|| crate::acp::event_store::ReplayCommit::new(attempt, first));
            Some((ordinal, replay))
        });
        let recovery_diagnostic = self.recovery.is_some()
            && matches!(data.event.as_ref(), Event::AgentStartupError { .. })
            && data.metadata.native_origin.is_none();
        if recovery_diagnostic {
            end.startup_failed = true;
        }
        let captured = lease.switch_awaits_start() && self.capture_switch_failure(&data.event, end);
        let (mut data, replay, publication) = if captured
            || (matches!(data.event.as_ref(), Event::AgentStartupError { .. })
                && (self.restart_intended(lease.epoch()) || recovery_diagnostic))
        {
            (data, replay, OwnedPublication::Discarded)
        } else {
            self.publish_owned(authority, lease, data, replay, None)
                .await
        };
        if let Some(journal) = data.journal_publication.take() {
            _ = journal.send(matches!(
                publication,
                OwnedPublication::Published { current: true }
            ));
        }
        if let (Some(projection), Some((_, mut replay))) = (&projection, replay) {
            // A failure held for the switch is not missing history.
            if !captured && !matches!(publication, OwnedPublication::Published { .. }) {
                replay.reject();
                projection.lost();
            }
            projection.retain_replay(Some(replay));
        }
        if let Some(processed) = processed.as_mut() {
            processed.complete();
        }
        drop(processed);
        if matches!(publication, OwnedPublication::Published { .. }) {
            self.reset_published |=
                matches!(data.event.as_ref(), Event::SessionContextReset { .. });
            if restored_evidence_gap {
                self.interrupt_provider_outcome(lease, ProviderSwitchReason::EvidenceGap)
                    .await;
                self.restored_candidate = None;
                self.restored_candidate_completed = false;
            }
        }
        match publication {
            OwnedPublication::Published { current: true } => {}
            OwnedPublication::Failed
                if !*established
                    && data.metadata.native_autonomous.is_none()
                    && data.metadata.scope == EventScope::SessionCurrent
                    && matches!(data.event.as_ref(),Event::Stopped { reason,.. } if reason == "rate_limited") =>
            {
                lock_recover(&self.orphan_stops)
                    .entry(self.session_id.clone())
                    .or_insert(OrphanStop::owed("rate_limited"));
                end.rate_limited = true;
                return;
            }
            OwnedPublication::Published { current: false }
            | OwnedPublication::Discarded
            | OwnedPublication::Failed => return,
            OwnedPublication::Superseded => {
                end.superseded = true;
                return;
            }
        }
        if data.metadata.native_autonomous.is_some() {
            return;
        }
        match data.event.as_ref() {
            Event::Stopped { reason, .. } => match reason.as_str() {
                "agent_unresponsive" | "prompt_orphaned" | "user_forced" => {
                    end.agent_unresponsive = true;
                    // Only the durable, current Stop guard sets this prompt witness.
                    if data.metadata.stopped_prompt.is_some() {
                        end.escalated_stop = data.metadata.native_origin;
                    }
                }
                "rate_limited"
                    if !*established || data.metadata.observes_native_idle_boundary() =>
                {
                    end.rate_limited = true;
                }
                _ => {}
            },
            Event::AgentStartupError { .. } if !*established => end.startup_failed = true,
            Event::AcpSessionAssigned {
                acp_session_id,
                connection_ready: true,
                ..
            } => {
                *established = true;
                end.rate_limited = false;
                self.recovery = None;
                lease.answer_switch(Ok(SwitchConversation {
                    id: acp_session_id.clone(),
                    context_reset: self.reset_published,
                }));
            }
            _ => {}
        }
    }

    /// Whether a restart is pending for the runner on record, or for that of the lease at `epoch`
    /// once the runner has deleted its record. A marker naming another generation belongs to a
    /// different runner, so a replacement's genuine error passes.
    fn restart_intended(&self, epoch: u64) -> bool {
        let Some(marker) = worker_registry::peek_restart_marker(&self.session_id) else {
            return false;
        };
        let generation = match worker_registry::load(&self.session_id).ok().flatten() {
            Some(record) => record.generation,
            None => lock_recover(&self.lifecycle)
                .running(&self.session_id)
                .filter(|(lease, _)| lease.epoch() == epoch)
                .and_then(|(_, identity)| identity)
                .map_or(0, |identity| identity.generation),
        };
        marker == generation
    }
    fn clear_pending_context_reset(&self) -> bool {
        lock_recover(&self.pending_context_resets).remove(&self.session_id)
    }

    /// Respawn retags its handle before awaiting; replacements never transfer ownership here.
    async fn retain_retiring_handle(&self, lease: &Lease) -> bool {
        let mut workers = self.workers.lock().await;
        if lock_recover(&self.lifecycle)
            .current_lease(&self.session_id)
            .as_ref()
            != Some(lease)
        {
            return false;
        }
        if workers
            .get(&self.session_id)
            .is_some_and(|handle| handle.lease != *lease)
        {
            return false;
        }
        if let Some(handle) = workers.remove(&self.session_id) {
            super::teardown::retain_worker(
                lease,
                handle,
                lease.spawned_runner().or_else(|| lease.previous_runner()),
            );
        }
        true
    }

    /// The pump has stopped; no event follows this settlement.
    async fn settle_retirement(
        &self,
        lease: &Lease,
        settlement: crate::acp::runner_lifecycle::Settlement,
    ) {
        settle_sweeping_if_owed(
            &self.process_control,
            &self.lifecycle,
            &self.notify,
            super::teardown::StopPublication {
                workers: &self.workers,
                sink: &*self.sink,
                seqs: &self.next_seqs,
            },
            lease,
            settlement,
            super::teardown::CompletionPublisher::CurrentDrain,
        )
        .await;
    }

    async fn probe_container(&self, lease: &Lease) -> Option<(ContainerState, Instant)> {
        let name = self
            .workers
            .lock()
            .await
            .get(&self.session_id)
            .filter(|handle| handle.lease == *lease)
            .and_then(|handle| handle.container.clone())?;
        let asked = || {
            worker_registry::stop_requested(&self.session_id)
                || self.restart_intended(lease.epoch())
        };
        if asked() {
            return None;
        }
        let began = Instant::now();
        let state = match probe_sandbox_container(name).await {
            ContainerState::Gone if asked() => ContainerState::Present,
            state => state,
        };
        Some((state, began))
    }

    /// Keep ownership until a native, requested, or unprovable teardown settles.
    async fn drop_handle(&self, lease: &Lease) {
        self.retire_closed_handle(lease, false, false).await;
    }

    async fn retire_closed_handle(&self, lease: &Lease, gone: bool, switching: bool) {
        let mut detached = false;
        let (lease, gone) = loop {
            match self.try_drop_handle(lease, gone, detached).await {
                Ok(ClosedHandle::Done) => return,
                Ok(ClosedHandle::Retire(lease, gone)) => break (lease, gone),
                Ok(ClosedHandle::DetachWork) => {
                    // Tracking completion flushes the shared writer. Queued SDK events
                    // can need `workers` and the registry lock before that flush lands.
                    detached = self.detach_stopped_worker_work();
                    if !detached && !self.wait_for_registry(lease).await {
                        return;
                    }
                    // Stop or replacement could have moved the lease during the flush.
                }
                Err(()) if self.wait_for_registry(lease).await => {}
                Err(()) => return,
            }
        };
        if gone && !switching {
            self.publish(container_gone_error());
        }
        super::teardown::retire_registered_clients(&self.lifecycle, &lease).await;
        let settlement =
            super::teardown::tear_down_lease(&*self.process_control, &lease, false).await;
        self.settle_retirement(&lease, settlement).await;
    }

    async fn wait_for_registry(&self, lease: &Lease) -> bool {
        let cancellation = lease.cancellation();
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => false,
            _ = tokio::time::sleep(Duration::from_millis(50)) =>
                lock_recover(&self.lifecycle).current_lease(&self.session_id).as_ref() == Some(lease),
        }
    }

    async fn try_drop_handle(
        &self,
        lease: &Lease,
        gone: bool,
        detached: bool,
    ) -> Result<ClosedHandle, ()> {
        let mut workers = self.workers.lock().await;
        let mut lifecycle = lock_recover(&self.lifecycle);
        let Some((current, identity)) = lifecycle.running(&self.session_id) else {
            return Ok(ClosedHandle::Done);
        };
        if &current != lease
            || workers
                .get(&self.session_id)
                .is_some_and(|handle| handle.lease != *lease)
        {
            return Ok(ClosedHandle::Done);
        }
        let Ok(Some(registry)) = worker_registry::try_registry_lock(&self.session_id) else {
            #[cfg(any(test, debug_assertions))]
            if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                _ = entered.send(());
            }
            return Err(());
        };
        let owner_ended = identity.is_some_and(|owner| {
            owner.birth_fingerprint.is_some() && !self.process_control.is_alive(owner)
        });
        let requested = match super::launch::claimed_stop_for_lease(&registry, lease, identity) {
            Ok(requested) => requested.is_some(),
            Err(_) if owner_ended => false,
            Err(_) => {
                #[cfg(any(test, debug_assertions))]
                if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                    _ = entered.send(());
                }
                return Err(());
            }
        };
        let record = match registry.record() {
            Ok(record) => record,
            Err(_) if owner_ended => None,
            Err(_) => return Err(()),
        };
        let gone = gone
            && !requested
            && identity.is_none_or(|owner| {
                worker_registry::peek_restart_marker(&self.session_id) != Some(owner.generation)
            });
        let needs_retirement = requested || owner_ended
            || record.as_ref().is_some_and(|record|
                record.agent_key == "prime-agent" || record.prime_runtime.is_some())
            || workers.get(&self.session_id).is_some_and(|handle| matches!(
                &handle.kind, WorkerKind::Runner { spawn_config } if spawn_config.uses_native_prime()));
        if !needs_retirement && !gone {
            if !detached {
                return Ok(ClosedHandle::DetachWork);
            }
            workers.remove(&self.session_id);
            lifecycle.release_running(lease);
            drop(lifecycle);
            if self.clear_pending_context_reset() {
                self.notify.notify_waiters();
            }
            return Ok(ClosedHandle::Done);
        }
        let decision = if requested || gone {
            lifecycle.begin_stop(&self.session_id, "user_stopped", false)
        } else {
            lifecycle.begin_connection_retirement(lease)
        };
        let crate::acp::runner_lifecycle::StopDecision::TearDown { lease, identity } = decision
        else {
            return Ok(ClosedHandle::Done);
        };
        if let Some(handle) = workers.remove(&self.session_id) {
            super::teardown::capture_adapter_route_from_record(
                &lease,
                &handle.client,
                identity,
                record.as_ref(),
            );
            lease.retirement().record_worker(handle);
        }
        if self.clear_pending_context_reset() {
            self.notify.notify_waiters();
        }
        Ok(ClosedHandle::Retire(lease, gone))
    }

    /// End tracking that cannot resume after the worker handle closes.
    fn detach_stopped_worker_work(&self) -> bool {
        super::publish::complete_disconnected_worker_work(
            &*self.sink,
            &self.next_seqs,
            &self.session_id,
            "the worker that was tracking this sub-agent stopped; tracking stopped",
        )
    }

    /// A runner that closed only its control channel still owns its agent and
    /// turn, so dial it again under the same lease rather than replace it.
    /// Reports the loss when the worker cannot be recovered that way.
    async fn recover_control_loss(
        mut self,
        lease: &Lease,
        end: &StreamEnd,
    ) -> (Self, Option<mpsc::Receiver<SdkEvent>>) {
        let recovery = self.recovery.take().filter(|_| !end.established);
        let observed = {
            let workers = self.workers.lock().await;
            workers
                .get(&self.session_id)
                .filter(|handle| handle.lease == *lease)
                .filter(|handle| {
                    !matches!(&handle.kind, WorkerKind::Runner { spawn_config }
                    if spawn_config.uses_native_prime())
                })
                .filter(|handle| {
                    handle.client.connection_unavailable().is_none_or(|loss| {
                        loss.source != crate::acp::state::AcpConnectionSource::Native
                    })
                })
                .map(|handle| (Arc::clone(&handle.client), handle.client.control_loss()))
        };
        let Some((client, observed)) = observed else {
            return (self, None);
        };
        let (loss, attempts) = match recovery {
            Some(recovery) if end.startup_failed || observed.is_some() => {
                (recovery.loss, recovery.attempts)
            }
            Some(recovery) => {
                self = self.report_control_loss(lease, client, recovery.loss).await;
                return (self, None);
            }
            None => match observed {
                Some(loss) => (loss, 0),
                None => return (self, None),
            },
        };
        match self
            .reattach_same_runner(lease, &client, loss, attempts)
            .await
        {
            Some((inbound, recovery)) => {
                self.recovery = Some(recovery);
                (self, Some(inbound))
            }
            None => {
                self = self.report_control_loss(lease, client, loss).await;
                (self, None)
            }
        }
    }

    async fn report_control_loss(
        self,
        lease: &Lease,
        client: Arc<AcpClient>,
        loss: ControlLoss,
    ) -> Self {
        let authority = self.publication_authority();
        let diagnostic = if loss.proxied && !self.restart_intended(lease.epoch()) {
            if loss.sign_in_reported {
                proxy_sign_in_error(None)
            } else {
                Event::IntegrationLost {
                    reason: IntegrationLostReason::ProxyExited,
                }
            }
        } else {
            Event::startup_error("Agent connection failed: runner control channel closed")
        };
        for event in [
            Event::Stopped {
                reason: "runner_control_lost".into(),
                initiator: None,
                prompt_response: None,
            },
            diagnostic,
        ] {
            let is_diagnostic = !matches!(&event, Event::Stopped { .. });
            if is_diagnostic {
                if let Some(carried) = lease.carried_prompts() {
                    let epoch = lease.epoch();
                    loop {
                        let attempt = Arc::clone(&authority);
                        let prompts = carried.clone();
                        let result = super::sink::write_worker(
                            self.sink.as_ref(),
                            move || {
                                let mut unwritten = false;
                                prompts
                                    .try_end_turns(|| {
                                        let seq = with_publication_seq(
                                            &attempt.next_seqs,
                                            &attempt.session_id,
                                            |seq| seq,
                                        );
                                        unwritten = !attempt
                                            .sink
                                            .publish_replay_from_worker(
                                                &attempt.session_id,
                                                seq,
                                                &AcpEventData::from_host(Event::Stopped {
                                                    reason: "user_stopped".into(),
                                                    initiator: None,
                                                    prompt_response: None,
                                                }),
                                                epoch,
                                                None,
                                                None,
                                            )
                                            .1;
                                    })
                                    .then_some(unwritten)
                            },
                            #[cfg(any(test, debug_assertions))]
                            None,
                        )
                        .await
                        .expect("event writer dropped carried turn publication attempt");
                        if let Some(unwritten) = result {
                            if unwritten {
                                lock_recover(&self.orphan_stops)
                                    .entry(self.session_id.clone())
                                    .or_insert(OrphanStop::owed("user_stopped"));
                            }
                            break;
                        }
                        let prompts = carried.clone();
                        tokio::task::spawn_blocking(move || prompts.wait_for_turns())
                            .await
                            .expect("carried prompts wait");
                    }
                }
            }
            // The switch that waits for this launch reports the failure.
            if is_diagnostic && lease.switch_awaits_start() {
                break;
            }
            let data = AcpEventData::from_host(event);
            if matches!(
                self.publish_owned(&authority, lease, data, None, Some((&client, loss)))
                    .await
                    .2,
                OwnedPublication::Superseded
            ) {
                break;
            }
        }
        self
    }

    /// Dials the runner until one attempt is installed. The client bounds the
    /// wait for resume confirmation while the drain publishes its replay.
    async fn reattach_same_runner(
        &mut self,
        lease: &Lease,
        lost: &Arc<AcpClient>,
        loss: ControlLoss,
        attempts: u32,
    ) -> Option<(mpsc::Receiver<SdkEvent>, Recovery)> {
        let session_id = &self.session_id;
        if lease.prime() != PrimeOwnership::NotPrime {
            return None;
        }
        let identity = lock_recover(&self.lifecycle)
            .running(session_id)
            .filter(|(current, _)| current == lease)
            .and_then(|(_, identity)| identity)
            .filter(|identity| identity.birth_fingerprint.is_some())?;
        for attempt in attempts + 1..=CONTROL_REATTACH_ATTEMPTS {
            if attempt > 1 {
                tokio::time::sleep(RESPAWN_BACKOFF).await;
            }
            let resume_by = tokio::time::Instant::now() + CONTROL_REATTACH_DEADLINE;
            let record = loop {
                if lease.cancellation().is_cancelled()
                    || worker_registry::stop_requested(session_id)
                    || tokio::time::Instant::now() >= resume_by
                    || !lock_recover(&self.lifecycle)
                        .running(session_id)
                        .is_some_and(|(current, owner)| {
                            current == *lease && owner == Some(identity)
                        })
                {
                    return None;
                }
                match worker_registry::load_strict(session_id) {
                    Ok(Some(record))
                        if identity.owns_record(&record)
                            && worker_registry::is_record_live(&record) =>
                    {
                        break record;
                    }
                    Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                        tokio::task::yield_now().await;
                    }
                    _ => {
                        info!(
                            target: "acp.supervisor",
                            session = %session_id,
                            pid = identity.pid,
                            "runner that lost its control channel is gone or replaced; not reattaching"
                        );
                        return None;
                    }
                }
            };
            let stored_acp_session_id = record.stored_acp_session_id?;
            // Charge only a verified live runner, so a dead one pays just its respawn.
            if attempt == 1 && !self.admit_reattach(lease).await {
                return None;
            }
            let attempt_result = tokio::time::timeout_at(
                resume_by,
                lost.reattach(
                    stored_acp_session_id,
                    loss.turn_in_flight,
                    resume_by,
                    lease.clone(),
                ),
            )
            .await
            .unwrap_or(Err(AcpError::AttachTimedOut));
            match attempt_result {
                Ok(next) => {
                    let inbound = self
                        .install_reattached(lease, identity, lost, next, loss, resume_by)
                        .await?;
                    let recovery = Recovery {
                        loss,
                        attempts: attempt,
                    };
                    return Some((inbound, recovery));
                }
                Err(error) => warn!(
                    target: "acp.supervisor",
                    session = %session_id,
                    attempt,
                    %error,
                    "reattach after control channel loss failed"
                ),
            }
        }
        None
    }

    /// Reattaches share the respawn budget, so a channel that keeps closing
    /// ends in the ordinary park.
    async fn admit_reattach(&self, lease: &Lease) -> bool {
        let mut workers = self.workers.lock().await;
        let Some(handle) = workers
            .get_mut(&self.session_id)
            .filter(|handle| handle.lease == *lease)
        else {
            return false;
        };
        let now = Instant::now();
        handle
            .restart_history
            .retain(|t| *t >= now - RESTART_WINDOW);
        if handle.restart_history.len() as u32 >= MAX_RESPAWNS_IN_WINDOW {
            return false;
        }
        handle.restart_history.push(now);
        true
    }

    /// Installs a reattached client only if the lease and runner identity are
    /// still current and no stop was requested; otherwise releases it.
    async fn install_reattached(
        &mut self,
        lease: &Lease,
        identity: RunnerIdentity,
        lost: &Arc<AcpClient>,
        mut client: AcpClient,
        loss: ControlLoss,
        resume_by: tokio::time::Instant,
    ) -> Option<mpsc::Receiver<SdkEvent>> {
        let session_id = &self.session_id;
        let inbound = client.take_inbound()?;
        let client = Arc::new(client);
        let installed = if client.connected_runner() != Some(identity) {
            false
        } else {
            tokio::time::timeout_at(resume_by, async {
                loop {
                    {
                        let mut workers = self.workers.lock().await;
                        let lifecycle = lock_recover(&self.lifecycle);
                        let current =
                            lifecycle
                                .running(session_id)
                                .is_some_and(|(current, running)| {
                                    current == *lease && running == Some(identity)
                                });
                        let Some(handle) = workers.get_mut(session_id).filter(|handle| {
                            current && handle.lease == *lease && Arc::ptr_eq(&handle.client, lost)
                        }) else {
                            return false;
                        };
                        match worker_registry::try_registry_lock(session_id) {
                            Ok(Some(registry)) => {
                                if !matches!(registry.stop(), Ok(None))
                                    || !registry.record().ok().flatten().is_some_and(|record| {
                                        identity.owns_record(&record)
                                            && worker_registry::is_record_live(&record)
                                    })
                                {
                                    return false;
                                }
                                lease.retirement().replace_client(lost, &client);
                                handle.client = Arc::clone(&client);
                                return true;
                            }
                            Err(_) => return false,
                            Ok(None) => {}
                        }
                    }
                    if !self.wait_for_registry(lease).await {
                        return false;
                    }
                }
            })
            .await
            .unwrap_or(false)
        };
        if !installed {
            // Whatever won owns the runner; release only this channel.
            _ = client.shutdown().await;
            return None;
        }
        // The runner settled the lost channel's reverse calls, and the lost
        // connection's tailers ended with it.
        super::publish::cancel_orphaned_requests_on(&*self.sink, &self.next_seqs, session_id);
        let recovery = (|| -> anyhow::Result<_> {
            let agents = super::publish::collect_resumable_background_agent_launches(
                &*self.sink,
                &self.next_seqs,
                session_id,
                client.supports_subagents(),
            )?;
            let tasks = self.sink.unresolved_background_task_launches(session_id)?;
            Ok((agents, tasks))
        })();
        match recovery {
            Ok((agents, tasks)) => {
                if !agents.is_empty() {
                    _ = client.resume_background_tailing(agents).await;
                }
                if !tasks.is_empty() {
                    _ = client.resume_task_tailing(tasks).await;
                }
            }
            Err(error) => {
                warn!(target: "acp.resource", session = session_id, %error,
                    "resource tracking could not be restored");
                self.publish(Event::SessionNotice {
                    key: Some("resource-recovery".into()),
                    severity: "warning".into(),
                    title: "Background tracking could not be restored".into(),
                    description: Some(
                        "Retained history is preserved; no resource reader was started.".into(),
                    ),
                });
            }
        }
        info!(
            target: "acp.supervisor",
            session = %session_id,
            pid = identity.pid,
            turn_in_flight = loss.turn_in_flight,
            "reattached to the same runner after its control channel closed"
        );
        self.projection = client.establishment_projection();
        Some(inbound)
    }

    async fn escalated_exit(
        &self,
        lease: &Lease,
        terminal: Option<NativeEventOrigin>,
    ) -> Option<EscalatedExit> {
        let terminal = terminal?;
        let owner = terminal.owner.filter(|owner| {
            owner.birth_fingerprint.is_some()
                && lease.spawned_runner() == Some(*owner)
                && !self.process_control.is_alive(*owner)
        })?;
        if terminal.producer == lease.producer_id() {
            let deadline = Instant::now() + Duration::from_secs(1);
            while lease.owned_child_wait_pending() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            return lease
                .owned_child_reaped()
                .then_some(EscalatedExit::Child(owner));
        }

        // An attachment has no Child to reap. Match the terminal to the original receipt.
        let projection = lease.retirement().establishment_projection()?;
        let receipt = projection.receipt_snapshot()?;
        let applied = projection.applied()?;
        (receipt.owner == owner
            && receipt.attempt.producer == Some(terminal.producer)
            && receipt.attempt.id == terminal.attempt_id
            && applied.attempt_id == terminal.attempt_id)
            .then_some(EscalatedExit::Attached(owner))
    }

    /// Decide whether the closed worker respawns, publishing why when it does not.
    async fn approve_respawn(
        self,
        lease: &Lease,
        escalated_exit: Option<EscalatedExit>,
    ) -> (Self, Option<SpawnConfig>) {
        let session_id = &self.session_id;
        #[cfg(any(test, debug_assertions))]
        let mut contended = {
            let observation = if matches!(escalated_exit, Some(EscalatedExit::Attached(_))) {
                let mut observer = lock_recover(&ADOPTED_RESTART_FLOCK_OBSERVER);
                if observer
                    .as_ref()
                    .is_some_and(|observer| observer.lease == *lease)
                {
                    observer.take()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(AdoptedRestartFlockObservation {
                before_lock: (entered, release),
                contended,
                ..
            }) = observation
            {
                _ = entered.send(());
                _ = release.await;
                Some(contended)
            } else {
                None
            }
        };
        let decision = loop {
            match try_restart_decision(
                &self.workers,
                &self.lifecycle,
                session_id,
                lease,
                escalated_exit,
            )
            .await
            {
                Ok(decision) => break decision,
                Err(worker_registry::RegistryBusy) => {
                    #[cfg(any(test, debug_assertions))]
                    if let Some(entered) = contended.take() {
                        _ = entered.send(());
                    }
                    if !self.wait_for_registry(lease).await {
                        return (self, None);
                    }
                }
            }
        };
        match decision {
            RestartDecision::Respawn(config) => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    command = %config.spec.command,
                    stored_id = ?config.stored_acp_session_id,
                    "respawn approved; sleeping {}ms before restart",
                    RESPAWN_BACKOFF.as_millis()
                );
                return (self, Some(*config));
            }
            RestartDecision::BudgetBurned => {
                warn!(
                    target: "acp.supervisor",
                    session = %session_id,
                    max_respawns = MAX_RESPAWNS_IN_WINDOW,
                    window_secs = RESTART_WINDOW.as_secs(),
                    "restart budget burned; parking session"
                );
                // Keep the terminal startup diagnosis (such as missing sign-in) intact.
                let error = AcpEventData::from_history(Event::SessionNotice {
                    key: Some("restart-budget".into()),
                    severity: "error".into(),
                    title: "The agent keeps stopping".into(),
                    description: Some(
                        "Automatic restart is paused. Use the dashboard's conversation recovery controls if shown. Otherwise run aoe acp restart <session-id> to try again."
                            .into(),
                    ),
                });
                if lease.switch_awaits_start()
                    || matches!(
                        self.publish_owned(&self.publication_authority(), lease, error, None, None)
                            .await
                            .2,
                        OwnedPublication::Published { .. }
                    )
                {
                    self.drop_handle(lease).await;
                }
                return (self, None);
            }
            RestartDecision::LeaveToReconciler => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    "attached worker connection died; requeueing canonical admission"
                );
                let workers = self.workers.lock().await;
                let lifecycle = lock_recover(&self.lifecycle);
                if lifecycle.current_lease(session_id).as_ref() != Some(lease)
                    || !workers
                        .get(session_id)
                        .is_some_and(|handle| handle.lease == *lease)
                {
                    drop(lifecycle);
                    drop(workers);
                    return (self, None);
                }
                lock_recover(&self.startup_failures).insert(session_id.clone());
                lock_recover(&self.startup_requeues).insert(session_id.clone());
            }
            RestartDecision::Gone => return (self, None),
            RestartDecision::Fenced => {
                // Kernel-qualified exit can retire its own custody, not grant
                // the unreadable or missing file authority over a live runner.
                self.drop_handle(lease).await;
                return (self, None);
            }
            RestartDecision::UserStopped => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    "worker stop requested; settling its handle without respawn"
                );
                self.drop_handle(lease).await;
                return (self, None);
            }
        }
        self.drop_handle(lease).await;
        (self, None)
    }

    /// Relaunch the worker under a fresh respawn epoch; returns the new lease
    /// and event stream once it is installed.
    async fn respawn(
        &mut self,
        lease: &Lease,
        mut config: SpawnConfig,
        probe: Option<(ContainerState, Instant)>,
        escalated_stop: Option<NativeEventOrigin>,
    ) -> Option<(Lease, mpsc::Receiver<SdkEvent>)> {
        let session_id = &self.session_id;
        let original_prime = lease.prime();
        // Retag the existing handle while both admission gates are held.
        // This is still the same drain/client; launch_epoch remains unchanged.
        let mut retry = false;
        let begun = loop {
            if retry && !self.wait_for_registry(lease).await {
                return None;
            }
            retry = true;
            let mut refused = false;
            let attempt = {
                let mut workers = self.workers.lock().await;
                if workers
                    .get(session_id)
                    .is_none_or(|handle| handle.lease != *lease)
                {
                    return None;
                }
                // An owed Stopped lands before the respawn. The writer may need `workers`.
                let claim =
                    super::teardown::claim_orphan_stop(&self.orphan_stops, session_id, true);
                if !matches!(&claim, Ok(None)) {
                    drop(workers);
                    if let Ok(Some(event)) = claim {
                        if super::teardown::publish_orphan_stop(
                            &self.orphan_stops,
                            self.sink.as_ref(),
                            &self.next_seqs,
                            session_id,
                            event,
                        ) {
                            retry = false;
                            continue;
                        }
                    }
                    info!(
                        target: "acp.supervisor",
                        session = %session_id,
                        "the owed Stopped is not written; leaving the fresh spawn to the reconciler"
                    );
                    lock_recover(&self.startup_failures).insert(session_id.clone());
                    self.drop_handle(lease).await;
                    return None;
                }
                let mut lifecycle = lock_recover(&self.lifecycle);
                match worker_registry::try_registry_lock(session_id) {
                    Ok(Some(registry)) => {
                        if registry
                            .verify_resume(worker_registry::ResumeAuthority::Automatic, &None)
                            .is_err()
                        {
                            refused = true;
                            None
                        } else {
                            let begun = lifecycle.begin_respawn(lease);
                            if let Ok((next, _)) = &begun {
                                if let Some(carried) = lease.carried_prompts() {
                                    next.set_carried_prompts(carried);
                                }
                                workers.get_mut(session_id).expect("matching handle").lease =
                                    next.clone();
                            }
                            Some(begun)
                        }
                    }
                    _ => {
                        #[cfg(any(test, debug_assertions))]
                        if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                            _ = entered.send(());
                        }
                        None
                    }
                }
            };
            if let Some(begun) = attempt {
                break begun;
            }
            if refused {
                self.drop_handle(lease).await;
                return None;
            }
        };
        let Ok((respawn_lease, mut previous)) = begun else {
            debug!(
                target: "acp.supervisor",
                session = %session_id,
                "respawn skipped; the session's lease moved on"
            );
            return None;
        };
        let mut reservation = self.reservation_for_lease(respawn_lease.clone());
        // Fence completion through orphan publication and success bookkeeping.
        let _original_constructor = reservation.constructor.as_ref().map(|work| work.fork());
        config.generation = respawn_lease.epoch();
        config.launch_lease = Some(respawn_lease.clone());
        #[cfg(any(test, debug_assertions))]
        {
            let mut observed = RESPAWN_BACKOFF_OBSERVED.lock().unwrap();
            if observed.as_ref().is_some_and(|(id, _)| id == session_id) {
                let (_, entered) = observed.take().unwrap();
                _ = entered.send(());
            }
        }
        let container = probe.map_or(ContainerState::Present, |(state, _)| state);
        let remaining = probe.map_or(RESPAWN_BACKOFF, |(_, began)| {
            RESPAWN_BACKOFF.saturating_sub(began.elapsed())
        });
        tokio::select! {
            _ = respawn_lease.cancellation().cancelled() => {},
            _ = tokio::time::sleep(remaining) => {},
        }
        while !respawn_lease.cancellation().is_cancelled() {
            if let Ok(Some(registry)) = worker_registry::try_registry_lock(session_id) {
                if registry
                    .verify_resume(worker_registry::ResumeAuthority::Automatic, &None)
                    .is_err()
                {
                    drop(registry);
                    lock_recover(&self.lifecycle).begin_stop(session_id, "user_stopped", false);
                }
                break;
            }
            if !self.wait_for_registry(&respawn_lease).await {
                break;
            }
        }

        let cancelled = lock_recover(&self.lifecycle).cancel_requested(&respawn_lease);
        if cancelled.is_some() {
            if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                self.finish_cancelled(&respawn_lease, previous).await;
            }
            return None;
        }
        let predecessor = previous;
        let retire_prime = original_prime != PrimeOwnership::NotPrime;
        if retire_prime {
            if previous.is_some() {
                respawn_lease.owe_previous_retirement();
            }
            let mut settlement = match previous {
                Some(identity) if identity.birth_fingerprint.is_none() => {
                    crate::acp::runner_lifecycle::Settlement::Unproven(Some(identity))
                }
                _ => tear_down_runner(&*self.process_control, session_id, previous).await,
            };
            if settlement == crate::acp::runner_lifecycle::Settlement::Proven
                && !matches!(
                    tokio::task::spawn_blocking(move || original_prime.retire()).await,
                    Ok(Ok(()))
                )
            {
                settlement = crate::acp::runner_lifecycle::Settlement::Unproven(previous);
            }
            if !matches!(settlement, crate::acp::runner_lifecycle::Settlement::Proven) {
                if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                    if !self.retain_retiring_handle(&respawn_lease).await {
                        return None;
                    }
                    respawn_lease.owe_stop_completion(None);
                    {
                        let _workers = self.workers.lock().await;
                        let lifecycle = lock_recover(&self.lifecycle);
                        if lifecycle.current_lease(session_id).as_ref() == Some(&respawn_lease) {
                            self.publish(Event::startup_error(
                                "Prime native termination is unproven; replacement remains blocked",
                            ));
                        }
                    }
                    self.settle_retirement(&respawn_lease, settlement).await;
                }
                return None;
            }
            previous = None;
        }
        let crashed = if lease.admission().is_some() {
            let Some(owner) = predecessor.filter(|owner| {
                owner.birth_fingerprint.is_some()
                    && (retire_prime || !self.process_control.is_alive(*owner))
            }) else {
                self.settle_refused_respawn(lease, &respawn_lease, previous, retire_prime)
                    .await;
                return None;
            };
            Some(owner)
        } else {
            None
        };
        let predecessor_gone = retire_prime || crashed.is_some();
        respawn_lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        // The MCP launch commit must use the exact retained admission, not the dead
        // producer's old row generation. Nothing has issued the new Load yet.
        let reload = if let Some(owner) = crashed {
            match prepare_crash_reload(
                &respawn_lease,
                lease,
                owner,
                escalated_stop,
                self.sink.as_ref(),
            )
            .await
            {
                Ok((admission, retained)) => {
                    config.stored_acp_session_id = Some(retained);
                    config.fork_from = None;
                    config.seed_history_replay = false;
                    Some(admission)
                }
                Err(SupervisorError::RegistryBusy) => {
                    self.settle_refused_respawn(lease, &respawn_lease, previous, predecessor_gone)
                        .await;
                    return None;
                }
                Err(error) => {
                    if matches!(error, SupervisorError::StopSuperseded(_)) {
                        lock_recover(&self.lifecycle).begin_stop(session_id, "user_stopped", false);
                    }
                    self.refuse_if_dismissed(&config).await;
                    self.fail_launch(&respawn_lease, previous, &config, acp_error(error))
                        .await;
                    return None;
                }
            }
        } else {
            None
        };
        let release_reload = || async {
            if let Some(admission) = reload.as_ref() {
                admission
                    .release_unissued_selection(respawn_lease.producer_id())
                    .await;
            }
        };
        // Keep the environment and its durable MCP commit out of the cancellation future.
        let refreshed = await_resume_to_completion(
            reservation.cancellation(),
            Box::pin(Self::refresh_launch_env(
                &self.session_id,
                &mut config,
                container.runtime_use(),
            )),
        )
        .await
        .ok();
        self.refuse_if_dismissed(&config).await;
        let cancelled = lock_recover(&self.lifecycle).cancel_requested(&respawn_lease);
        let refreshed = refreshed.filter(|_| cancelled.is_none());
        if !matches!(&refreshed, Some(Ok(_))) {
            release_reload().await;
        }
        let Some(refreshed) = refreshed else {
            if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                self.finish_cancelled(&respawn_lease, previous).await;
            }
            return None;
        };
        let mcp_notices = match refreshed {
            Ok(notices) => notices,
            Err(AcpError::RegistryBusy) => {
                if !self
                    .settle_refused_respawn(lease, &respawn_lease, previous, predecessor_gone)
                    .await
                {
                    reservation.preserve_refused_owner();
                }
                return None;
            }
            Err(error) => {
                self.fail_launch(&respawn_lease, previous, &config, error)
                    .await;
                return None;
            }
        };
        for notice in mcp_notices {
            self.publish(notice);
        }
        if let Some((wrapper, base)) = &config.wrapper_substitution {
            log_wrapper_substitution(session_id, &config.tool, wrapper, base);
        }
        config.logged_subagents = self.sink.logged_subagent_ids(session_id);
        // A respawn first catches up with the launch definition in force now; a change during
        // its start prepares it again once more.
        let mut readmission = Readmission::new(config.source_profile.clone(), None);
        let setup = set_up_current(
            self.adapter_installer.as_ref(),
            &mut config,
            reservation.cancellation(),
            |event| self.publish(event),
            &mut readmission,
        )
        .await;
        let setup = setup.unwrap_or_else(|error| AdapterSetup::Failed(acp_error(error)));
        if !matches!(&setup, AdapterSetup::Ready) {
            release_reload().await;
        }
        match setup {
            AdapterSetup::Ready => {}
            AdapterSetup::Failed(error) => {
                self.refuse_if_dismissed(&config).await;
                self.fail_launch(&respawn_lease, previous, &config, error)
                    .await;
                return None;
            }
            AdapterSetup::Cancelled => {
                if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                    self.finish_cancelled(&respawn_lease, previous).await;
                }
                return None;
            }
        }
        // Keep the handshake result so Stop can retire the adapter-side session.
        respawn_lease.retirement().prepare_proxy_retry(&config);
        let mut launched = (self.launcher)(config.clone(), AcpSessionId(session_id.clone())).await;
        let mut redefined = false;
        if super::launch::definition_changed(&launched) {
            redefined = true;
            launched = match Self::redefine(&mut config).await {
                Ok(()) => super::launch::set_up_and_launch(
                    &self.launcher,
                    self.adapter_installer.as_ref(),
                    &mut config,
                    session_id,
                    reservation.cancellation(),
                    |event| self.publish(event),
                    &mut readmission,
                )
                .await
                .unwrap_or_else(|error| Err(acp_error(error))),
                Err(error) => Err(error),
            };
        }
        let mut degraded = None;
        let (retry, moves) = (!redefined, readmission.moves);
        let fallback = fall_back_after_failure(
            &self.lifecycle,
            &*self.process_control,
            &self.launcher,
            self.adapter_installer.as_ref(),
            &mut config,
            &mut launched,
            retry.then_some(&mut readmission),
            reservation.cancellation(),
            |event| self.publish(event),
        )
        .await
        .unwrap_or_else(|error| {
            launched = Err(acp_error(error));
            None
        });
        redefined |= readmission.moves > moves;
        if let Some(name) = fallback {
            degraded = Some(name.clone());
            let cancellation = reservation.cancellation();
            launched = match self.boot_neutral(&mut config, &name, cancellation).await {
                Ok(booted) if !redefined && super::launch::definition_changed(&booted) => {
                    match Self::redefine(&mut config).await {
                        Ok(()) => self
                            .boot_neutral(&mut config, &name, cancellation)
                            .await
                            .unwrap_or_else(Err),
                        Err(error) => Err(error),
                    }
                }
                Ok(booted) => booted,
                Err(refused) => Err(refused),
            };
        }
        if launched.is_err() && respawn_lease.spawned_runner().is_none() {
            release_reload().await;
        }
        let mut client = match launched {
            Ok(client) => client,
            Err(error @ (AcpError::RegistryBusy | AcpError::RetainedRuntimeUnavailable(_))) => {
                if self
                    .settle_refused_respawn(lease, &respawn_lease, previous, predecessor_gone)
                    .await
                {
                    debug!(target: "acp.supervisor", session = %session_id, %error,
                        "runtime admission deferred before replacement");
                    return None;
                }
                if respawn_lease.spawned_runner().is_some() {
                    self.retain_retiring_handle(&respawn_lease).await;
                    respawn_lease
                        .retirement()
                        .finish_registration(super::ConstructionFinish::new(
                            WorkerKind::Runner {
                                spawn_config: Box::new(config),
                            },
                            self.context_reset.clone(),
                            None,
                            true,
                        ));
                }
                reservation.preserve_refused_owner();
                debug!(target: "acp.supervisor", session = %session_id, %error,
                    "runtime admission deferred; retaining its owned construction");
                return None;
            }
            Err(e) => {
                if matches!(&e, AcpError::AttachInterrupted | AcpError::AttachTimedOut)
                    && respawn_lease.spawned_runner().is_none()
                    && self
                        .settle_refused_respawn(lease, &respawn_lease, previous, predecessor_gone)
                        .await
                {
                    debug!(target: "acp.supervisor", session = %session_id, %e,
                        "runtime attach interrupted before replacement");
                    return None;
                }
                self.refuse_if_dismissed(&config).await;
                self.fail_launch(&respawn_lease, previous, &config, e).await;
                return None;
            }
        };
        let Some(inbound) = client.take_inbound() else {
            warn!(
                target: "acp.supervisor",
                session = %session_id,
                "respawned client missing inbound receiver; parking",
            );
            let client = Arc::new(client);
            respawn_lease.retirement().record_client(&client, false);
            self.refuse_if_dismissed(&config).await;
            self.fail_launch(
                &respawn_lease,
                previous,
                &config,
                AcpError::Spawn("respawned ACP client had no inbound channel".into()),
            )
            .await;
            return None;
        };
        let client = Arc::new(client);
        respawn_lease.retirement().record_client(&client, false);
        if !respawn_lease.attest_runner().await {
            self.refuse_if_dismissed(&config).await;
            self.fail_launch(
                &respawn_lease,
                previous,
                &config,
                AcpError::Spawn(
                    "original child birth attestation unavailable; retirement remains owned".into(),
                ),
            )
            .await;
            return None;
        }
        let identity = client.runner_pid().map(|pid| {
            respawn_lease
                .spawned_runner()
                .or_else(|| {
                    worker_registry::load(session_id)
                        .ok()
                        .flatten()
                        .filter(|record| {
                            record.pid == pid && record.generation == respawn_lease.epoch()
                        })
                        .map(|record| RunnerIdentity::from_record(&record))
                })
                .unwrap_or_else(|| RunnerIdentity::unattested(pid, respawn_lease.epoch()))
        });

        self.refuse_if_dismissed(&config).await;
        let refused = {
            let mut guard = self.workers.lock().await;
            let mut lifecycle = lock_recover(&self.lifecycle);
            let Ok(Some(registry)) = worker_registry::try_registry_lock(session_id) else {
                self.defer_respawn_install(
                    &mut guard,
                    &mut reservation,
                    client,
                    inbound,
                    config,
                    identity,
                );
                return None;
            };
            let requested =
                match super::launch::claimed_stop_for_lease(&registry, &respawn_lease, identity) {
                    Ok(requested) => requested.is_some(),
                    Err(_) => {
                        self.defer_respawn_install(
                            &mut guard,
                            &mut reservation,
                            client,
                            inbound,
                            config,
                            identity,
                        );
                        return None;
                    }
                };
            let install = if requested {
                lifecycle.begin_stop(session_id, "user_stopped", false);
                Err(InstallError::Cancelled {
                    reason: "user_stopped".into(),
                })
            } else {
                lifecycle.install(&respawn_lease, identity)
            };
            match install {
                Ok(()) => match guard.get_mut(session_id) {
                    Some(handle) => {
                        handle.client = Arc::clone(&client);
                        handle.lease = respawn_lease.clone();
                        handle.native_session_id = None;
                        if let WorkerKind::Runner { spawn_config } = &mut handle.kind {
                            spawn_config.proxy.clone_from(&config.proxy);
                            spawn_config.degraded.clone_from(&config.degraded);
                            spawn_config.spec.clone_from(&config.spec);
                            spawn_config
                                .command_override
                                .clone_from(&config.command_override);
                            spawn_config.admitted.clone_from(&config.admitted);
                            spawn_config
                                .adapter_compat
                                .clone_from(&config.adapter_compat);
                        }
                        if let WorkerKind::Runner { spawn_config } = &mut handle.kind {
                            spawn_config.execution.clone_from(&config.execution);
                        }
                        if let (Some(pin), Some(execution)) =
                            (handle.pinned.as_mut(), config.execution.clone())
                        {
                            pin.execution = execution;
                        }
                        None
                    }
                    None => Some(InstallError::Stale),
                },
                Err(refusal) => Some(refusal),
            }
        };
        match refused {
            None => {}
            Some(InstallError::Cancelled { .. }) => {
                super::teardown::retire_client(&self.lifecycle, &respawn_lease, &client, identity)
                    .await;
                self.finish_cancelled(&respawn_lease, previous).await;
                return None;
            }
            Some(InstallError::Stale) => {
                warn!(
                    target: "acp.supervisor",
                    session = %session_id,
                    "respawn completed under a stale lease; tearing the runner down"
                );
                super::teardown::retire_client(&self.lifecycle, &respawn_lease, &client, identity)
                    .await;
                let converted = lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease);
                if converted {
                    lock_recover(&self.lifecycle).owe_sweep(&respawn_lease);
                    if !self.retain_retiring_handle(&respawn_lease).await {
                        return None;
                    }
                }
                let settlement =
                    super::teardown::tear_down_lease(&*self.process_control, &respawn_lease, false)
                        .await;
                self.settle_retirement(&respawn_lease, settlement).await;
                return None;
            }
        }
        drop(reservation);

        // The respawned client starts with an empty `pending_responders` and
        // no tailer is respawned on replay, so requests and background
        // sub-agents still unresolved in the log are orphaned by the crashed
        // worker this replaces.
        super::publish::cancel_orphaned_requests_on(&*self.sink, &self.next_seqs, session_id);
        super::publish::detach_orphaned_background_agents_on(
            &*self.sink,
            &self.next_seqs,
            session_id,
            super::publish::WORKER_REPLACED_DETACH_WARNING,
        );
        info!(
            target: "acp.supervisor",
            session = %session_id,
            "structured view worker respawned"
        );
        lock_recover(&self.incompatible_binaries).remove(session_id);
        lock_recover(&self.respawned_in_place).insert(session_id.clone());
        self.projection = client.establishment_projection();
        if let Some(name) = &degraded {
            self.publish(proxy_degraded_notice(name));
        }
        Some((respawn_lease, inbound))
    }

    /// Relaunch without the proxy that failed, under core's execution. `Err` is a refusal.
    async fn boot_neutral(
        &self,
        config: &mut SpawnConfig,
        name: &str,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Result<AcpClient, AcpError>, AcpError> {
        super::launch::boot_neutral(config, name)?;
        // The adapter runs without the plugin's proxy, so it runs core's fields.
        let (agent, profile, project) = (
            config.agent_key.clone(),
            config.source_profile.clone(),
            config.config_path.clone(),
        );
        let core = tokio::task::spawn_blocking(move || {
            super::launch::core_execution(&agent, profile.as_deref(), &project)
        })
        .await
        .ok()
        .map(|mut core| {
            // The relaunch runs the same command as before.
            core.own_command = config
                .execution
                .as_ref()
                .is_some_and(|execution| execution.own_command);
            core
        });
        if let Some(core) = &core {
            config.execution = Some(core.clone());
        }

        // A change during setup boots the current definition neutral instead.
        let mut readmission = Readmission::new(config.source_profile.clone(), None);
        readmission.neutral = Some((name.to_string(), core));
        super::launch::set_up_and_launch(
            &self.launcher,
            self.adapter_installer.as_ref(),
            config,
            &self.session_id,
            cancellation,
            |event| self.publish(event),
            &mut readmission,
        )
        .await
        .map_err(acp_error)
    }

    /// [`super::launch::redefine`] for a respawn, from the inputs its config kept.
    async fn redefine(config: &mut SpawnConfig) -> Result<(), AcpError> {
        let source_profile = config.source_profile.clone();
        super::launch::redefine(config, source_profile, None)
            .await
            .map(drop)
            .map_err(acp_error)
    }

    fn defer_respawn_install(
        &self,
        workers: &mut HashMap<String, super::WorkerHandle>,
        reservation: &mut ResumeReservation,
        client: Arc<crate::acp::acp_client::AcpClient>,
        inbound: mpsc::Receiver<SdkEvent>,
        config: SpawnConfig,
        identity: Option<RunnerIdentity>,
    ) {
        let lease = reservation.lease();
        if let Some(handle) = workers.remove(&self.session_id) {
            assert_eq!(
                &handle.lease, lease,
                "only the original respawn observation is transferred"
            );
            lease.retirement().record_worker(handle);
        }
        reservation.deferred = Some(super::DeferredConstruction::Installation(Box::new(
            super::ConstructionInstallation {
                client,
                inbound,
                identity,
                finish: super::ConstructionFinish::new(
                    WorkerKind::Runner {
                        spawn_config: Box::new(config),
                    },
                    self.context_reset.clone(),
                    None,
                    true,
                ),
                constructor: reservation.constructor.as_ref().map(|work| work.fork()),
            },
        )));
    }

    /// Re-resolve what may have changed since the first launch: model pins,
    /// host hook env, and MCP servers.
    pub(super) async fn refresh_launch_env(
        session_id: &str,
        config: &mut SpawnConfig,
        runtime: crate::acp::mcp_rewrite::RuntimeUse,
    ) -> Result<Vec<Event>, AcpError> {
        let agent = config.agent_key.clone();
        let profile = config.source_profile.clone().unwrap_or_default();
        let config_path = config.config_path.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                &profile,
                &config_path,
            )
        })
        .await;
        match &resolved {
            Ok(cfg) => refresh_spawn_model_effort(config, cfg.acp.acp_defaults_for(&agent)),
            Err(e) => warn!(
                target: "acp.supervisor",
                session = %session_id,
                error = %e,
                "model re-resolution on respawn failed; keeping the cached model"
            ),
        }

        let (target, native) = launch_keys(&config.agent_key, &config.wrapper_substitution);
        let mut claude_config_dir = None;
        if config.sandbox_info.is_none() {
            let mut host_environment = config.base_host_environment.clone();
            let minted = before_session_env(
                session_id,
                &config.tool,
                config.source_profile.clone().unwrap_or_default(),
                config.cwd.clone(),
            )
            .await;
            match minted {
                Ok(Ok(pairs)) => overlay_env(&mut host_environment, pairs),
                Ok(Err(e)) => {
                    host_environment = config.host_environment.clone();
                    warn!(
                        target: "acp.supervisor",
                        session = %session_id,
                        error = %e,
                        "before_session hook failed on respawn; reusing the last known environment"
                    )
                }
                Err(e) => {
                    host_environment = config.host_environment.clone();
                    warn!(
                        target: "acp.supervisor",
                        session = %session_id,
                        error = %e,
                        "before_session hook task failed on respawn; reusing the last known environment"
                    )
                }
            }
            claude_config_dir =
                apply_claude_store_pin(&mut host_environment, config.claude_store_pin.as_ref())
                    .or_else(|| {
                        let cfg = resolved.as_ref().ok()?;
                        apply_declared_config_dir(
                            &mut host_environment,
                            cfg,
                            &config.tool,
                            target,
                            native,
                        )
                    });
            config.host_environment = host_environment;
        }

        let resolution = resolve_mcp_servers(
            McpAgent {
                key: discovery_key(config.sandbox_info.is_some(), &config.agent_key, native),
                adapter: native,
            },
            session_id,
            config.source_profile.clone(),
            McpPaths {
                cwd: config.cwd.clone(),
                config_path: config.config_path.clone(),
                sandboxed: config.sandbox_info.is_some(),
            },
            McpHostEnv {
                session_env: config.host_environment.clone(),
                native_config_override: claude_config_dir,
                configured_env: config.base_host_environment.clone(),
                launched: None,
            },
            McpSandboxScope {
                sandbox_info: config.sandbox_info.as_ref(),
                workspace_info: config.workspace_info.as_ref(),
                runtime,
            },
            "MCP re-resolution on respawn failed",
        );
        let (resolved_mcp, unanswered) =
            crate::acp::mcp_rewrite::noting_unanswered(resolution).await;
        let lease = config.launch_lease.clone();
        let admission = lease.as_ref().and_then(Lease::admission);
        let (resolved_mcp, require_load) = super::launch::record_mcp_launch(
            session_id,
            resolved_mcp,
            unanswered,
            admission,
            lease,
        )
        .await
        .map_err(|error| match error {
            SupervisorError::Acp(error) => error,
            SupervisorError::RegistryBusy => AcpError::RegistryBusy,
            error => AcpError::Spawn(error.to_string()),
        })?;
        config.require_load = require_load;
        let notices = resolved_mcp.notices();
        config.mcp_servers = resolved_mcp.servers;
        config.mcp_credentials = resolved_mcp.credentials;
        Ok(notices)
    }

    /// Route an archived, trashed or purged row through the stop path, so the cancellation retires
    /// the replacement and the runner it replaces.
    async fn refuse_if_dismissed(&self, config: &SpawnConfig) {
        let admitted = match config.launch_lease.as_ref().and_then(Lease::admission) {
            Some(admission) => admit_durable_launch(Some(&admission), &self.session_id).await,
            None => admit_stored_row(config.source_profile.as_deref(), &self.session_id).await,
        };
        let refusal = match admitted {
            Ok(()) => return,
            Err(SupervisorError::Blocked(blocked)) => blocked.code(),
            Err(SupervisorError::SessionGone(_)) => "session_gone",
            Err(error) => {
                warn!(
                    target: "acp.supervisor",
                    session = %self.session_id,
                    error = %error,
                    "durable admission check failed on respawn"
                );
                return;
            }
        };
        lock_recover(&self.lifecycle).begin_stop(&self.session_id, refusal, false);
    }

    /// Report a failed relaunch and retire whatever runner this epoch left.
    async fn fail_launch(
        &self,
        respawn_lease: &Lease,
        previous: Option<RunnerIdentity>,
        config: &SpawnConfig,
        e: AcpError,
    ) {
        let session_id = &self.session_id;
        // A switch reports the failure itself.
        let switching = respawn_lease.switch_awaits_start();
        let rate_limited = matches!(e, AcpError::RateLimited(_)) && !switching;
        let launched = respawn_lease.spawned_runner().or_else(|| {
            worker_registry::load(session_id)
                .ok()
                .flatten()
                .filter(|record| record.generation == respawn_lease.epoch())
                .map(|r| RunnerIdentity::from_record(&r))
        });
        if respawn_lease.spawned_runner().is_none() {
            if let Some(launched) = launched {
                respawn_lease.record_runner(launched);
            }
        }
        if !self.retain_retiring_handle(respawn_lease).await {
            return;
        }
        // One lock, after the await: a stop recorded while this waited for
        // `workers` must not be lost to a conversion that drops it.
        let (cancelled, converted) = {
            let mut table = lock_recover(&self.lifecycle);
            let cancelled = table.cancel_requested(respawn_lease);
            let convert = launched.is_some() || cancelled.is_some();
            (
                cancelled,
                convert && table.convert_to_stopping(respawn_lease),
            )
        };
        if cancelled.is_some() {
            info!(
                target: "acp.supervisor",
                session = %session_id,
                "respawn launch failed under a pending stop: {e}"
            );
        } else {
            warn!(
                target: "acp.supervisor",
                session = %session_id,
                "respawn failed: {e}"
            );
            let _workers = self.workers.lock().await;
            let lifecycle = lock_recover(&self.lifecycle);
            if lifecycle.current_lease(session_id).as_ref() == Some(respawn_lease) {
                if super::launch::blames_adapter_binary(&e) {
                    lock_recover(&self.incompatible_binaries)
                        .insert(session_id.clone(), config.spec.command.clone());
                }
                if !switching && !publish_rejection(&e, |event| self.publish(event)) {
                    self.publish(Event::AgentStartupError {
                        message: format!("ACP agent respawn failed: {e}"),
                        cause: e.startup_cause(),
                        scheduled_wake: false,
                        native_subject: None,
                    });
                }
            }
        }
        if converted {
            // Under a pending stop the replaced runner is retired as well.
            respawn_lease.owe_stop_completion(None);
            if previous.is_some() && cancelled.is_some() {
                respawn_lease.owe_previous_retirement();
            }
            super::teardown::retire_registered_clients(&self.lifecycle, respawn_lease).await;
            let settlement =
                super::teardown::tear_down_lease(&*self.process_control, respawn_lease, false)
                    .await;
            self.settle_retirement(respawn_lease, settlement).await;
        }
        if rate_limited {
            self.rate_limit_wake.notify_one();
        }
        if switching {
            *lock_recover(&self.startup_error) = Some(e);
        }
    }

    /// A refusal can never retire a live predecessor or restore a dead one.
    async fn settle_refused_respawn(
        &self,
        original: &Lease,
        respawn: &Lease,
        previous: Option<RunnerIdentity>,
        predecessor_gone: bool,
    ) -> bool {
        let cancelled = {
            let mut workers = self.workers.lock().await;
            let mut lifecycle = lock_recover(&self.lifecycle);
            if lifecycle.current_lease(&self.session_id).as_ref() != Some(respawn) {
                return true;
            }
            let Some(handle) = workers
                .get_mut(&self.session_id)
                .filter(|handle| handle.lease == *respawn)
            else {
                return false;
            };
            if lifecycle.cancel_requested(respawn).is_some() {
                lifecycle.convert_to_stopping(respawn)
            } else {
                let restored = if predecessor_gone || respawn.has_retired_proxy_birth() {
                    let abandoned = lifecycle.abandon_unborn_respawn(respawn);
                    if abandoned {
                        workers.remove(&self.session_id);
                        if original.admission().is_some() {
                            lock_recover(&self.startup_requeues).insert(self.session_id.clone());
                        }
                    }
                    abandoned
                } else {
                    let rolled_back = lifecycle.rollback_unborn_respawn(respawn, original);
                    if rolled_back {
                        handle.lease = original.clone();
                    }
                    rolled_back
                };
                if restored {
                    self.notify.notify_waiters();
                }
                return restored;
            }
        };
        if cancelled {
            self.finish_cancelled(respawn, previous).await;
        }
        cancelled
    }

    /// Honor a stop that raced the respawn: retire the replacement and the runner it replaced.
    async fn finish_cancelled(&self, respawn_lease: &Lease, previous: Option<RunnerIdentity>) {
        if previous.is_some() {
            respawn_lease.owe_previous_retirement();
        }
        if !self.retain_retiring_handle(respawn_lease).await {
            return;
        }
        super::teardown::retire_registered_clients(&self.lifecycle, respawn_lease).await;
        let settlement =
            super::teardown::tear_down_lease(&*self.process_control, respawn_lease, false).await;
        self.settle_retirement(respawn_lease, settlement).await;
    }
}

/// What a probe learned about a sandbox container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContainerState {
    Gone,
    Present,
    /// A runtime error, or no answer by `CONTAINER_ANSWER_DEADLINE`; the slow probe is killed.
    Unknown,
}

impl ContainerState {
    /// An unanswering runtime is not asked again while the respawn re-resolves MCP servers.
    fn runtime_use(self) -> crate::acp::mcp_rewrite::RuntimeUse {
        match self {
            Self::Unknown => crate::acp::mcp_rewrite::RuntimeUse::Skip,
            Self::Gone | Self::Present => crate::acp::mcp_rewrite::RuntimeUse::Ask,
        }
    }
}

/// A respawn can't reach a removed container; only an explicit start rebuilds it.
pub(super) fn container_gone_error() -> Event {
    Event::AgentStartupError {
        message:
            "This Session's sandbox container is gone. Recreate it or start a new Session and container."
                .into(),
        cause: Some(StartupCause::ContainerMissing),
        scheduled_wake: false,
        native_subject: None,
    }
}

const CONTAINER_REMOVAL_POLL: Duration = Duration::from_millis(50);
const CONTAINER_ANSWER_DEADLINE: Duration = Duration::from_secs(3);

async fn ask_container_remains(
    name: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Option<bool> {
    let (name, cancel) = (name.to_string(), cancel.clone());
    tokio::task::spawn_blocking(move || {
        crate::containers::get_container_runtime()
            .does_container_remain_until_cancelled(&name, &cancel)
    })
    .await
    .ok()?
    .ok()
}

/// Asks once whether the container exists and is not being removed, for up to `RESPAWN_BACKOFF`.
/// `None` when the runtime fails or does not answer; the probe is killed at the deadline.
pub async fn container_remains(name: &str) -> Option<bool> {
    let cancel = tokio_util::sync::CancellationToken::new();
    let _kill = cancel.clone().drop_guard();
    tokio::time::timeout(RESPAWN_BACKOFF, ask_container_remains(name, &cancel))
        .await
        .ok()?
}

/// Asks again while the container exists: `docker rm -f` ends the agent first, and the runtime
/// still calls the container running for a moment after that. Docker can also hold its answer
/// during the removal, so a question already asked may outlast `RESPAWN_BACKOFF`.
pub(super) async fn probe_sandbox_container(name: String) -> ContainerState {
    let cancel = tokio_util::sync::CancellationToken::new();
    // Also kills the probe when its caller is dropped.
    let _kill = cancel.clone().drop_guard();
    let began = tokio::time::Instant::now();
    loop {
        let answer = tokio::time::timeout_at(
            began + CONTAINER_ANSWER_DEADLINE,
            ask_container_remains(&name, &cancel),
        )
        .await;
        match answer {
            Ok(Some(false)) => return ContainerState::Gone,
            Ok(Some(true)) if began.elapsed() >= RESPAWN_BACKOFF => return ContainerState::Present,
            Ok(Some(true)) => tokio::time::sleep(CONTAINER_REMOVAL_POLL).await,
            Ok(None) | Err(_) => return ContainerState::Unknown,
        }
    }
}

async fn try_restart_decision(
    workers: &Workers,
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    session_id: &str,
    lease: &Lease,
    escalated_exit: Option<EscalatedExit>,
) -> Result<RestartDecision, worker_registry::RegistryBusy> {
    let mut guard = workers.lock().await;
    let Some(handle) = guard.get_mut(session_id) else {
        debug!(
            target: "acp.supervisor",
            session = %session_id,
            "restart_decision: worker entry gone (shutdown / delete)"
        );
        return Ok(RestartDecision::Gone);
    };
    let lifecycle = lock_recover(lifecycle);
    if handle.lease != *lease || lifecycle.current_lease(session_id).as_ref() != Some(lease) {
        return Ok(RestartDecision::Gone);
    }
    let runner_managed = matches!(
        handle.kind,
        WorkerKind::Runner { .. } | WorkerKind::Attached
    );
    if runner_managed {
        let identity = lifecycle
            .running(session_id)
            .and_then(|(_, identity)| identity);
        let adopted_exit = match escalated_exit {
            Some(EscalatedExit::Attached(owner)) => {
                if identity != Some(owner) || !matches!(handle.kind, WorkerKind::Attached) {
                    return Ok(RestartDecision::Gone);
                }
                Some(owner)
            }
            _ => None,
        };
        let registry = match worker_registry::try_registry_lock(session_id) {
            Ok(Some(registry)) => registry,
            Ok(None) if adopted_exit.is_some() => return Err(worker_registry::RegistryBusy),
            _ => return Ok(RestartDecision::Fenced),
        };
        match super::launch::claimed_stop_for_lease(&registry, lease, identity) {
            Ok(Some(_)) => return Ok(RestartDecision::UserStopped),
            Err(_) => return Ok(RestartDecision::Fenced),
            Ok(None) => {}
        }
        match registry.record() {
            Ok(Some(record)) if adopted_exit.is_none_or(|owner| owner.owns_record(&record)) => {}
            Ok(None)
                if matches!(
                    (identity, escalated_exit, &handle.kind),
                    (Some(owner), Some(EscalatedExit::Child(exited)), WorkerKind::Runner { .. })
                        if owner == exited && lease.admission().is_some()
                ) || adopted_exit.is_some() =>
            {
                // Resume still revalidates the saved choice under native exclusion.
            }
            _ => return Ok(RestartDecision::Fenced),
        }
    }
    let now = Instant::now();
    let pre_count = handle.restart_history.len();
    handle
        .restart_history
        .retain(|t| *t >= now - RESTART_WINDOW);
    let pruned = pre_count - handle.restart_history.len();
    handle.restart_history.push(now);
    let count = handle.restart_history.len() as u32;
    debug!(
        target: "acp.supervisor",
        session = %session_id,
        respawns_in_window = count,
        max_in_window = MAX_RESPAWNS_IN_WINDOW,
        window_secs = RESTART_WINDOW.as_secs(),
        pruned_old_entries = pruned,
        "restart_decision: tallied recent crashes"
    );
    Ok(match &handle.kind {
        _ if count > MAX_RESPAWNS_IN_WINDOW => RestartDecision::BudgetBurned,
        WorkerKind::Runner { spawn_config } => RestartDecision::Respawn(spawn_config.clone()),
        // Attached: the previous daemon owned the runner and there is no spawn
        // config here, so hand the session to the reconciler rather than park
        // an adopted worker behind a banner nobody may be watching.
        WorkerKind::Attached => RestartDecision::LeaveToReconciler,
        // In-proc test fixture with no subprocess to respawn.
        #[cfg(any(test, debug_assertions))]
        WorkerKind::Stdio => RestartDecision::BudgetBurned,
    })
}

/// Fence only the runner belonging to the ended connection.
async fn kill_wedged_runner(
    control: &dyn ProcessControl,
    session_id: &str,
    identity: Option<RunnerIdentity>,
) {
    let Some(identity) = identity else {
        return;
    };
    control.terminate_group(identity);
    wait_for_exit(control, identity, Duration::from_secs(3)).await;
    if control.is_alive(identity) {
        control.kill_group(identity);
        wait_for_exit(control, identity, Duration::from_millis(200)).await;
    }
    if control.is_alive(identity) {
        return;
    }
    if worker_registry::load(session_id)
        .ok()
        .flatten()
        .is_some_and(|record| identity.owns_record(&record))
    {
        if let Ok(socket_path) = worker_registry::socket_path_for(session_id) {
            _ = std::fs::remove_file(socket_path);
        }
    }
    control.forget(identity);
}

fn proxy_sign_in_error(native_subject: Option<crate::acp::state::NativeEventSubject>) -> Event {
    Event::AgentStartupError {
        message: "Agent connection failed: Authentication required".into(),
        cause: Some(StartupCause::AuthRequired),
        scheduled_wake: false,
        native_subject,
    }
}

/// A respawn's view of a launch refusal.
fn acp_error(error: SupervisorError) -> AcpError {
    match error {
        SupervisorError::Acp(error) => error,
        error => AcpError::Spawn(error.to_string()),
    }
}

#[cfg(any(test, debug_assertions))]
impl<S: BroadcastSink> Supervisor<S> {
    pub fn test_drain_workers_available(&self) -> bool {
        self.workers.try_lock().is_ok()
    }
    pub fn test_drain_lifecycle_available(&self) -> bool {
        self.lifecycle.try_lock().is_ok()
    }
    pub async fn test_drain_restart_count(&self, id: &str) -> Option<usize> {
        self.workers
            .lock()
            .await
            .get(id)
            .map(|h| h.restart_history.len())
    }
    pub fn test_drain_activity_seq(&self, id: &str) -> Option<u64> {
        super::try_activity_seq(&self.next_seqs, id)
    }
    pub fn test_empty_drain(
        &self,
        id: String,
        lease: Lease,
        inbound: mpsc::Receiver<SdkEvent>,
    ) -> JoinHandle<()> {
        self.start_drain_task(id, lease, inbound, None)
    }
    pub async fn test_publication_superseded(
        &self,
        id: &str,
        lease: &Lease,
        data: AcpEventData,
    ) -> bool {
        let drain = Drain {
            session_id: id.into(),
            provider_fence: None,
            restored_candidate: None,
            restored_candidate_completed: false,
            unstored_invalidations: HashSet::new(),
            reset_published: false,
            startup_error: std::sync::Mutex::default(),
            identity_only: false,
            history_scope: lease.native_scope().unwrap(),
            projection: lease.retirement().establishment_projection(),
            sink: Arc::clone(&self.sink),
            workers: Arc::clone(&self.workers),
            next_seqs: Arc::clone(&self.next_seqs),
            incompatible_binaries: Arc::clone(&self.incompatible_binaries),
            lifecycle: Arc::clone(&self.lifecycle),
            process_control: Arc::clone(&self.process_control),
            launcher: Arc::clone(&self.launcher),
            adapter_installer: self.adapter_installer.clone(),
            notify: Arc::clone(&self.worker_notify),
            startup_requeues: Arc::clone(&self.startup_requeues),
            startup_failures: Arc::clone(&self.startup_failures),
            orphan_stops: Arc::clone(&self.orphan_stops),
            rate_limit_wake: Arc::clone(&self.rate_limit_wake),
            recovery: None,
            pending_context_resets: Arc::clone(&self.pending_context_resets),
            context_reset: None,
            respawned_in_place: Arc::clone(&self.respawned_in_place),
            receive_owner: None,
        };
        matches!(
            drain
                .publish_owned(&drain.publication_authority(), lease, data, None, None)
                .await
                .2,
            OwnedPublication::Superseded
        )
    }
}
#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::AcpWorkerState;
    use super::*;

    fn recovery_test_drain<S: BroadcastSink>(supervisor: &Supervisor<S>, id: &str) -> Drain<S> {
        Drain {
            session_id: id.into(),
            provider_fence: None,
            restored_candidate: None,
            restored_candidate_completed: false,
            unstored_invalidations: HashSet::new(),
            reset_published: false,
            startup_error: std::sync::Mutex::default(),
            identity_only: false,
            history_scope: None,
            projection: None,
            sink: Arc::clone(&supervisor.sink),
            workers: Arc::clone(&supervisor.workers),
            next_seqs: Arc::clone(&supervisor.next_seqs),
            incompatible_binaries: Arc::clone(&supervisor.incompatible_binaries),
            lifecycle: Arc::clone(&supervisor.lifecycle),
            process_control: Arc::clone(&supervisor.process_control),
            launcher: Arc::clone(&supervisor.launcher),
            adapter_installer: supervisor.adapter_installer.clone(),
            notify: Arc::clone(&supervisor.worker_notify),
            startup_requeues: Arc::clone(&supervisor.startup_requeues),
            startup_failures: Arc::clone(&supervisor.startup_failures),
            orphan_stops: Arc::clone(&supervisor.orphan_stops),
            rate_limit_wake: Arc::clone(&supervisor.rate_limit_wake),
            recovery: None,
            pending_context_resets: Arc::clone(&supervisor.pending_context_resets),
            context_reset: None,
            respawned_in_place: Arc::clone(&supervisor.respawned_in_place),
            receive_owner: None,
        }
    }

    const PROVIDER_DRAIN: &str = "provider-drain";
    const PROVIDER_SWITCH_ID: &str = "00000000-0000-4000-8000-000000000061";

    struct ProviderDrainFixture {
        supervisor: Supervisor<super::super::ChannelSink>,
        store: Arc<crate::acp::event_store::EventStore>,
        drain: Option<Drain<super::super::ChannelSink>>,
        lease: Lease,
        candidate: crate::acp::provider_switch::PromptCandidate,
        _database: tempfile::TempDir,
    }

    impl ProviderDrainFixture {
        async fn pump(&mut self, events: Vec<Event>) -> StreamEnd {
            let (tx, rx) = mpsc::channel(events.len().max(1));
            for event in events {
                tx.send(SdkEvent::Data(AcpEventData::from_history(event)))
                    .await
                    .unwrap();
            }
            drop(tx);
            let (drain, end) = self.drain.take().unwrap().pump(rx, &self.lease).await;
            self.drain = Some(drain);
            end
        }

        async fn run_to_the_end(&mut self, events: Vec<Event>) {
            let (tx, rx) = mpsc::channel(events.len().max(1));
            for event in events {
                tx.send(SdkEvent::Data(AcpEventData::from_history(event)))
                    .await
                    .unwrap();
            }
            drop(tx);
            let drain = self.drain.take().unwrap();
            drain.run_to_the_end(self.lease.clone(), rx).await;
        }

        async fn outcome(&self) -> ProviderSwitchOutcome {
            self.supervisor
                .provider_switch_outcome(PROVIDER_DRAIN, PROVIDER_SWITCH_ID)
                .await
                .unwrap()
                .unwrap()
        }
    }

    async fn provider_drain_fixture(restored: bool) -> ProviderDrainFixture {
        use crate::acp::provider_switch::{
            PromptCandidate, PromptValidationKind, PromptValidationOrigin, ProviderSwitchAdmission,
            ProviderSwitchAttachment,
        };
        let id = PROVIDER_DRAIN;
        let (sink, store, _frames, database) = channel_sink();
        let supervisor = Supervisor::new(sink).with_process_control(Arc::new(
            crate::acp::runner_lifecycle::test_support::FakeProcessControl::default(),
        ));
        let runner = RunnerIdentity {
            pid: 123,
            generation: 7,
            birth_fingerprint: Some(
                serde_json::from_value(serde_json::json!({
                    "boot": vec![1u8; 32], "process": vec![2u8; 32],
                }))
                .unwrap(),
            ),
        };
        let (client, _events) = AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = supervisor
            .test_install_handle(id, client, WorkerKind::Attached, Some(runner))
            .await;
        let fence = ProviderSwitchFence {
            switch_id: PROVIDER_SWITCH_ID.into(),
            session_id: id.into(),
            runner,
            attachment: ProviderSwitchAttachment {
                daemon_run_id: "00000000-0000-4000-8000-000000000062".into(),
                lease_epoch: lease.epoch(),
            },
            lifecycle_generation: 1,
        };
        for command in [
            ProviderSwitchCommand::Admit(ProviderSwitchAdmission {
                switch_id: PROVIDER_SWITCH_ID.into(),
                session_id: id.into(),
                source_profile: "default".into(),
                target_agent: "agent".into(),
                target_provider: "provider".into(),
                previous_native_session_id: Some("loaded".into()),
                authorized_session_lifecycle_generation: 1,
            }),
            ProviderSwitchCommand::Bind {
                fence: fence.clone(),
            },
        ] {
            supervisor
                .provider_switch_command(command)
                .await
                .unwrap()
                .unwrap();
        }
        let mut drain = recovery_test_drain(&supervisor, id);
        drain.provider_fence = Some(Arc::new(fence.clone()));
        let candidate = PromptCandidate {
            request_id: 77,
            origin: PromptValidationOrigin {
                seq: 2,
                kind: PromptValidationKind::User,
            },
            native_session_id: "loaded".into(),
            turn: crate::acp::state::TurnIdentity {
                generation: lease.epoch(),
                ordinal: 1,
            },
        };
        let mut fixture = ProviderDrainFixture {
            supervisor,
            store,
            drain: Some(drain),
            lease,
            candidate: candidate.clone(),
            _database: database,
        };
        fixture
            .pump(vec![Event::AcpSessionAssigned {
                acp_session_id: "loaded".into(),
                connection_ready: false,
                native_subject: None,
            }])
            .await;
        fixture
            .supervisor
            .provider_switch_command(ProviderSwitchCommand::Commit {
                fence: fence.clone(),
                cached_legacy_response: serde_json::json!({
                    "provider": "provider", "context_reset": false,
                }),
            })
            .await
            .unwrap()
            .unwrap();
        fixture.supervisor.publish_next(
            id,
            crate::acp::state::test_support::prompt("real user prompt"),
        );
        if restored {
            let request_id = candidate.request_id;
            fixture
                .supervisor
                .provider_switch_command(ProviderSwitchCommand::Candidate { fence, candidate })
                .await
                .unwrap()
                .unwrap();
            fixture.drain.as_mut().unwrap().restored_candidate = Some(request_id);
        }
        fixture
    }

    fn provider_response(candidate: &crate::acp::provider_switch::PromptCandidate) -> Event {
        Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
            prompt_response: Some(crate::acp::provider_switch::PromptResponseEvidence {
                request_id: candidate.request_id,
                native_session_id: candidate.native_session_id.clone(),
                original_turn_identity: candidate.turn,
                raw_stop_reason: "end_turn".into(),
                origin: candidate.origin,
            }),
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn private_provider_observations_validate_without_consuming_history_sequences() {
        let (_home, _tmp) = isolate_home();
        let mut fixture = provider_drain_fixture(false).await;
        let candidate = fixture.candidate.clone();
        fixture
            .pump(vec![
                Event::ProviderPromptStarted {
                    candidate: candidate.clone(),
                },
                Event::ProviderPromptCompleted {
                    request_id: candidate.request_id,
                },
                provider_response(&candidate),
            ])
            .await;
        let outcome = fixture.outcome().await;
        assert_eq!(
            outcome.state,
            crate::acp::provider_switch::ProviderSwitchOutcomeState::Validated
        );
        assert_eq!(outcome.validation.unwrap().evidence_seq, 3);
        assert_eq!(fixture.store.highest_seq(PROVIDER_DRAIN).unwrap(), 3);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_first_prompt_refusal_is_reported_without_a_history_event() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        let (_home, _tmp) = isolate_home();
        let mut fixture = provider_drain_fixture(true).await;
        let request_id = fixture.candidate.request_id;
        fixture
            .pump(vec![Event::ProviderPromptRefused { request_id }])
            .await;
        let outcome = fixture.outcome().await;
        assert_eq!(outcome.state, ProviderSwitchOutcomeState::Refused);
        assert_eq!(
            outcome.reason,
            Some(ProviderSwitchReason::ResumedSessionRefused)
        );
        assert_eq!(outcome.context_reset, None);
        assert_eq!(fixture.store.highest_seq(PROVIDER_DRAIN).unwrap(), 2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restored_provider_candidate_distinguishes_canonical_and_synthetic_terminals() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        let (_home, _tmp) = isolate_home();
        for canonical in [false, true] {
            let mut fixture = provider_drain_fixture(true).await;
            let mut events = Vec::new();
            if canonical {
                events.push(Event::ProviderPromptCompleted {
                    request_id: fixture.candidate.request_id,
                });
            }
            events.push(Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
                prompt_response: None,
            });
            fixture.pump(events).await;
            let outcome = fixture.outcome().await;
            assert_eq!(
                outcome.state,
                if canonical {
                    ProviderSwitchOutcomeState::Pending
                } else {
                    ProviderSwitchOutcomeState::Interrupted
                }
            );
            assert_eq!(
                outcome.reason,
                Some(if canonical {
                    ProviderSwitchReason::PromptNotValidated
                } else {
                    ProviderSwitchReason::EvidenceGap
                })
            );
            assert!(outcome.validation.is_none());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn private_invalidation_blocks_validation_even_when_its_write_fails() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        let (_home, _tmp) = isolate_home();
        for fail_write in [false, true] {
            let mut fixture = provider_drain_fixture(true).await;
            let candidate = fixture.candidate.clone();
            if fail_write {
                fixture.store.hold_writer().execute_batch(
                    "CREATE TRIGGER reject_invalidation BEFORE UPDATE ON acp_provider_switch_outcomes
                     BEGIN SELECT RAISE(ABORT, 'candidate invalidation unavailable'); END;",
                ).unwrap();
            }
            fixture
                .pump(vec![Event::ProviderPromptInvalidated {
                    request_id: candidate.request_id,
                }])
                .await;
            assert_eq!(
                fixture.outcome().await.reason,
                Some(if fail_write {
                    ProviderSwitchReason::AwaitingPrompt
                } else {
                    ProviderSwitchReason::PromptNotValidated
                })
            );
            assert_eq!(fixture.store.highest_seq(PROVIDER_DRAIN).unwrap(), 2);
            if fail_write {
                fixture
                    .store
                    .hold_writer()
                    .execute_batch("DROP TRIGGER reject_invalidation;")
                    .unwrap();
            }
            fixture
                .pump(vec![
                    Event::ProviderPromptCompleted {
                        request_id: candidate.request_id,
                    },
                    provider_response(&candidate),
                ])
                .await;
            let outcome = fixture.outcome().await;
            assert_eq!(outcome.state, ProviderSwitchOutcomeState::Pending);
            assert_eq!(
                outcome.reason,
                Some(ProviderSwitchReason::PromptNotValidated)
            );
            assert!(outcome.validation.is_none());
            assert_eq!(fixture.store.highest_seq(PROVIDER_DRAIN).unwrap(), 3);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_context_reset_wins_over_restored_candidate_evidence_gap() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        let (_home, _tmp) = isolate_home();
        let mut fixture = provider_drain_fixture(true).await;
        fixture
            .pump(vec![
                Event::SessionContextReset {
                    reason: "resumed_session_refused".into(),
                },
                Event::Stopped {
                    reason: "prompt_failed".into(),
                    initiator: None,
                    prompt_response: None,
                },
            ])
            .await;
        let outcome = fixture.outcome().await;
        assert_eq!(outcome.state, ProviderSwitchOutcomeState::Reset);
        assert_eq!(
            outcome.reason,
            Some(ProviderSwitchReason::ResumedSessionRefused)
        );
        assert_eq!(outcome.context_reset, Some(true));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provider_drain_eof_orders_interruption_after_reset_evidence() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        let (_home, _tmp) = isolate_home();
        for reset in [false, true] {
            let mut fixture = provider_drain_fixture(false).await;
            let events = reset.then(|| Event::SessionContextReset {
                reason: "resumed_session_refused".into(),
            });
            fixture.run_to_the_end(events.into_iter().collect()).await;
            let outcome = fixture.outcome().await;
            assert_eq!(
                outcome.state,
                if reset {
                    ProviderSwitchOutcomeState::Reset
                } else {
                    ProviderSwitchOutcomeState::Interrupted
                }
            );
            assert_eq!(
                outcome.reason,
                Some(if reset {
                    ProviderSwitchReason::ResumedSessionRefused
                } else {
                    ProviderSwitchReason::WorkerReplaced
                })
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provider_switch_shutdown_keeps_predecessor_pending_for_supersession() {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        let (_home, _tmp) = isolate_home();
        let mut fixture = provider_drain_fixture(false).await;
        fixture.lease.mark_switch_predecessor();
        fixture.run_to_the_end(Vec::new()).await;
        let outcome = fixture.outcome().await;
        assert_eq!(outcome.state, ProviderSwitchOutcomeState::Pending);
        assert_eq!(outcome.reason, Some(ProviderSwitchReason::AwaitingPrompt));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_replaced_drain_cannot_register_a_provider_candidate() {
        let (_home, _tmp) = isolate_home();
        let mut fixture = provider_drain_fixture(false).await;
        fixture.supervisor.test_remove_worker(PROVIDER_DRAIN).await;
        fixture.supervisor.test_install_stdio(PROVIDER_DRAIN).await;
        let candidate = fixture.candidate.clone();
        let end = fixture
            .pump(vec![Event::ProviderPromptStarted { candidate }])
            .await;
        assert!(end.superseded);
        let record = fixture
            .supervisor
            .provider_switch_record(PROVIDER_DRAIN, PROVIDER_SWITCH_ID)
            .await
            .unwrap()
            .unwrap();
        assert!(record.candidate_prompt.is_none());
        assert_eq!(fixture.store.highest_seq(PROVIDER_DRAIN).unwrap(), 2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unrecovered_control_loss_blames_only_a_verified_proxy() {
        let (_home, tmp) = isolate_home();
        for (id, proxied, restarting, sign_in_reported, proxy_exited) in [
            ("s-proxy-lost", true, false, false, true),
            ("s-plain-lost", false, false, false, false),
            ("s-proxy-restart", true, true, false, false),
            ("s-proxy-sign-in", true, false, true, false),
        ] {
            let sink = VecSink::new();
            let supervisor = Supervisor::new(sink.clone());
            let lease = supervisor.test_install_stdio(id).await;
            worker_registry::save(
                &worker_record(id, std::process::id(), tmp.path().join("attach.sock"))
                    .with_generation(lease.epoch()),
            )
            .unwrap();
            if restarting {
                worker_registry::mark_restart_pending(id, lease.epoch()).unwrap();
            }
            let client = Arc::clone(&supervisor.workers.lock().await[id].client);
            recovery_test_drain(&supervisor, id)
                .report_control_loss(
                    &lease,
                    client,
                    ControlLoss {
                        io_error: None,
                        turn_in_flight: false,
                        proxied,
                        sign_in_reported,
                    },
                )
                .await;
            let frames = sink.frames.lock().unwrap();
            let lost = frames.iter().any(|(_, _, event)| {
                matches!(
                    event,
                    Event::IntegrationLost {
                        reason: IntegrationLostReason::ProxyExited
                    }
                )
            });
            let cause = frames.iter().find_map(|(_, _, event)| match event {
                Event::AgentStartupError { cause, .. } => Some(cause.as_ref()),
                _ => None,
            });
            assert_eq!(
                (lost, cause),
                (
                    proxy_exited,
                    (!proxy_exited)
                        .then_some(sign_in_reported.then_some(&StartupCause::AuthRequired))
                ),
                "{id}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn parking_one_session_does_not_block_another_sessions_queued_event() {
        let _home = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let parking = sup.test_install_stdio("parking").await;
        let streaming = sup.test_install_stdio("streaming").await;
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        sup.test_run_on_writer(move || {
            _ = entered.send(());
            _ = released.recv();
        });
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();

        let streaming_drain = recovery_test_drain(&sup, "streaming");
        let (published, publication) = tokio::sync::oneshot::channel();
        let authority = streaming_drain.publication_authority();
        let job = super::super::WorkerPublication::new(move || {
            let mut data = AcpEventData::from_history(Event::startup_error("streaming diagnostic"));
            let result = authority.try_publish_owned(&streaming, &mut data, None, None);
            _ = published.send(matches!(result, Ok(OwnedPublication::Published { .. })));
        });
        assert!(sup.sink.publish_from_worker(job).await.is_none());
        let parking_drain = recovery_test_drain(&sup, "parking");
        let flushes = sup.test_flushes();
        let parked = tokio::spawn(async move { parking_drain.drop_handle(&parking).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while sup.test_flushes() == flushes {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("parking should reach a flush with the other session's event already queued");
        release.send(()).unwrap();

        assert!(
            publication.await.unwrap(),
            "the queued worker event must persist"
        );
        tokio::time::timeout(Duration::from_secs(5), parked)
            .await
            .unwrap()
            .unwrap();
        assert!(!sup.is_owned("parking").await);
        assert!(store
            .replay_from("streaming", 0)
            .unwrap()
            .iter()
            .any(|row| {
                matches!(
                    row.event.as_ref(),
                    Event::AgentStartupError { message, .. } if message == "streaming diagnostic"
                )
            }));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_unborn_respawn_requeues_a_dead_runners_retained_conversation() {
        let _home = isolate_home();
        let id = "refused-crash-reload";
        let owner = attested_test_identity(4242, 0);
        let sup = Supervisor::new(VecSink::new());
        save_attested_test_record(id, owner.pid, owner.generation);
        let config = runner_config(worker_registry::socket_path_for(id).unwrap());
        let original = sup.test_install_runner(id, config, Some(owner)).await;
        let mut row = crate::session::Instance::new(id, "/tmp");
        row.id = id.into();
        row.runtime = crate::session::View::Structured;
        row.acp_session_id = Some("retained-native".into());
        row.acp_establishment = Some(crate::acp::establishment::AcpEstablishment::Applied {
            attempt_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        });
        let storage = crate::session::Storage::open_reference(&row.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        sup.test_bind_native_scope(&original, &row);
        let (respawn, predecessor) = lock_recover(&sup.lifecycle)
            .begin_respawn(&original)
            .unwrap();
        sup.workers.lock().await.get_mut(id).unwrap().lease = respawn.clone();

        assert!(
            recovery_test_drain(&sup, id)
                .settle_refused_respawn(&original, &respawn, predecessor, true)
                .await
        );
        assert!(sup.running_lease(id).is_none());
        assert!(!sup.is_owned(id).await);
        assert_eq!(sup.take_startup_requeues(), [id]);
        let persisted = storage
            .load_instances_complete()
            .unwrap()
            .into_iter()
            .find(|instance| instance.id == id)
            .unwrap();
        assert_eq!(persisted.acp_session_id, row.acp_session_id);
        assert_eq!(persisted.acp_establishment, row.acp_establishment);
        assert!(worker_registry::load(id)
            .unwrap()
            .is_some_and(|record| owner.owns_record(&record)));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_unborn_respawn_leaves_the_exact_original_runner_stoppable() {
        for refusal in 0..4 {
            let _home = isolate_home();
            let id = "refused-unborn-respawn";
            let owner = attested_test_identity(4242, 0);
            let control =
                Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
            control.alive(owner.pid);
            let attempted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let launcher: Launcher = {
                let attempted = Arc::clone(&attempted);
                Arc::new(move |_, _| {
                    let attempted = Arc::clone(&attempted);
                    Box::pin(async move {
                        attempted.store(true, std::sync::atomic::Ordering::Release);
                        Err(match refusal {
                            0 => AcpError::RetainedRuntimeUnavailable(Box::new(
                                worker_registry::ControlAdmissionRefusal::unconfirmed(Some(owner)),
                            )),
                            1 => AcpError::RegistryBusy,
                            2 => AcpError::AttachInterrupted,
                            _ => AcpError::AttachTimedOut,
                        })
                    })
                })
            };
            let sup = Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(launcher);
            save_attested_test_record(id, owner.pid, owner.generation);
            let config = runner_config(worker_registry::socket_path_for(id).unwrap());
            let original = sup
                .test_install_runner(id, config.clone(), Some(owner))
                .await;
            let mut drain = recovery_test_drain(&sup, id);

            assert!(drain.respawn(&original, config, None, None).await.is_none());
            assert!(attempted.load(std::sync::atomic::Ordering::Acquire));
            assert!(
                control.signals().is_empty(),
                "refusal grants no teardown authority"
            );
            assert_eq!(
                lock_recover(&sup.lifecycle).running(id),
                Some((original.clone(), Some(owner)))
            );
            assert_eq!(sup.workers.lock().await[id].lease, original);
            assert!(worker_registry::load(id)
                .unwrap()
                .is_some_and(|record| owner.owns_record(&record)));
            let reserve = || {
                sup.reserve_spawn(
                    id,
                    super::super::ResumeKind::Spawn,
                    worker_registry::ResumeAuthority::Explicit,
                )
            };
            assert!(reserve().await.is_err(), "new spawn must wait for Stop");

            if refusal == 1 {
                let restart = sup.try_begin_restart_with_reason(id).await.unwrap();
                let target = sup.capture_retirement(id).unwrap();
                let stop = sup.begin_restart_stop_request(id, &restart).await;
                sup.shutdown_and_wait_for_restart(
                    id,
                    &target,
                    Duration::from_secs(5),
                    &restart,
                    stop.terminal(),
                    false,
                )
                .await
                .unwrap();
            } else {
                sup.shutdown_and_wait(id, Duration::from_secs(5))
                    .await
                    .unwrap();
            }
            assert!(control.signals().contains(&(owner.pid, "TERM")));
            assert!(!sup.is_owned(id).await);
            assert!(
                reserve().await.is_ok(),
                "the resolved Stop must permit a later explicit start"
            );
        }
    }

    /// A supervisor whose launcher succeeds, and the config of its runner worker.
    async fn respawn_fixture<S: BroadcastSink>(
        sink: Arc<S>,
        id: &str,
    ) -> (Supervisor<S>, SpawnConfig) {
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4343);
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, session_id: AcpSessionId| {
            Box::pin(async move {
                let lease = config.launch_lease.clone().expect("respawn lease");
                lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                assert!(lease.record_runner(attested_test_identity(4343, config.generation)));
                save_attested_test_record(&session_id.0, 4343, config.generation);
                let (client, _tx) = AcpClient::fake_for_test(session_id);
                Ok(client.with_runner_pid(4343))
            })
        });
        let sup = Supervisor::new(sink)
            .with_process_control(control)
            .with_launcher(launcher);
        let config = runner_config(worker_registry::socket_path_for(id).unwrap());
        (sup, config)
    }

    async fn install_respawn_lease<S: BroadcastSink>(
        sup: &Supervisor<S>,
        config: &SpawnConfig,
        id: &str,
    ) -> Lease {
        save_attested_test_record(id, 4343, 0);
        sup.test_install_runner(id, config.clone(), Some(attested_test_identity(4343, 0)))
            .await
    }

    fn stopped_count(store: &crate::acp::event_store::EventStore, id: &str) -> usize {
        store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
            .count()
    }

    /// A respawn after an unresponsive end hands the old lease's carried prompts
    /// to the replacement, and writes no `Stopped` of its own.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_unresponsive_end_carries_prompts_to_the_respawn() {
        let (_home, _tmp) = isolate_home();
        let id = "s-unresponsive-carried";
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let (sup, config) = respawn_fixture(sink, id).await;
        let lease = install_respawn_lease(&sup, &config, id).await;
        let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["queued"]);
        lease.set_carried_prompts(carried.clone());
        let (replacement, _inbound) = recovery_test_drain(&sup, id)
            .respawn(&lease, config, None, None)
            .await
            .expect("respawn installs a replacement");
        let moved = replacement.carried_prompts().expect("carrier moved");
        assert!(!moved.is_empty());
        assert_eq!(moved.take().len(), 1);
        assert!(carried.is_empty(), "same shared list");
        assert_eq!(stopped_count(&store, id), 0);
    }

    /// A Restart that cancels a respawn during its backoff takes the carried
    /// prompts synchronously; a plain Stop there leaves the restart nothing.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_restart_during_the_respawn_backoff_takes_the_carried_prompts() {
        let (_home, _tmp) = isolate_home();
        for restart_stop in [true, false] {
            let id = if restart_stop {
                "s-restart-backoff"
            } else {
                "s-stop-backoff"
            };
            let (sink, _store, _rx, _store_tmp) = channel_sink();
            let control =
                Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
            control.alive(4343);
            let (launcher, launches) = counting_failing_launcher();
            let sup = Arc::new(
                Supervisor::new(sink)
                    .with_process_control(control)
                    .with_launcher(launcher),
            );
            let config = runner_config(worker_registry::socket_path_for(id).unwrap());
            let lease = install_respawn_lease(&sup, &config, id).await;
            let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["queued"]);
            lease.set_carried_prompts(carried.clone());
            let respawn = {
                let sup = Arc::clone(&sup);
                let lease = lease.clone();
                tokio::spawn(async move {
                    recovery_test_drain(&sup, id)
                        .respawn(&lease, config, None, None)
                        .await
                        .is_none()
                })
            };
            // The respawn lease owns the shared carrier once it is Respawning.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !lock_recover(&sup.lifecycle)
                .current_lease(id)
                .is_some_and(|current| current != lease && current.carried_prompts().is_some())
            {
                assert!(std::time::Instant::now() < deadline, "respawn never began");
                tokio::task::yield_now().await;
            }
            let restart = sup.try_begin_restart_with_reason(id).await.unwrap();
            let _stop = if restart_stop {
                sup.begin_restart_stop_request(id, &restart).await
            } else {
                sup.begin_stop_request(id, "user_stopped", None, false)
                    .await
            };
            let expected: &[&str] = if restart_stop { &["queued"] } else { &[] };
            // The take is synchronous with the cancel, so it is visible at once.
            assert_eq!(!restart.carried().is_empty(), restart_stop);
            assert!(respawn.await.unwrap());
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(restart.carried().take_texts_for_test(), expected);
            if restart_stop {
                assert!(carried.is_empty());
            }
        }
    }

    /// A Restart that moves the carried prompts leaves their Stopped to the
    /// replacement or to the abandon: one in the store, never two.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_restart_cancelling_a_respawn_picks_the_stop_terminal_with_the_transfer() {
        let (_home, _tmp) = isolate_home();
        // (queued prompts, the worker drains them mid-restart, replacement
        // refused, Stopped events in the store)
        let cases: [(&str, &[&str], bool, bool, usize); 4] = [
            ("s-terminal-success", &["queued"], false, false, 0),
            ("s-terminal-refused", &["queued"], false, true, 1),
            ("s-terminal-empty", &[], false, false, 1),
            ("s-terminal-drained", &["queued"], true, false, 1),
        ];
        for (id, queued, drained, refused, stopped) in cases {
            let (sink, store, _rx, _store_tmp) = channel_sink();
            let control =
                Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
            control.alive(4343);
            let (launcher, _launches) = counting_failing_launcher();
            let sup = Arc::new(
                Supervisor::new(sink)
                    .with_process_control(control)
                    .with_launcher(launcher),
            );
            let config = runner_config(worker_registry::socket_path_for(id).unwrap());
            let lease = install_respawn_lease(&sup, &config, id).await;
            lease.set_carried_prompts(crate::acp::acp_client::CarriedPrompts::for_test(queued));
            let respawn = {
                let sup = Arc::clone(&sup);
                let lease = lease.clone();
                tokio::spawn(async move {
                    recovery_test_drain(&sup, id)
                        .respawn(&lease, config, None, None)
                        .await
                        .is_none()
                })
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !lock_recover(&sup.lifecycle)
                .current_lease(id)
                .is_some_and(|current| current != lease && current.carried_prompts().is_some())
            {
                assert!(std::time::Instant::now() < deadline, "respawn never began");
                tokio::task::yield_now().await;
            }
            let carried_after: &[&str] = if drained { &[] } else { queued };
            if drained {
                // The command loop pops the carrier without the lifecycle lock.
                let carrier = lease.carried_prompts().unwrap();
                *sup.carrier_snapshot_hook.lock().unwrap() = Some(Box::new(move || {
                    _ = carrier.begin_front();
                }));
            }
            let restart = sup.try_begin_restart_with_reason(id).await.unwrap();
            let target = sup.capture_retirement(id).unwrap();
            let stop = sup.begin_restart_stop_request(id, &restart).await;
            // The restart's teardown reuses the terminal the first call chose,
            // while the cancelled constructor may still be live.
            sup.shutdown_and_wait_for_restart(
                id,
                &target,
                Duration::from_secs(5),
                &restart,
                stop.terminal(),
                false,
            )
            .await
            .unwrap();
            assert!(respawn.await.unwrap());
            assert_eq!(
                restart.carried().texts_for_test(),
                carried_after,
                "{id}: carried to the restart"
            );
            assert_eq!(
                stopped_count(&store, id),
                if carried_after.is_empty() { 1 } else { 0 },
                "{id}: before the replacement"
            );
            if refused {
                sup.abandon_carried_prompts(id, restart.carried());
            }
            sup.retry_pending_teardowns().await;
            assert_eq!(stopped_count(&store, id), stopped, "{id}");
        }
    }

    /// Carried prompts that end for good with the `Stopped` write failing keep
    /// the debt past the lease: a replacement is refused until it lands, then
    /// exactly one `Stopped` precedes the replacement's first event.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_stopped_write_on_control_loss_survives_the_lease() {
        let (_home, _tmp) = isolate_home();
        let id = "s-loss-stopped-debt";
        let (inner, store, _rx, _store_tmp) = channel_sink();
        struct RejectStopped {
            inner: Arc<super::super::ChannelSink>,
            reject: std::sync::atomic::AtomicBool,
        }
        impl BroadcastSink for RejectStopped {
            fn publish(&self, id: &str, seq: u64, data: &AcpEventData) {
                self.inner.publish(id, seq, data);
            }
            fn publish_persisted(&self, id: &str, seq: u64, data: &AcpEventData) -> bool {
                if matches!(data.event.as_ref(), Event::Stopped { .. })
                    && self.reject.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return false;
                }
                self.inner.publish_persisted(id, seq, data)
            }
        }
        let sink = Arc::new(RejectStopped {
            inner,
            reject: std::sync::atomic::AtomicBool::new(true),
        });
        let sup = Supervisor::new(sink.clone());
        let (client, _client_tx) = crate::acp::acp_client::AcpClient::fake_for_test(
            crate::acp::state::AcpSessionId(id.into()),
        );
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let client = Arc::clone(&sup.workers.lock().await[id].client);
        lease.set_carried_prompts(crate::acp::acp_client::CarriedPrompts::for_test(&[
            "queued",
        ]));
        recovery_test_drain(&sup, id)
            .report_control_loss(
                &lease,
                client,
                ControlLoss {
                    io_error: None,
                    turn_in_flight: false,
                    proxied: false,
                    sign_in_reported: false,
                },
            )
            .await;
        let stopped = || {
            store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                .count()
        };
        assert_eq!(
            lock_recover(&sup.orphan_stops).get(id),
            Some(&OrphanStop::owed("user_stopped"))
        );
        assert_eq!(stopped(), 0);
        sup.test_remove_worker(id).await;
        let admit = || {
            sup.begin_resume(
                id,
                super::super::ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
        };
        // The write fails again at admission.
        sink.reject.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            admit().await,
            Err(SupervisorError::TeardownPending(_))
        ));
        assert_eq!(stopped(), 0);
        assert!(matches!(admit().await, Ok(Some(_))));
        sup.publish_next(id, crate::acp::state::test_support::prompt("first turn"));
        sup.retry_pending_teardowns().await;
        let kinds: Vec<_> = store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .map(|stored| match stored.event.as_ref() {
                Event::Stopped { .. } => "stopped",
                Event::AgentStartupError { .. } => "loss report",
                _ => "replacement",
            })
            .collect();
        assert_eq!(kinds, ["loss report", "stopped", "replacement"]);
        assert!(lock_recover(&sup.orphan_stops).is_empty());
    }

    /// A worker going away without respawn must not leave the sidebar active.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_terminal_drain_arm_detaches_the_workers_background_agents() {
        use crate::acp::state::{
            AcpState, AgentName, BackgroundAgentStatus, SubagentRecord, SubagentState,
        };

        let id = "s-drain-detach";
        let (_home, _tmp) = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        sup.publish_next(
            id,
            Event::BackgroundAgentLaunched {
                agent_id: "sub-1".into(),
                tool_call_id: "tc-1".into(),
                description: "do a thing".into(),
                prompt: "do a thing".into(),
                model: "claude".into(),
                output_file: "/tmp/nonexistent-4029.jsonl".into(),
                started_at: crate::time::Timestamp::now(),
                workflow: None,
            },
        );
        sup.publish_next(
            id,
            Event::SubagentUpdated {
                subagent: SubagentRecord {
                    session_id: "child".into(),
                    parent_session_id: "root".into(),
                    parent_tool_call_id: Some("msg-1".into()),
                    provenance: None,
                    title: None,
                    description: None,
                    state: SubagentState::Running,
                    stop_reason: None,
                    error: None,
                    cancel_capable: true,
                    model: None,
                    background: true,
                    runs: 0,
                },
                at: crate::time::Timestamp::now(),
            },
        );
        let (client, _client_tx) = AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel(16);
        let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
        drop(inbound_tx);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task should exit within 5s of inbound close")
            .unwrap();

        assert!(
            store.unresolved_background_agent_ids(id).is_empty(),
            "the dropped worker's sub-agent must be detached in the durable log"
        );
        let mut state = AcpState::new(AcpSessionId(id.into()), AgentName("claude".into()), None);
        for stored in store.replay_from(id, 0).unwrap() {
            state
                .apply_scoped_event(stored.seq, stored.event.as_ref(), &stored.metadata)
                .unwrap();
        }
        assert_eq!(
            state.background_agents[0].status,
            BackgroundAgentStatus::Detached
        );
        assert_eq!(
            state.subagents[0].stop_reason.as_deref(),
            Some("cancelled"),
            "the dropped worker's subagent closes as cancelled"
        );
        assert!(store.open_subagents(id).is_empty());
        assert!(
            !state.has_active_background_agent(),
            "the sidebar dot must not stay lit behind a stopped worker"
        );
    }

    /// The runner outlives a rate-limit park, and a later attach can resume its monitor.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_rate_limit_park_keeps_the_wait_of_an_armed_monitor() {
        let id = "s-park-monitor";
        let (_home, _tmp) = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let (owner, stopped) = current_constructor_event(
            id,
            Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
                prompt_response: None,
            },
        );
        let (client, _client_tx) = AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, Some(owner))
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel(16);
        let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
        for event in [
            Event::MonitorArmed {
                description: None,
                timeout_ms: None,
                tool_call_id: Some("call".into()),
            },
            Event::MonitorTaskStarted {
                tool_call_id: "call".into(),
                task_id: "monitor".into(),
                timeout_ms: None,
            },
            Event::BackgroundTaskStarted {
                task_id: "ordinary".into(),
                tool_call_id: None,
                description: None,
                workflow: None,
                started_at: Some(crate::time::Timestamp::now()),
            },
        ] {
            inbound_tx
                .send(SdkEvent::Data(AcpEventData::from_history(event)))
                .await
                .unwrap();
        }
        inbound_tx.send(SdkEvent::Data(stopped)).await.unwrap();
        drop(inbound_tx);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("the drain parks the session")
            .unwrap();

        assert!(!sup.workers.lock().await.contains_key(id));
        tokio::time::timeout(Duration::from_millis(50), sup.rate_limit_parked())
            .await
            .expect("the park wakes the rate-limit governor");
        assert_eq!(store.awaits_background_wake(id, 0), Some(true));
        let launches = store.unresolved_background_task_launches(id).unwrap();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].task_id, "monitor");
        assert!(launches[0].monitor.is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn drain_drops_the_handle_without_respawn_on_terminal_signals() {
        let (_home, _tmp) = isolate_home();
        let cases = [
            ("s-rl", true, false, None),
            ("s-startup", false, false, None),
            ("s-crash", false, true, None),
            ("s-auth", false, true, Some(StartupCause::AuthRequired)),
        ];
        for (id, rate_limited, established, cause) in cases {
            let terminal = if rate_limited {
                Event::Stopped {
                    reason: "rate_limited".into(),
                    initiator: None,
                    prompt_response: None,
                }
            } else {
                Event::AgentStartupError {
                    message: if cause.is_some() {
                        "Agent connection failed: Authentication required".into()
                    } else {
                        "Agent connection failed: native binary failed to launch".into()
                    },
                    cause,
                    scheduled_wake: false,
                    native_subject: None,
                }
            };
            let (owner, data) = current_constructor_event(id, terminal.clone());
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            let (client, _client_tx) = AcpClient::fake_for_test(AcpSessionId(id.into()));
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Stdio, Some(owner))
                .await;
            let (inbound_tx, inbound_rx) = mpsc::channel(16);
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            if established {
                let mut assignment = AcpEventData::from_history(Event::AcpSessionAssigned {
                    acp_session_id: "acp-1".into(),
                    connection_ready: true,
                    native_subject: None,
                });
                assignment.metadata.scope = data.metadata.scope;
                assignment.metadata.native_origin = data.metadata.native_origin;
                assignment.constructor_scope = data.constructor_scope.clone();
                inbound_tx.send(SdkEvent::Data(assignment)).await.unwrap();
            }
            inbound_tx.send(SdkEvent::Data(data)).await.unwrap();
            drop(inbound_tx);
            tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .expect("drain task should exit within 2s of inbound close")
                .unwrap();

            assert!(!sup.workers.lock().await.contains_key(id), "{id}");
            assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent, "{id}");
            let startup_failure = !rate_limited && !established;
            let expected_failures: Vec<String> = if startup_failure {
                vec![id.to_string()]
            } else {
                Vec::new()
            };
            assert_eq!(sup.take_startup_failures(), expected_failures, "{id}");
            let woke = tokio::time::timeout(Duration::from_millis(50), sup.rate_limit_parked())
                .await
                .is_ok();
            assert_eq!(woke, rate_limited, "{id}");
            let published = sink.frames.lock().unwrap();
            assert!(
                published
                    .iter()
                    .any(|(_, _, event)| match (&terminal, event) {
                        (Event::Stopped { reason, .. }, Event::Stopped { reason: actual, .. }) => {
                            reason == actual
                        }
                        (
                            Event::AgentStartupError { message, cause, .. },
                            Event::AgentStartupError {
                                message: actual,
                                cause: actual_cause,
                                ..
                            },
                        ) => message == actual && cause == actual_cause,
                        _ => false,
                    }),
                "{id}: terminal signal must reach the sink"
            );
            let assignments = published
                .iter()
                .filter(|(_, _, event)| matches!(event, Event::AcpSessionAssigned { .. }))
                .count();
            assert_eq!(assignments, usize::from(established), "{id}");
            let budget_notices = published
                .iter()
                .filter(|(_, _, event)| {
                    matches!(event, Event::SessionNotice { key: Some(key), .. } if key == "restart-budget")
                })
                .count();
            assert_eq!(budget_notices, usize::from(established), "{id}");
        }
    }

    /// The drain and any failed sweep leave one rate-limited stop owed.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_rate_limit_store_is_retried_until_it_lands() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RateLimitWrites {
            inner: Arc<super::super::ChannelSink>,
            reject_host: AtomicBool,
        }

        impl BroadcastSink for RateLimitWrites {
            fn publish(&self, id: &str, seq: u64, data: &AcpEventData) {
                self.inner.publish(id, seq, data);
            }

            fn publish_persisted(&self, id: &str, seq: u64, data: &AcpEventData) -> bool {
                if matches!(data.event.as_ref(), Event::Stopped { reason, .. } if reason == "rate_limited")
                    && self.reject_host.load(Ordering::SeqCst)
                {
                    return false;
                }
                self.inner.publish_persisted(id, seq, data)
            }

            fn publish_replay_from_worker(
                &self,
                id: &str,
                seq: u64,
                data: &AcpEventData,
                epoch: u64,
                subject: Option<crate::acp::state::NativeEventSubject>,
                replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
            ) -> (u64, bool) {
                if matches!(data.event.as_ref(), Event::Stopped { reason, .. } if reason == "rate_limited")
                {
                    return (seq, false);
                }
                self.inner
                    .publish_replay_from_worker(id, seq, data, epoch, subject, replay)
            }
        }

        let cases = [
            ("s-rl-retry", true, false),
            ("s-rl-lost", true, true),
            ("s-rl-bare-retry", false, false),
            ("s-rl-bare-lost", false, true),
        ];
        for (id, has_carrier, fail_retry_write) in cases {
            let (_home, _tmp) = isolate_home();
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let sink = Arc::new(RateLimitWrites {
                inner,
                reject_host: AtomicBool::new(fail_retry_write),
            });
            let sup = Supervisor::new(Arc::clone(&sink));
            sup.publish_next(id, crate::acp::state::test_support::prompt("a"));
            sup.publish_next(
                id,
                Event::RateLimit {
                    info: crate::acp::state::RateLimitInfo::undated(),
                },
            );
            let (owner, stopped) = current_constructor_event(
                id,
                Event::Stopped {
                    reason: "rate_limited".into(),
                    initiator: None,
                    prompt_response: None,
                },
            );
            let (client, _client_tx) = AcpClient::fake_for_test(AcpSessionId(id.into()));
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Stdio, Some(owner))
                .await;
            let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
            if has_carrier {
                lease.set_carried_prompts(carried.clone());
            }
            let (inbound_tx, inbound_rx) = mpsc::channel(16);
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            inbound_tx.send(SdkEvent::Data(stopped)).await.unwrap();
            drop(inbound_tx);
            tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .expect("drain task should exit within 2s of inbound close")
                .unwrap();

            let reasons = || -> Vec<String> {
                store
                    .replay_from(id, 0)
                    .unwrap()
                    .into_iter()
                    .filter_map(|stored| match stored.event.as_ref() {
                        Event::Stopped { reason, .. } => Some(reason.clone()),
                        _ => None,
                    })
                    .collect()
            };
            let assert_owed = || {
                assert_eq!(
                    lock_recover(&sup.orphan_stops).get(id),
                    Some(&OrphanStop::owed("rate_limited")),
                    "{id}"
                );
            };
            assert!(carried.is_empty() || !has_carrier, "{id}");
            assert_owed();
            assert!(reasons().is_empty(), "{id}");

            sup.retry_pending_teardowns().await;
            if fail_retry_write {
                assert!(reasons().is_empty(), "{id}");
                assert_owed();
                sink.reject_host.store(false, Ordering::SeqCst);
                sup.retry_pending_teardowns().await;
            }
            assert_eq!(reasons(), ["rate_limited"], "{id}");
            assert!(!lock_recover(&sup.orphan_stops).contains_key(id), "{id}");
            assert!(
                matches!(
                    store.rate_limit_park(id).unwrap(),
                    crate::acp::event_store::ControlKnowledge::Known(Some(_))
                ),
                "{id}"
            );
        }
    }

    async fn budget_publication_probe(supersede: bool) {
        #[derive(Debug)]
        enum Reached {
            Queued,
            Inline,
        }
        let (_home, _tmp) = isolate_home();
        let sink = VecSink::new();
        let supervisor = Arc::new(Supervisor::new(Arc::clone(&sink)));
        let id = "ordered-restart-budget";
        let original = supervisor.test_install_stdio(id).await;
        supervisor
            .workers
            .lock()
            .await
            .get_mut(id)
            .unwrap()
            .restart_history = vec![Instant::now(); MAX_RESPAWNS_IN_WINDOW as usize];
        let drain = Drain {
            session_id: id.into(),
            provider_fence: None,
            restored_candidate: None,
            restored_candidate_completed: false,
            unstored_invalidations: HashSet::new(),
            reset_published: false,
            startup_error: std::sync::Mutex::default(),
            identity_only: false,
            history_scope: None,
            projection: original.retirement().establishment_projection(),
            sink: Arc::clone(&supervisor.sink),
            workers: Arc::clone(&supervisor.workers),
            next_seqs: Arc::clone(&supervisor.next_seqs),
            incompatible_binaries: Arc::clone(&supervisor.incompatible_binaries),
            lifecycle: Arc::clone(&supervisor.lifecycle),
            process_control: Arc::clone(&supervisor.process_control),
            launcher: Arc::clone(&supervisor.launcher),
            adapter_installer: supervisor.adapter_installer.clone(),
            notify: Arc::clone(&supervisor.worker_notify),
            startup_requeues: Arc::clone(&supervisor.startup_requeues),
            startup_failures: Arc::clone(&supervisor.startup_failures),
            orphan_stops: Arc::clone(&supervisor.orphan_stops),
            rate_limit_wake: Arc::clone(&supervisor.rate_limit_wake),
            recovery: None,
            pending_context_resets: Arc::clone(&supervisor.pending_context_resets),
            context_reset: None,
            respawned_in_place: Arc::clone(&supervisor.respawned_in_place),
            receive_owner: None,
        };
        let mut frames = sink.completed.lock().unwrap().resubscribe();
        let (entered, entering) = tokio::sync::oneshot::channel();
        let (release_writer, writer_released) = std::sync::mpsc::channel();
        assert!(sink
            .durable
            .publish_from_worker(super::super::WorkerPublication::new(move || {
                _ = entered.send(());
                writer_released
                    .recv_timeout(Duration::from_secs(10))
                    .expect("release the actual ordered writer");
            }))
            .await
            .is_none());
        tokio::time::timeout(Duration::from_secs(10), entering)
            .await
            .unwrap()
            .unwrap();
        let (reached, position) = std::sync::mpsc::channel();
        let queued = reached.clone();
        *sink.worker_queued.lock().unwrap() = Some(Box::new(move || {
            queued.send(Reached::Queued).unwrap();
        }));
        let (release_budget, budget_released) = std::sync::mpsc::channel();
        let budget_released = std::sync::Mutex::new(budget_released);
        *sink.before_replay.lock().unwrap() = Some(Arc::new(move |event| {
            if matches!(event, Event::SessionNotice { key: Some(key), .. } if key == "restart-budget")
            {
                _ = reached.send(Reached::Inline);
                budget_released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .expect("release the original budget publication");
            }
        }));
        let approval = {
            let original = original.clone();
            tokio::spawn(async move { drain.approve_respawn(&original, None).await.1 })
        };
        let reached = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::task::spawn_blocking(move || position.recv_timeout(Duration::from_secs(10))),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let replacement = if supersede {
            supervisor.test_respawn_worker(id).await;
            Some(supervisor.running_lease(id).unwrap())
        } else {
            None
        };
        let host = sink.durable.queue_persisted(
            id,
            Arc::clone(&supervisor.next_seqs),
            AcpEventData::from_host(Event::SessionNotice {
                key: Some("host-after-budget".into()),
                severity: "info".into(),
                title: "later host publication".into(),
                description: None,
            }),
            None,
        );
        let mut delivered = Vec::new();
        match reached {
            Reached::Inline => {
                release_writer.send(()).unwrap();
                delivered.push(
                    tokio::time::timeout(Duration::from_secs(10), frames.recv())
                        .await
                        .unwrap()
                        .unwrap(),
                );
                release_budget.send(()).unwrap();
            }
            Reached::Queued => {
                release_budget.send(()).unwrap();
                release_writer.send(()).unwrap();
            }
        }
        assert!(tokio::time::timeout(Duration::from_secs(10), approval)
            .await
            .unwrap()
            .unwrap()
            .is_none());
        let host = tokio::task::spawn_blocking(move || host.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(host.1, "the real writer must persist the host publication");
        let flush_sink = Arc::clone(&sink);
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio::task::spawn_blocking(move || {
                flush_sink.durable.flush();
            }),
        )
        .await
        .unwrap()
        .unwrap();
        while let Ok(frame) = frames.try_recv() {
            delivered.push(frame);
        }
        let stored = sink
            .establishment_store()
            .unwrap()
            .replay_from(id, 0)
            .unwrap();
        let current = supervisor.running_lease(id);
        supervisor.test_remove_worker(id).await;
        let mut transcript = crate::acp::transcript::TranscriptModel::new();
        for frame in &delivered {
            transcript.apply_scoped_event(frame.seq, &frame.event, &frame.view_metadata());
        }
        let broadcast_seqs: Vec<_> = delivered.iter().map(|frame| frame.seq).collect();
        let durable_seqs: Vec<_> = stored.iter().map(|event| event.seq).collect();
        if let Some(replacement) = replacement {
            assert_eq!(current, Some(replacement));
            assert_eq!(
                broadcast_seqs,
                [1],
                "a superseded budget notice must allocate no sequence"
            );
            assert_eq!(durable_seqs, [1]);
            assert!(delivered.iter().all(|frame| !matches!(frame.event.as_ref(),
                Event::SessionNotice { key: Some(key), .. } if key == "restart-budget")));
        } else {
            assert!(
                current.is_none(),
                "the exhausted original must settle without respawning"
            );
            assert_eq!(
                broadcast_seqs,
                [1, 2],
                "live delivery must follow actual writer sequence order"
            );
            assert_eq!(broadcast_seqs, durable_seqs);
            assert_eq!(delivered[0].worker_generation, Some(original.epoch()));
            assert!(
                transcript
                    .rows()
                    .iter()
                    .any(|row| row.text.contains("The agent keeps stopping")),
                "the actual live transcript must retain the budget advisory"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn restart_budget_advisory_and_host_publications_share_writer_order() {
        budget_publication_probe(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn superseded_queued_restart_budget_advisory_allocates_no_sequence() {
        budget_publication_probe(true).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_durable_cli_stop_before_disconnect_prevents_automatic_respawn() {
        let (_home, _tmp) = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242);
        let sup = Supervisor::new(VecSink::new())
            .with_process_control(control.clone())
            .with_launcher(Arc::new(|_, _| {
                Box::pin(async { panic!("a stopped worker must not respawn") })
            }));
        let id = "cli-stop-disconnect";
        save_attested_test_record(id, 4242, 0);
        let record = worker_registry::load(id).unwrap().unwrap();
        let lease = sup
            .test_install_runner(
                id,
                runner_config(worker_registry::socket_path_for(id).unwrap()),
                Some(RunnerIdentity::from_record(&record)),
            )
            .await;
        lease.record_scope(record.scope.clone());
        let intent = worker_registry::request_stop(&record).unwrap();
        let (tx, rx) = mpsc::channel(4);
        let drain = sup.start_drain_task(id.into(), lease, rx, None);
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent);
        assert!(worker_registry::load(id).unwrap().is_none());
        assert_eq!(worker_registry::stop_intent(id).unwrap(), Some(intent));
        assert!(sup
            .begin_resume(
                id,
                crate::acp::runner_lifecycle::ResumeKind::Attach,
                worker_registry::ResumeAuthority::Automatic
            )
            .await
            .is_err());
        assert!(control.signals().contains(&(4242, "TERM")));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_ownership_without_a_cleanup_route_blocks_replacement_and_release() {
        for attached in [false, true] {
            let (_home, _tmp) = isolate_home();
            let control =
                Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
            control.alive(4242);
            let sup = Supervisor::new(VecSink::new())
                .with_process_control(control)
                .with_launcher(Arc::new(|_, _| {
                    Box::pin(async {
                        panic!("replacement launched before native ownership was settled")
                    })
                }));
            let id = "prime-unproven";
            save_record(id, 4242, 0);
            let mut record = worker_registry::load(id).unwrap().unwrap();
            record.agent_key = "prime-agent".into();
            worker_registry::save(&record).unwrap();
            let identity = Some(RunnerIdentity::unattested(4242, 0));
            let lease = if attached {
                let (client, _tx) =
                    crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
                sup.test_install_handle(id, client, WorkerKind::Attached, identity)
                    .await
            } else {
                let mut config = runner_config(worker_registry::socket_path_for(id).unwrap());
                config.agent_key = "prime-agent".into();
                sup.test_install_runner(id, config, identity).await
            };
            let (tx, rx) = mpsc::channel(4);
            let drain = sup.start_drain_task(id.into(), lease, rx, None);
            drop(tx);
            tokio::time::timeout(Duration::from_secs(10), drain)
                .await
                .unwrap()
                .unwrap();
            let retained = worker_registry::load(id).unwrap().unwrap();
            assert_eq!((retained.pid, retained.generation), (4242, 0));
            let mut lifecycle = lock_recover(&sup.lifecycle);
            assert!(matches!(
                lifecycle.admit(id, crate::acp::runner_lifecycle::ResumeKind::Spawn),
                Err(crate::acp::runner_lifecycle::AdmitError::TeardownPending)
            ));
            assert_eq!(lifecycle.occupied_slots(), 1);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_respawn_retains_unresolved_ownership_when_its_record_disappears() {
        let _home = isolate_home();
        let id = "native-respawn-missing-route";
        let socket = worker_registry::socket_path_for(id).unwrap();
        let mut record = worker_record(id, 4242, socket.clone());
        record.agent_key = "prime-agent".into();
        record.runner_identity = Some(attested_test_birth(4242, record.generation));
        record.scope = worker_registry::ScopeOwnership::Unscoped;
        worker_registry::save(&record).unwrap();
        let (launcher, launches) = counting_failing_launcher();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        let sup = Supervisor::new(VecSink::new())
            .with_process_control(control.clone())
            .with_launcher(launcher);
        let mut config = runner_config(socket);
        config.agent_key = "prime-agent".into();
        let identity = RunnerIdentity::from_record(&record);
        let lease = sup.test_install_runner(id, config, Some(identity)).await;
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Running);
        let (sender, inbound) = mpsc::channel(4);
        let (backoff, entered) = tokio::sync::oneshot::channel();
        *RESPAWN_BACKOFF_OBSERVED.lock().unwrap() = Some((id.into(), backoff));
        let drain = sup.start_drain_task(id.into(), lease, inbound, None);
        drop(sender);
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .expect("the qualified original reaches the actual respawn backoff")
            .unwrap();
        tokio::time::pause();
        // The route disappears after approval, before the post-backoff recheck.
        std::fs::remove_file(worker_registry::record_path(id).unwrap()).unwrap();
        tokio::time::advance(RESPAWN_BACKOFF).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("respawn drain must reach its terminal ownership decision")
            .unwrap();
        assert!(sup.is_owned(id).await);
        let retained = lock_recover(&sup.lifecycle).current_lease(id);
        let signals = control.signals();
        let releases = control.releases();
        let refused = sup
            .reserve_spawn(
                id,
                super::super::ResumeKind::Spawn,
                worker_registry::ResumeAuthority::Explicit,
            )
            .await;
        assert!(
            refused.is_err(),
            "unresolved ownership must refuse replacement"
        );
        assert_eq!(lock_recover(&sup.lifecycle).current_lease(id), retained);
        assert_eq!(control.signals(), signals);
        assert_eq!(control.releases(), releases);
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_decision_burns_the_budget_and_fences_missing_ownership() {
        let (_home, tmp) = isolate_home();
        let sup = Supervisor::new(VecSink::new());
        let socket = tmp.path().join("budget.sock");
        worker_registry::save(&worker_record("s-1", std::process::id(), socket.clone())).unwrap();
        let first_lease = sup
            .test_install_runner("s-1", runner_config(socket.clone()), None)
            .await;
        let stopped_lease = sup
            .test_install_runner("s-stop", runner_config(socket), None)
            .await;

        for i in 0..MAX_RESPAWNS_IN_WINDOW {
            assert!(
                matches!(
                    try_restart_decision(&sup.workers, &sup.lifecycle, "s-1", &first_lease, None)
                        .await,
                    Ok(RestartDecision::Respawn(_))
                ),
                "decision #{i} should be Respawn",
            );
        }
        assert!(matches!(
            try_restart_decision(&sup.workers, &sup.lifecycle, "s-1", &first_lease, None).await,
            Ok(RestartDecision::BudgetBurned)
        ));
        let decision =
            try_restart_decision(&sup.workers, &sup.lifecycle, "s-stop", &stopped_lease, None)
                .await;
        assert!(
            matches!(decision, Ok(RestartDecision::Fenced)),
            "missing ownership is not a user-stop receipt: {decision:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_during_respawn_retires_the_replacement() {
        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let gate = Gate::default();
        let sink = VecSink::new();
        let sup = Arc::new(
            Supervisor::new(sink.clone())
                .with_process_control(control.clone())
                .with_launcher(gated_launcher(&gate, 4343)),
        );
        let lifecycle = Arc::clone(&sup.lifecycle);
        control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));
        save_attested_test_record("s-resp", 4242, 0);
        let socket = worker_registry::socket_path_for("s-resp").unwrap();
        let lease = sup
            .test_install_runner(
                "s-resp",
                runner_config(socket),
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<crate::acp::event_sender::SdkEvent>(4);
        let drain = sup.start_drain_task("s-resp".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("the replacement freezes proof before its stop gate");
        assert_eq!(sup.worker_state("s-resp").await, AcpWorkerState::Resuming);
        sup.shutdown("s-resp").await.expect("cancel");
        gate.open.notify_one();

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        let signals = control.signals();
        assert!(
            signals.contains(&(4343, "TERM")) && signals.contains(&(4242, "TERM")),
            "both the replacement and the runner it replaced are retired: {signals:?}"
        );
        assert_eq!(
            control.releases(),
            [(
                "s-resp".to_string(),
                Some(crate::acp::runner_lifecycle::WorkerPhase::Stopping)
            )],
            "the scope is released once, before the settle admits a new start"
        );
        assert!(!sup.workers.lock().await.contains_key("s-resp"));
        assert_eq!(sup.worker_state("s-resp").await, AcpWorkerState::Absent);
        assert_eq!(
            stopped_reasons(&sink, "s-resp"),
            vec!["user_stopped".to_string()],
            "the stop reason the shutdown asked for is what the UI sees"
        );
        assert!(
            worker_registry::load("s-resp").unwrap().is_none(),
            "no record survives for either runner"
        );
        assert!(
            sup.take_respawned_in_place().is_empty(),
            "a retired replacement never reached the agent"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn permanent_delete_during_respawn_uses_the_replacement_client() {
        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let gate = Gate::default();
        let (launcher, deleted) = recording_gated_launcher(
            &gate,
            4343,
            "s-resp-delete",
            "native-replacement",
            Some(attested_test_birth(4343, 1)),
        );
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control)
                .with_launcher(launcher),
        );
        save_attested_test_record("s-resp-delete", 4242, 0);
        let socket = worker_registry::socket_path_for("s-resp-delete").unwrap();
        let lease = sup
            .test_install_runner(
                "s-resp-delete",
                runner_config(socket),
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<crate::acp::event_sender::SdkEvent>(4);
        let drain = sup.start_drain_task("s-resp-delete".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("replacement publishes its adapter session before the gate");
        assert_eq!(
            sup.worker_state("s-resp-delete").await,
            AcpWorkerState::Resuming
        );
        let record = worker_registry::load_strict("s-resp-delete")
            .unwrap()
            .expect("replacement registry record is published");
        assert_eq!(
            record.stored_acp_session_id.as_deref(),
            Some("native-replacement")
        );
        let respawning_lease = sup
            .capture_retirement("s-resp-delete")
            .unwrap()
            .lease
            .expect("respawn owns a cancellation lease");
        let cancellation = respawning_lease.cancellation().clone();
        let cancelled = tokio::spawn(async move { cancellation.cancelled().await });
        let deletion = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.shutdown_and_delete_and_wait("s-resp-delete", Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), cancelled)
            .await
            .expect("permanent delete cancels the respawn")
            .expect("cancellation observer does not panic");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !lock_recover(&sup.lifecycle).adapter_delete_pending(&respawning_lease) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "permanent delete did not register adapter deletion debt"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            !deleted.load(std::sync::atomic::Ordering::SeqCst),
            "replacement has not returned its client before the gate opens"
        );
        gate.open.notify_one();

        tokio::time::timeout(Duration::from_secs(5), deletion)
            .await
            .expect("permanent delete waits for respawn retirement")
            .expect("delete task does not panic")
            .expect("delete settles");
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task settles after deletion")
            .unwrap();
        assert!(
            deleted.load(std::sync::atomic::Ordering::SeqCst),
            "session/delete was sent through the replacement client"
        );
        assert!(worker_registry::load_strict("s-resp-delete")
            .unwrap()
            .is_none());
        assert_eq!(
            sup.worker_state("s-resp-delete").await,
            AcpWorkerState::Absent
        );
    }

    /// A stop arriving after a failed respawn began its own teardown gets
    /// `AlreadyStopping`; the teardown still releases the scope before the settle.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_during_a_failed_respawn_teardown_releases_the_scope() {
        use crate::acp::runner_lifecycle::WorkerPhase;

        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).immortal(4343);
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
            Box::pin(async move {
                let lease = config
                    .launch_lease
                    .as_ref()
                    .expect("supervisor retains its producer lease");
                lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                assert!(lease.record_runner(attested_test_identity(4343, config.generation)));
                save_attested_test_record(&id.0, 4343, config.generation);
                Err(AcpError::Spawn("dial deadline".into()))
            })
        });
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(launcher),
        );
        let lifecycle = Arc::clone(&sup.lifecycle);
        control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));
        save_attested_test_record("s-late-respawn", 4242, 0);
        let socket = worker_registry::socket_path_for("s-late-respawn").unwrap();
        let lease = sup
            .test_install_runner(
                "s-late-respawn",
                runner_config(socket),
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<crate::acp::event_sender::SdkEvent>(4);
        let drain = sup.start_drain_task("s-late-respawn".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        // External writer completion uses the real clock. The captured TERM and
        // immortal replacement keep teardown open until the explicit exit below.
        tokio::time::timeout(Duration::from_secs(5), control.terminated())
            .await
            .expect("the failed replacement enters captured TERM teardown");
        assert_eq!(control.signals(), [(4343, "TERM")]);
        assert_eq!(
            sup.worker_state("s-late-respawn").await,
            AcpWorkerState::Stopping
        );
        sup.shutdown("s-late-respawn")
            .await
            .expect("already stopping");
        assert!(control.releases().is_empty(), "{:?}", control.releases());
        assert!(
            control.is_alive(attested_test_identity(4242, 0)),
            "the late stop must still retire its captured predecessor"
        );
        control.exit(4343);

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        assert_eq!(control.signals(), [(4343, "TERM"), (4242, "TERM")]);
        assert_eq!(
            control.releases(),
            [("s-late-respawn".to_string(), Some(WorkerPhase::Stopping))]
        );
        assert_eq!(
            sup.worker_state("s-late-respawn").await,
            AcpWorkerState::Absent
        );
    }

    /// A crash respawn sets up the adapter it relaunches, as a first launch does.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_crash_respawn_sets_up_its_adapter_before_relaunching() {
        let _home = isolate_home();
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242);
        let steps: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let launcher: Launcher = {
            let steps = Arc::clone(&steps);
            Arc::new(move |_: SpawnConfig, _: AcpSessionId| {
                steps.lock().unwrap().push("launch".into());
                Box::pin(async { Err(AcpError::Spawn("dial deadline".into())) })
            })
        };
        let installer: super::super::AdapterInstaller = {
            let steps = Arc::clone(&steps);
            Arc::new(move |adapter: crate::acp::adapters::AdapterRef| {
                steps
                    .lock()
                    .unwrap()
                    .push(format!("install {}", adapter.binary()));
                Box::pin(async { Ok(()) })
            })
        };
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(launcher)
                .with_adapter_installer(installer),
        );
        save_attested_test_record("s-respawn-setup", 4242, 0);
        let mut config =
            runner_config(worker_registry::socket_path_for("s-respawn-setup").unwrap());
        config.spec.command = "pi-acp".into();
        let identity = Some(attested_test_identity(4242, 0));
        let lease = sup
            .test_install_runner("s-respawn-setup", config, identity)
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel(4);
        let drain = sup.start_drain_task("s-respawn-setup".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        assert_eq!(*steps.lock().unwrap(), ["install pi-acp", "launch"]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_held_reload_refuses_in_place_respawn_without_a_durable_load() {
        use crate::acp::establishment::AcpEstablishment;
        use crate::acp::mcp_rewrite::test_support::{RecordingRewriter, SlotGuard};
        use crate::acp::mcp_stamp::ReloadHold;
        use crate::acp::state::NativeEventContext;

        let id = "s-held";
        let _home = isolate_home();
        let _slot = SlotGuard::install(RecordingRewriter::returning(vec![]));
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        let source = attested_test_identity(4242, 0);
        control.alive(source.pid);
        let (launcher, launches) = counting_failing_launcher();
        let sup = Supervisor::new(VecSink::new())
            .with_process_control(control)
            .with_launcher(launcher);
        let mut row = crate::session::Instance::new(id, "/tmp");
        row.id = id.into();
        row.runtime = crate::session::View::Structured;
        row.acp_session_id = Some("native".into());
        let applied = AcpEstablishment::Applied {
            attempt_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        };
        let hold_key = applied.key();
        row.acp_establishment = Some(applied);
        let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let approved = McpStamp {
            fingerprint: crate::acp::mcp_stamp::Fingerprint {
                stdio: "approved".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        approved.save(id).unwrap();
        let hold = ReloadHold {
            source,
            context: NativeEventContext::capture(&row, &storage).unwrap(),
            applied: hold_key,
            native_sid: "native".into(),
        };
        McpStamp::hold_reload(id, &hold).unwrap();
        save_attested_test_record(id, source.pid, source.generation);
        let mut config = runner_config(worker_registry::socket_path_for(id).unwrap());
        config.source_profile = Some(row.source_profile);
        config.stored_acp_session_id = Some("native".into());
        let lease = sup.test_install_runner(id, config, Some(source)).await;
        let (inbound_tx, inbound_rx) = mpsc::channel(4);
        let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
        drop(inbound_tx);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();

        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(McpStamp::load(id), Some(approved));
        assert_eq!(McpStamp::held_reload(id), Some(hold));
    }

    /// A failed respawn with no stop retires only its replacement and keeps
    /// the scope: the session's glob also matches the retained previous runner.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_respawn_without_a_stop_keeps_the_scope() {
        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
            Box::pin(async move {
                let lease = config
                    .launch_lease
                    .as_ref()
                    .expect("supervisor retains its producer lease");
                lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                assert!(lease.record_runner(attested_test_identity(4343, config.generation)));
                save_attested_test_record(&id.0, 4343, config.generation);
                Err(AcpError::Spawn("dial deadline".into()))
            })
        });
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(launcher),
        );
        save_attested_test_record("s-respawn-kept", 4242, 0);
        let socket = worker_registry::socket_path_for("s-respawn-kept").unwrap();
        let lease = sup
            .test_install_runner(
                "s-respawn-kept",
                runner_config(socket),
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<crate::acp::event_sender::SdkEvent>(4);
        let drain = sup.start_drain_task("s-respawn-kept".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        assert_eq!(control.signals(), [(4343, "TERM")]);
        assert!(
            control.is_alive(attested_test_identity(4242, 0)),
            "the previous runner is retained"
        );
        assert!(control.releases().is_empty(), "{:?}", control.releases());
        assert_eq!(
            sup.worker_state("s-respawn-kept").await,
            AcpWorkerState::Absent
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_crash_respawn_parks_only_when_the_sandbox_container_is_gone() {
        use std::os::unix::fs::PermissionsExt;
        let (_home, tmp) = isolate_home();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker
        })
        .unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let root = tmp.path().display();
        // `alive` is the container for the gone/present modes; the others answer from `calls`.
        let script = r#"#!/bin/sh
case "$1 $2" in "container inspect")
mode="$(cat ROOT/mode)"
case "$mode" in
unreachable) echo 'Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?' >&2; exit 1 ;;
slow) echo $$ > ROOT/slow.pid; while :; do sleep 0.05; done ;;
stalling)
[ -e ROOT/stalled ] && while :; do sleep 0.05; done
: > ROOT/stalled; printf '[{"State":{"Status":"running","Running":true}}]\n'; exit 0 ;;
late) sleep 1; printf '[{"State":{"Status":"removing","Running":false}}]\n'; exit 0 ;;
stopping)
n=$(($(cat ROOT/calls) + 1)); echo $n > ROOT/calls
[ $n -eq 1 ] && cp ROOT/stop-body "$(cat ROOT/stop-path)"
echo "Error: No such container: $3" >&2; exit 1 ;;
meeting)
: > ROOT/probe.$$
i=0; while [ $(ls ROOT/probe.* | wc -l) -lt 2 ] && [ $i -lt 100 ]; do i=$((i + 1)); sleep 0.02; done
[ $i -lt 100 ] && : > ROOT/met.$$
echo "Error: No such container: $3" >&2; exit 1 ;;
vanishing|removing|dead|running|exited)
n=$(($(cat ROOT/calls) + 1)); echo $n > ROOT/calls
status=$mode
[ "$mode" = vanishing ] && { status=running; [ $n -gt 1 ] && status=missing; }
[ "$mode" = removing ] && { status=running; [ $n -gt 1 ] && status=removing; }
[ "$status" = missing ] && { echo "Error: No such container: $3" >&2; exit 1; }
running=false; [ "$status" = running ] && running=true
printf '[{"State":{"Status":"%s","Running":%s}}]\n' "$status" "$running"
exit 0 ;;
esac
[ -e ROOT/alive ] && exit 0
echo "Error: No such container: $3" >&2; exit 1 ;;
esac
exit 0
"#
        .replace("ROOT", &root.to_string());
        std::fs::write(bin.join("docker"), script).unwrap();
        std::fs::set_permissions(bin.join("docker"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let _path = crate::session::test_support::path_prepended(&bin);
        const ROW: ContainerGoneRow = ContainerGoneRow {
            name: "",
            runtime: "gone",
            record_deleted: false,
            stop_file: false,
            restart_marker: false,
            attached: false,
            sandboxed: true,
            before_assignment: false,
            reaper: false,
            reports_container_missing: false,
            launches: 0,
            stopped: None,
            left_to_reconciler: false,
            restart_pending: false,
            generation: 0,
            carried: false,
            alongside_reaper: false,
            late_worker_error: false,
            probes: None,
        };
        let rows = [
            ContainerGoneRow {
                name: "gone",
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "present",
                runtime: "present",
                launches: 1,
                ..ROW
            },
            ContainerGoneRow {
                name: "unreachable",
                runtime: "unreachable",
                launches: 1,
                ..ROW
            },
            ContainerGoneRow {
                name: "slow",
                runtime: "slow",
                launches: 1,
                ..ROW
            },
            ContainerGoneRow {
                name: "removing, answered after a second",
                runtime: "late",
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "gone, record deleted",
                record_deleted: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "attached, gone",
                attached: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "attached, gone, record deleted",
                attached: true,
                record_deleted: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "before assignment, gone, record deleted",
                before_assignment: true,
                record_deleted: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "before assignment, gone",
                before_assignment: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, gone",
                reaper: true,
                record_deleted: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, attached, gone",
                reaper: true,
                attached: true,
                record_deleted: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "stop file",
                stopped: Some(&["user_stopped"]),
                stop_file: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "restart marker without ownership record",
                stopped: Some(&[]),
                record_deleted: true,
                restart_marker: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "no sandbox",
                stopped: Some(&[]),
                record_deleted: true,
                sandboxed: false,
                ..ROW
            },
            ContainerGoneRow {
                name: "container exists, record deleted",
                stopped: Some(&[]),
                runtime: "present",
                record_deleted: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "runtime unreachable, record deleted",
                stopped: Some(&[]),
                runtime: "unreachable",
                record_deleted: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "before assignment, container exists",
                runtime: "present",
                before_assignment: true,
                left_to_reconciler: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "historical startup error, container exists",
                runtime: "present",
                before_assignment: true,
                launches: 1,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, stop file",
                stopped: Some(&["user_stopped"]),
                reaper: true,
                stop_file: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, restart marker",
                stopped: Some(&["restart_pending"]),
                reaper: true,
                stop_file: true,
                restart_marker: true,
                restart_pending: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, no sandbox",
                stopped: Some(&[]),
                reaper: true,
                record_deleted: true,
                sandboxed: false,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, container exists",
                stopped: Some(&[]),
                reaper: true,
                runtime: "present",
                record_deleted: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, runtime unreachable",
                stopped: Some(&[]),
                reaper: true,
                runtime: "unreachable",
                record_deleted: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "vanishing after one running answer",
                runtime: "vanishing",
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, vanishing after one running answer",
                runtime: "vanishing",
                reaper: true,
                record_deleted: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "removing for good",
                runtime: "removing",
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "dead",
                runtime: "dead",
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "running, record kept",
                runtime: "running",
                launches: 1,
                ..ROW
            },
            ContainerGoneRow {
                name: "exited, record deleted",
                runtime: "exited",
                stopped: Some(&[]),
                record_deleted: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "stop lands during the probe",
                runtime: "stopping",
                stopped: Some(&["user_stopped"]),
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, stop lands during the probe",
                runtime: "stopping",
                reaper: true,
                record_deleted: true,
                stopped: Some(&[]),
                ..ROW
            },
            ContainerGoneRow {
                name: "restart marker of generation 7",
                stopped: Some(&[]),
                record_deleted: true,
                restart_marker: true,
                generation: 7,
                ..ROW
            },
            ContainerGoneRow {
                name: "reaper, restart marker of generation 7",
                runtime: "dead",
                probes: Some(0),
                stopped: Some(&[]),
                reaper: true,
                record_deleted: true,
                restart_marker: true,
                restart_pending: true,
                generation: 7,
                ..ROW
            },
            ContainerGoneRow {
                name: "drain and reaper probe the same container together",
                runtime: "meeting",
                record_deleted: true,
                alongside_reaper: true,
                reports_container_missing: true,
                ..ROW
            },
            ContainerGoneRow {
                name: "a worker error arrives after the reaper reported the container",
                record_deleted: true,
                alongside_reaper: true,
                late_worker_error: true,
                reports_container_missing: true,
                stopped: Some(&[]),
                ..ROW
            },
            ContainerGoneRow {
                name: "gone, prompts carried by the lease",
                carried: true,
                reports_container_missing: true,
                ..ROW
            },
        ];
        let mut problems = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            problems.extend(run_container_gone_row(tmp.path(), index, row).await);
        }
        std::fs::write(tmp.path().join("mode"), "stalling").unwrap();
        let stalled = probe_sandbox_container("aoe-test-sandbox".into()).await;
        if stalled != ContainerState::Unknown {
            problems.push(format!(
                "runtime stalls after one answer: {stalled:?}, want Unknown"
            ));
        }
        assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    }

    struct ContainerGoneRow {
        name: &'static str,
        runtime: &'static str,
        record_deleted: bool,
        stop_file: bool,
        restart_marker: bool,
        attached: bool,
        sandboxed: bool,
        before_assignment: bool,
        reaper: bool,
        reports_container_missing: bool,
        launches: usize,
        stopped: Option<&'static [&'static str]>,
        left_to_reconciler: bool,
        restart_pending: bool,
        generation: u64,
        carried: bool,
        alongside_reaper: bool,
        late_worker_error: bool,
        probes: Option<usize>,
    }

    async fn run_container_gone_row(
        root: &std::path::Path,
        index: usize,
        row: &ContainerGoneRow,
    ) -> Vec<String> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let id = format!("s-container-{index}");
        std::fs::write(root.join("mode"), row.runtime).unwrap();
        std::fs::write(root.join("alive"), "").unwrap();
        std::fs::write(root.join("calls"), "0").unwrap();
        for probe in std::fs::read_dir(root).unwrap().flatten() {
            if probe.file_name().to_string_lossy().starts_with("probe.") {
                std::fs::remove_file(probe.path()).unwrap();
            }
        }
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let launches = Arc::new(AtomicUsize::new(0));
        let launched = Arc::new(tokio::sync::Notify::new());
        let launcher: Launcher = {
            let (launches, launched) = (Arc::clone(&launches), Arc::clone(&launched));
            Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
                let (launches, launched) = (Arc::clone(&launches), Arc::clone(&launched));
                Box::pin(async move {
                    let lease = config.launch_lease.as_ref().unwrap();
                    lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                    assert!(lease.record_runner(attested_test_identity(4343, config.generation)));
                    save_attested_test_record(&id.0, 4343, config.generation);
                    launches.fetch_add(1, Ordering::SeqCst);
                    launched.notify_one();
                    Err(AcpError::Spawn("dial deadline".into()))
                })
            })
        };
        let sink = VecSink::new();
        let sup = Arc::new(
            Supervisor::new(sink.clone())
                .with_process_control(control.clone())
                .with_launcher(launcher),
        );
        let (identity, startup_failure) = if row.left_to_reconciler {
            let (identity, data) = current_constructor_startup_error(&id);
            control.alive(identity.pid);
            (identity, Some(data))
        } else {
            save_attested_test_record(&id, 4242, row.generation);
            (attested_test_identity(4242, row.generation), None)
        };
        if row.stop_file {
            let record = worker_registry::load(&id).unwrap().unwrap();
            worker_registry::request_stop(&record).unwrap();
        }
        if row.runtime == "stopping" {
            let record = worker_registry::load(&id).unwrap().unwrap();
            worker_registry::request_stop(&record).unwrap();
            let stop_file = worker_registry::workers_dir()
                .unwrap()
                .join(format!("{id}.stop"));
            std::fs::write(root.join("stop-body"), std::fs::read(&stop_file).unwrap()).unwrap();
            std::fs::write(
                root.join("stop-path"),
                stop_file.to_string_lossy().as_bytes(),
            )
            .unwrap();
            std::fs::remove_file(&stop_file).unwrap();
        }
        let lease = if row.attached {
            sup.test_install_attached_in_container(&id, identity, "aoe-test-sandbox")
                .await
        } else {
            let mut config = runner_config(worker_registry::socket_path_for(&id).unwrap());
            config.sandbox_info = row.sandboxed.then(sandbox_info);
            sup.test_install_runner(&id, config, Some(identity)).await
        };
        let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["queued"]);
        if row.carried {
            lease.set_carried_prompts(carried.clone());
        }
        if row.restart_marker {
            worker_registry::mark_restart_pending(&id, row.generation).unwrap();
        }
        if row.record_deleted {
            worker_registry::delete(&id).unwrap();
            if row.reaper || row.alongside_reaper {
                control.exit(identity.pid);
            }
        }
        let mut problems = Vec::new();
        let mut note = |what: String| problems.push(format!("{}: {what}", row.name));

        let mut reaped = Vec::new();
        if row.reaper {
            if row.runtime != "present" {
                std::fs::remove_file(root.join("alive")).unwrap();
            }
            reaped = sup.reap_user_stopped().await;
        } else {
            let (inbound_tx, inbound_rx) = mpsc::channel::<SdkEvent>(4);
            let drain = sup.start_drain_task(id.clone(), lease, inbound_rx, None);
            if row.runtime != "present" {
                std::fs::remove_file(root.join("alive")).unwrap();
            }
            if row.before_assignment {
                let data = startup_failure.unwrap_or_else(|| {
                    AcpEventData::from_history(Event::startup_error(
                        "Agent connection failed: agent transport closed",
                    ))
                });
                inbound_tx.send(SdkEvent::Data(data)).await.unwrap();
            }
            let late_tx = row.late_worker_error.then(|| inbound_tx.clone());
            drop(inbound_tx);
            if row.alongside_reaper {
                reaped = sup.reap_user_stopped().await;
            }
            if let Some(late_tx) = late_tx {
                let data = AcpEventData::from_history(Event::startup_error(
                    "Agent connection failed: late",
                ));
                late_tx
                    .send(SdkEvent::Data(data))
                    .await
                    .expect("the drain still reads the worker's events");
            }
            if row.runtime == "slow" {
                tokio::time::timeout(Duration::from_secs(5), launched.notified())
                    .await
                    .expect("a slow probe must not hold back the respawn");
                // The cap kills the blocked inspect rather than leaving it to its own timeout.
                let pid: i32 = std::fs::read_to_string(root.join("slow.pid"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                // SAFETY: signal 0 only asks whether the probe's PID still exists.
                while unsafe { libc::kill(pid, 0) } == 0 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "the capped probe still runs"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            match tokio::time::timeout(Duration::from_secs(5), drain).await {
                Ok(joined) => joined.unwrap(),
                Err(_) => note("the drain task did not finish".into()),
            }
        }

        if launches.load(Ordering::SeqCst) != row.launches {
            note(format!(
                "launches: {}, want {}",
                launches.load(Ordering::SeqCst),
                row.launches
            ));
        }
        let startup_errors: Vec<(String, Option<StartupCause>)> = sink
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, event)| match event {
                Event::AgentStartupError { message, cause, .. } => {
                    Some((message.clone(), cause.clone()))
                }
                _ => None,
            })
            .collect();
        let missing: Vec<&str> = startup_errors
            .iter()
            .filter(|(_, cause)| matches!(cause, Some(StartupCause::ContainerMissing)))
            .map(|(message, _)| message.as_str())
            .collect();
        let expected: &[&str] = if row.reports_container_missing {
            &[
                "This Session's sandbox container is gone. Recreate it or start a new Session and container.",
            ]
        } else {
            &[]
        };
        if missing != expected {
            note(format!(
                "container_missing errors: {missing:?}, want {expected:?}"
            ));
        }
        if row.reports_container_missing
            && !matches!(
                startup_errors.last(),
                Some((_, Some(StartupCause::ContainerMissing)))
            )
        {
            note(format!(
                "the newest startup error is not container_missing: {:?}",
                startup_errors.last()
            ));
        }
        let stopped = stopped_reasons(&sink, &id);
        let ends_once =
            (row.reports_container_missing && !row.alongside_reaper).then_some(if row.reaper {
                &[][..]
            } else {
                &["user_stopped"][..]
            });
        if let Some(want) = row.stopped.or(ends_once) {
            if stopped != want {
                note(format!("stopped: {stopped:?}, want {want:?}"));
            }
        } else if row.alongside_reaper && !stopped.is_empty() && stopped != ["user_stopped"] {
            note(format!(
                "stopped: {stopped:?}, want no stop or one user_stopped"
            ));
        }
        if sup.take_startup_failures().contains(&id) != row.left_to_reconciler {
            note(format!(
                "left to the reconciler: {}, want {}",
                !row.left_to_reconciler, row.left_to_reconciler
            ));
        }
        if row.reaper || row.alongside_reaper {
            let want: Vec<String> = row
                .restart_pending
                .then(|| id.clone())
                .into_iter()
                .collect();
            if reaped != want {
                note(format!(
                    "restart-pending sessions: {reaped:?}, want {want:?}"
                ));
            }
        }
        if row.runtime == "meeting" {
            let met = std::fs::read_dir(root)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("met."))
                .count();
            if met != 2 {
                note(format!("{met} probes met, want 2"));
            }
        }
        if row.carried && !carried.is_empty() {
            note("the lease still carries prompts after the park".into());
        }
        if let Some(want) = row.probes {
            let probes: usize = std::fs::read_to_string(root.join("calls"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            if probes != want {
                note(format!("the runtime was asked {probes} times, want {want}"));
            }
        }
        let state = sup.worker_state(&id).await;
        if state != AcpWorkerState::Absent {
            note(format!("worker state: {state:?}, want Absent"));
        }
        problems
    }

    fn current_constructor_startup_error(id: &str) -> (RunnerIdentity, AcpEventData) {
        current_constructor_event(
            id,
            Event::startup_error("Agent connection failed: agent transport closed"),
        )
    }

    fn current_constructor_event(id: &str, event: Event) -> (RunnerIdentity, AcpEventData) {
        use crate::acp::establishment::{NativeCallbackOriginal, NativeConstructorObservation};

        let (storage, _) = seed_row(id);
        let (row, attempt) = storage
            .update(|rows, _| {
                let row = &mut rows[0];
                row.runtime = crate::session::View::Structured;
                row.status = crate::session::Status::Starting;
                row.acp_session_id = Some("stored-conversation".into());
                let attempt = row.arm_acp_establishment(&storage, None)?;
                let attempt = row.bind_acp_producer(&storage, &attempt, uuid::Uuid::new_v4())?;
                Ok((row.clone(), attempt))
            })
            .unwrap();
        let pid = std::process::id();
        let mut record = worker_record(id, pid, worker_registry::socket_path_for(id).unwrap())
            .with_generation(row.lifecycle_generation);
        record.source_profile = Some(attempt.profile.clone());
        record.runner_identity = crate::process::process_birth_identity(pid).unwrap();
        record.scope = worker_registry::ScopeOwnership::Unscoped;
        worker_registry::save(&record).unwrap();
        let owner = RunnerIdentity::from_record(&record);
        let context = attempt.context;
        let fence = attempt.effect_fence().unwrap();
        let constructor = NativeConstructorObservation::capture(
            Arc::new(NativeCallbackOriginal {
                attempt: Arc::new(attempt),
                owner,
                store: None,
                postimage: std::sync::OnceLock::new(),
                notification_scope: std::sync::Mutex::new(None),
            }),
            context,
            fence,
        )
        .unwrap();
        let mut data = AcpEventData::from_history(event);
        data.metadata.scope = EventScope::SessionCurrent;
        data.metadata.native_origin = Some(constructor.origin());
        data.constructor_scope = Some(constructor);
        (owner, data)
    }

    fn seed_row(id: &str) -> (crate::session::Storage, String) {
        let mut inst = crate::session::Instance::new(id, "/tmp");
        inst.id = id.into();
        let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
        let profile = inst.source_profile.clone();
        storage
            .update(|rows, _| {
                *rows = vec![inst];
                Ok(())
            })
            .unwrap();
        (storage, profile)
    }

    /// A crash respawn after an archive or a purge launches no replacement.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_for_a_dismissed_row_launches_nothing() {
        type Dismiss = fn(&mut Vec<crate::session::Instance>);
        let cases: [(&str, &str, Dismiss); 2] = [
            ("s-archived", "session_archived", |rows| rows[0].archive()),
            ("s-purged", "session_gone", |rows| rows.clear()),
        ];
        for (id, reason, dismiss) in cases {
            let _home = isolate_home();
            let control =
                Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
            control.alive(4242);
            let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let launcher: Launcher = {
                let launches = Arc::clone(&launches);
                Arc::new(move |_: SpawnConfig, _: AcpSessionId| {
                    launches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async { Err(AcpError::Spawn("must not launch".into())) })
                })
            };
            let sink = VecSink::new();
            let sup = Arc::new(
                Supervisor::new(sink.clone())
                    .with_process_control(control.clone())
                    .with_launcher(launcher),
            );
            let (storage, profile) = seed_row(id);
            storage
                .update(|rows, _| {
                    dismiss(rows);
                    Ok(())
                })
                .unwrap();
            save_attested_test_record(id, 4242, 0);
            let socket = worker_registry::socket_path_for(id).unwrap();
            let mut config = runner_config(socket);
            config.source_profile = Some(profile);
            let lease = sup
                .test_install_runner(id, config, Some(attested_test_identity(4242, 0)))
                .await;
            let (inbound_tx, inbound_rx) = mpsc::channel::<crate::acp::event_sender::SdkEvent>(4);
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            drop(inbound_tx);

            tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .expect("drain task must finish")
                .unwrap();
            assert_eq!(
                launches.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{id}"
            );
            assert_eq!(stopped_reasons(&sink, id), [reason.to_string()], "{id}");
            assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent, "{id}");
        }
    }

    /// A trash that lands during the respawn handshake retires the replacement uninstalled.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_trashed_during_the_handshake_retires_the_replacement() {
        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let gate = Gate::default();
        let sink = VecSink::new();
        let sup = Arc::new(
            Supervisor::new(sink.clone())
                .with_process_control(control.clone())
                .with_launcher(gated_launcher(&gate, 4343)),
        );
        let (storage, profile) = seed_row("s-trashed");
        save_attested_test_record("s-trashed", 4242, 0);
        let socket = worker_registry::socket_path_for("s-trashed").unwrap();
        let mut config = runner_config(socket);
        config.source_profile = Some(profile);
        let lease = sup
            .test_install_runner("s-trashed", config, Some(attested_test_identity(4242, 0)))
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<crate::acp::event_sender::SdkEvent>(4);
        let drain = sup.start_drain_task("s-trashed".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        gate.entered.notified().await;
        storage
            .update(|rows, _| {
                rows[0].trash();
                Ok(())
            })
            .unwrap();
        gate.open.notify_one();
        control.terminated().await;
        control.exit(4343);

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        assert!(control.signals().iter().any(|(pid, _)| *pid == 4343));
        assert_eq!(
            stopped_reasons(&sink, "s-trashed"),
            ["session_trashed".to_string()]
        );
        assert_eq!(sup.worker_state("s-trashed").await, AcpWorkerState::Absent);
        assert!(storage.load().unwrap()[0].ensure_startable().is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_drops_a_withdrawn_hook_route_and_realigns_native_mcp() {
        use agent_client_protocol::v1::schema::McpServer;

        let (_home, temp) = isolate_home();
        let hook_store = temp.path().join("hook-store");
        std::fs::create_dir_all(&hook_store).unwrap();
        std::fs::write(
            hook_store.join(".claude.json"),
            r#"{ "mcpServers": { "stale": { "command": "stale" } } }"#,
        )
        .unwrap();
        std::fs::write(
            temp.path().join(".claude.json"),
            r#"{ "mcpServers": { "home": { "command": "home" } } }"#,
        )
        .unwrap();
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        let hook_flag = temp.path().join("provide-route");
        std::fs::write(
            app_dir.join("config.toml"),
            format!(
                "[host_hooks]\nbefore_session = \"if [ -e {flag} ]; then printf 'CLAUDE_CONFIG_DIR={store}\\n'; fi\"\n",
                flag = hook_flag.display(),
                store = hook_store.display(),
            ),
        )
        .unwrap();

        let mut config = runner_config(worker_registry::socket_path_for("s-withdraw").unwrap());
        config.base_host_environment = vec![("HOME".into(), temp.path().display().to_string())];
        config.host_environment = vec![
            ("HOME".into(), temp.path().display().to_string()),
            ("CLAUDE_CONFIG_DIR".into(), hook_store.display().to_string()),
        ];
        config.claude_store_pin = Some(crate::session::capture::ClaudeStorePin {
            store: temp.path().join(".claude"),
            exported_default_store: Some(false),
        });

        Drain::<VecSink>::refresh_launch_env("s-withdraw", &mut config, Default::default())
            .await
            .unwrap();
        assert!(!config
            .host_environment
            .iter()
            .any(|(key, _)| key == "CLAUDE_CONFIG_DIR"));
        let names: Vec<_> = config
            .mcp_servers
            .iter()
            .map(|server| match server {
                McpServer::Stdio(server) => server.name.as_str(),
                McpServer::Http(server) => server.name.as_str(),
                McpServer::Sse(server) => server.name.as_str(),
                _ => "unknown",
            })
            .collect();
        assert_eq!(names, ["home"]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_reinjects_plugin_served_servers() {
        use crate::acp::mcp_rewrite::test_support::SlotGuard;
        use crate::plugin::mcp_serve::test_support::{names, ServingRewriter};
        use crate::session::mcp::daemon_endpoint::{test_support::EndpointGuard, DaemonEndpoint};
        use crate::session::mcp::session_credential::McpSessionSecret;
        use agent_client_protocol::v1::schema::McpServer;

        let (_home, temp) = isolate_home();
        let _env = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let rewriter = ServingRewriter::new(vec![("acme.a", names(&["docs"]))], false);
        let _slot = SlotGuard::install(rewriter.clone());
        let secret = std::sync::Arc::new(
            McpSessionSecret::load_or_generate(&temp.path().join("mcp_session_secret")).unwrap(),
        );
        let _endpoint = EndpointGuard::install(DaemonEndpoint {
            host_url: Some("http://127.0.0.1:4321".into()),
            sandbox_url: None,
            sandbox_socket: None,
            mcp: false,
            plugin_endpoints: true,
            oauth_local_only: false,
            secret: secret.clone(),
        });

        let mut config = runner_config(worker_registry::socket_path_for("s-plugin").unwrap());
        config.cwd = temp.path().to_path_buf();
        Drain::<VecSink>::refresh_launch_env("s-plugin", &mut config, Default::default())
            .await
            .unwrap();

        let [McpServer::Http(server)] = config.mcp_servers.as_slice() else {
            panic!("one plugin entry expected: {:?}", config.mcp_servers);
        };
        assert_eq!(server.name, "acme_a__docs");
        assert_eq!(server.url, "http://127.0.0.1:4321/mcp/plugins/acme.a/docs");
        let credential = secret.plugin_server_credential_for("acme.a", "docs", "s-plugin");
        let var = crate::plugin::mcp_serve::credential_var_name(&credential);
        let bearer = format!("Bearer ${{{var}}}");
        assert!(
            server
                .headers
                .iter()
                .any(|h| h.name == "Authorization" && h.value == bearer),
            "{:?}",
            server.headers
        );
        let want = vec![(var, credential)];
        assert_eq!(
            config.mcp_credentials,
            want.into(),
            "the respawn recomputes the pair from the derivation"
        );
        assert_eq!(
            rewriter.requests.lock().unwrap()[0]["servers"][0]["plugin"],
            "acme.a"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_reapplies_selected_claude_store_before_native_mcp_discovery() {
        use agent_client_protocol::v1::schema::McpServer;

        let (_home, temp) = isolate_home();
        let declared = temp.path().join("declared");
        let selected = temp.path().join("selected");
        std::fs::create_dir_all(&declared).unwrap();
        std::fs::create_dir_all(&selected).unwrap();
        std::fs::write(
            declared.join(".claude.json"),
            r#"{ "mcpServers": { "declared": { "command": "declared" } } }"#,
        )
        .unwrap();
        std::fs::write(
            selected.join(".claude.json"),
            r#"{ "mcpServers": { "selected": { "command": "selected" } } }"#,
        )
        .unwrap();
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("config.toml"),
            format!(
                "[host_hooks]\nbefore_session = \"printf 'CLAUDE_CONFIG_DIR={}\\nHOOK_VALUE=kept\\n'\"\n\
                 [session.agent_config_dir]\nclaude = \"{}\"\n",
                temp.path().join("hook").display(),
                declared.display()
            ),
        )
        .unwrap();

        let socket = worker_registry::socket_path_for("s-store").unwrap();
        let mut config = runner_config(socket);
        config.claude_store_pin = Some(crate::session::capture::ClaudeStorePin {
            store: selected.clone(),
            exported_default_store: None,
        });
        config.host_environment = vec![("CLAUDE_CONFIG_DIR".into(), "stale".into())];
        config.base_host_environment = vec![("HOME".into(), temp.path().display().to_string())];
        Drain::<VecSink>::refresh_launch_env("s-store", &mut config, Default::default())
            .await
            .unwrap();
        let launched = config;
        let names: Vec<_> = launched
            .mcp_servers
            .iter()
            .map(|server| match server {
                McpServer::Stdio(server) => server.name.as_str(),
                McpServer::Http(server) => server.name.as_str(),
                McpServer::Sse(server) => server.name.as_str(),
                _ => "unknown",
            })
            .collect();
        assert_eq!(names, ["selected"]);
        assert_eq!(
            launched
                .host_environment
                .iter()
                .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
                .map(|(_, value)| value.as_str()),
            selected.to_str()
        );
        assert!(launched
            .host_environment
            .contains(&("HOOK_VALUE".into(), "kept".into())));
    }
    #[derive(Clone, Copy, PartialEq)]
    enum ProxyRespawn {
        Plain,
        Cancelled,
        StuckRunner,
        /// The first failed launch installs zeta 2.0.0.
        Updated,
        /// The first adapter install installs zeta 2.0.0.
        UpdatedAtSetup,
        /// The second and third adapter installs install zeta 2.0.0 and 3.0.0.
        UpdatedTwiceAtSetup,
    }

    fn zeta_adapter(pin: &str) -> String {
        format!(
            "[agent_integrations.acp.adapter]\nupstream_package = \"@acme/zeta\"\n\
             upstream_pin = \"{pin}\"\npackage_dir = \"adapter\"\n"
        )
    }

    struct ProxyRespawnRun {
        replacement: bool,
        configs: Vec<SpawnConfig>,
        notices: Vec<String>,
    }

    /// Respawn a Runner worker holding a proxy under `policy`; each launch pops its outcome,
    /// and a failed launch owns a runner (pid 4400 + launch number).
    async fn respawn_with_proxy(
        id: &str,
        policy: crate::acp::acp_client::ProxyFailurePolicy,
        outcomes: Vec<Result<(), AcpError>>,
        case: ProxyRespawn,
    ) -> ProxyRespawnRun {
        respawn_runner(id, outcomes, case, |config| {
            config.proxy = Some(crate::acp::acp_client::ProxySpec {
                plugin_id: "fake".into(),
                command: "/bin/proxy".into(),
                args: Vec::new(),
                failure_policy: policy,
                display_name: "Fake".into(),
                compat: Default::default(),
                adapter: Default::default(),
                bundled: None,
            });
        })
        .await
    }

    /// Respawn a Runner worker whose config `prepare` sets up, under an isolated home.
    async fn respawn_runner(
        id: &str,
        outcomes: Vec<Result<(), AcpError>>,
        case: ProxyRespawn,
        prepare: impl FnOnce(&mut SpawnConfig),
    ) -> ProxyRespawnRun {
        let (_home, _tmp) = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4343);
        if case == ProxyRespawn::StuckRunner {
            control.immortal(4401);
        }
        let seen: Arc<std::sync::Mutex<Vec<SpawnConfig>>> = Default::default();
        let outcomes = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            outcomes,
        )));
        let sink = VecSink::new();
        let base = Supervisor::new(sink.clone())
            .with_process_control(control.clone())
            .without_adapter_installs();
        let lifecycle = Arc::clone(&base.lifecycle);
        let mut sup =
            base.with_launcher(Arc::new({
                let (seen, control) = (seen.clone(), control.clone());
                move |config: SpawnConfig, session_id| {
                    let launch = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(config.clone());
                        seen.len() as u32
                    };
                    let outcome = outcomes.lock().unwrap().pop_front().expect("outcome");
                    let (control, lifecycle) = (control.clone(), Arc::clone(&lifecycle));
                    Box::pin(async move {
                        let lease = config.launch_lease.clone().expect("respawn lease");
                        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                        if let Err(err) = outcome {
                            let pid = 4400 + launch;
                            assert!(
                                lease.record_runner(attested_test_identity(pid, config.generation))
                            );
                            save_attested_test_record(&session_id.0, pid, config.generation);
                            control.alive(pid);
                            if case == ProxyRespawn::Updated && launch == 1 {
                                crate::session::test_support::install_zeta_acp_plugin(
                                    &zeta_adapter("2.0.0"),
                                );
                            }
                            if case == ProxyRespawn::Cancelled {
                                lock_recover(&lifecycle).begin_stop(
                                    &session_id.0,
                                    "user_stopped",
                                    false,
                                );
                            }
                            return Err(err);
                        }
                        assert!(
                            lease.record_runner(attested_test_identity(4343, config.generation))
                        );
                        save_attested_test_record(&session_id.0, 4343, config.generation);
                        let (client, tx) = AcpClient::fake_for_test(session_id);
                        Ok(client
                            .with_runner_pid(4343)
                            .with_test_owned_event_producer(tx))
                    })
                }
            }));
        // After `with_launcher`, which drops the installer.
        let updates = match case {
            ProxyRespawn::UpdatedAtSetup => vec![Some("2.0.0")],
            ProxyRespawn::UpdatedTwiceAtSetup => vec![None, Some("2.0.0"), Some("3.0.0")],
            _ => Vec::new(),
        };
        if !updates.is_empty() {
            let updates = std::sync::Mutex::new(std::collections::VecDeque::from(updates));
            sup = sup.with_adapter_installer(Arc::new(move |_| {
                if let Some(Some(pin)) = updates.lock().unwrap().pop_front() {
                    crate::session::test_support::install_zeta_acp_plugin(&zeta_adapter(pin));
                }
                Box::pin(async { Ok(()) })
            }));
        }
        let mut config = runner_config(worker_registry::socket_path_for(id).unwrap());
        prepare(&mut config);
        save_attested_test_record(id, 4343, 0);
        let lease = sup
            .test_install_runner(id, config.clone(), Some(attested_test_identity(4343, 0)))
            .await;
        let mut driver = recovery_test_drain(&sup, id);
        let replacement = driver.respawn(&lease, config, None, None).await.is_some();
        let notices = sink
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, event)| match event {
                Event::SessionNotice { title, key, .. }
                    if key.as_deref() == Some(crate::acp::state::PROXY_DEGRADED_NOTICE_KEY) =>
                {
                    Some(title.clone())
                }
                _ => None,
            })
            .collect();
        let configs = seen.lock().unwrap().clone();
        ProxyRespawnRun {
            replacement,
            configs,
            notices,
        }
    }

    fn bad_proxy_hello() -> AcpError {
        let detail = crate::acp::state::StartupErrorDetail::InvalidProxyHello {
            reason: "no hello".into(),
        };
        AcpError::IncompatibleAgent(Box::new(crate::acp::acp_client::IncompatibleAgentError {
            message: detail.user_message(),
            detail,
        }))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_does_not_retry_when_policy_or_state_forbids_it() {
        use crate::acp::acp_client::ProxyFailurePolicy::{NeutralBoot, Refuse};
        for (id, policy, case) in [
            ("s-respawn-refuse", Refuse, ProxyRespawn::Plain),
            ("s-respawn-cancel", NeutralBoot, ProxyRespawn::Cancelled),
            ("s-respawn-stuck", NeutralBoot, ProxyRespawn::StuckRunner),
        ] {
            let run =
                respawn_with_proxy(id, policy, vec![Err(bad_proxy_hello()), Ok(())], case).await;
            assert!(!run.replacement, "{id}: the session is not replaced");
            assert_eq!(run.configs.len(), 1, "{id}: one launch only");
            assert!(run.notices.is_empty(), "{id}: no degraded notice");
        }
    }

    /// A respawn after a plugin update, of its env alone too, runs the definition in force
    /// now: the adapter with the env allowlist and defaults that version declares.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_runs_the_current_plugin_definition() {
        use crate::session::test_support::install_zeta_acp_plugin;
        let version = |[pin, region, key]: [&str; 3]| {
            format!(
                "[agent_integrations.acp.adapter]\nupstream_package = \"@acme/zeta\"\n\
                 upstream_pin = \"{pin}\"\npackage_dir = \"adapter\"\n\
                 [agent_integrations.acp.env]\nallowlist = [\"{key}\"]\n\
                 defaults = {{ ZZ_REGION = \"{region}\" }}\n"
            )
        };
        for update in [["2.0.0", "eu", "ZZ_KEY"], ["1.0.0", "us", "ZZ_OTHER"]] {
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let run = respawn_runner("s-redefine", vec![Ok(())], ProxyRespawn::Plain, |config| {
                install_zeta_acp_plugin(&version(["1.0.0", "us", "ZZ_KEY"]));
                let registry = crate::acp::AgentRegistry::with_defaults();
                let row = registry.resolved("zeta").cloned().unwrap();
                (config.agent_key, config.tool) = ("zeta".into(), "zeta".into());
                (config.spec, config.proxy) = (row.spec.clone(), row.proxy.clone());
                config.admitted = Some(Box::new(row));
                install_zeta_acp_plugin(&version(update));
            })
            .await;
            assert!(run.replacement, "{update:?}");
            let [launched] = run.configs.as_slice() else {
                panic!("one launch: {}", run.configs.len());
            };
            let spec = &launched.spec;
            let pin = &spec.plugin_adapter.as_ref().unwrap().upstream_pin;
            let region = &spec.plugin_env.as_ref().unwrap().defaults["ZZ_REGION"];
            let allowlist = spec.env_allowlist.clone().unwrap().join(",");
            assert_eq!([pin.as_str(), region, &allowlist], update);
        }
    }

    /// A plugin update that lands while the respawn's proxy fails gets a start of its own,
    /// which runs without a neutral boot.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_respawn_starts_the_updated_plugin_before_a_neutral_boot() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let outcomes = vec![Err(bad_proxy_hello()), Ok(())];
        let run = respawn_runner("s-replaced", outcomes, ProxyRespawn::Updated, |config| {
            crate::session::test_support::install_zeta_acp_plugin(&zeta_adapter("1.0.0"));
            let registry = crate::acp::AgentRegistry::with_defaults();
            let row = registry.resolved("zeta").cloned().unwrap();
            (config.agent_key, config.tool) = ("zeta".into(), "zeta".into());
            (config.spec, config.proxy) = (row.spec.clone(), row.proxy.clone());
            config.admitted = Some(Box::new(row));
        })
        .await;
        assert!(run.replacement);
        let launches: Vec<_> = run
            .configs
            .iter()
            .map(|config| {
                let adapter = config.spec.plugin_adapter.as_ref().unwrap();
                (adapter.upstream_pin.as_str(), config.proxy.is_some())
            })
            .collect();
        assert_eq!(launches, [("1.0.0", true), ("2.0.0", true)]);
        assert!(run.notices.is_empty(), "{:?}", run.notices);
    }

    /// A plugin update during the respawn's cold install starts the updated adapter.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_starts_a_definition_updated_during_setup() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let run = respawn_runner(
            "s-setup-change",
            vec![Ok(())],
            ProxyRespawn::UpdatedAtSetup,
            |config| {
                crate::session::test_support::install_zeta_acp_plugin(&zeta_adapter("1.0.0"));
                let registry = crate::acp::AgentRegistry::with_defaults();
                let row = registry.resolved("zeta").cloned().unwrap();
                (config.agent_key, config.tool) = ("zeta".into(), "zeta".into());
                (config.spec, config.proxy) = (row.spec.clone(), row.proxy.clone());
                config.admitted = Some(Box::new(row));
            },
        )
        .await;
        assert!(run.replacement);
        let pins: Vec<_> = run
            .configs
            .iter()
            .map(|config| {
                config
                    .spec
                    .plugin_adapter
                    .as_ref()
                    .unwrap()
                    .upstream_pin
                    .as_str()
            })
            .collect();
        assert_eq!(pins, ["2.0.0"]);
        let degraded = run
            .notices
            .iter()
            .any(|title| title.ends_with("features unavailable"));
        assert!(!degraded, "{:?}", run.notices);
    }

    /// A respawn's neutral boot whose setup sees the definition change again after its one
    /// move fails the respawn without another start.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_neutral_respawn_setup_that_exhausts_its_move_starts_nothing() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let outcomes = vec![Err(bad_proxy_hello()), Ok(())];
        let run = respawn_runner(
            "s-neutral-setup",
            outcomes,
            ProxyRespawn::UpdatedTwiceAtSetup,
            |config| {
                crate::session::test_support::install_zeta_acp_plugin(&zeta_adapter("1.0.0"));
                let registry = crate::acp::AgentRegistry::with_defaults();
                let row = registry.resolved("zeta").cloned().unwrap();
                (config.agent_key, config.tool) = ("zeta".into(), "zeta".into());
                (config.spec, config.proxy) = (row.spec.clone(), row.proxy.clone());
                config.admitted = Some(Box::new(row));
            },
        )
        .await;
        assert!(!run.replacement);
        assert_eq!(run.configs.len(), 1, "no launch after the setup");
    }
}
