//! The drain task: pumps a worker's events into the sink and respawns the
//! worker when its connection ends, within the restart budget.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::agents::log_wrapper_substitution;
use super::launch::{
    admit_stored_row, apply_claude_store_pin, apply_declared_config_dir,
    await_resume_to_completion, before_session_env, discovery_key, neutral_boot_fallback,
    overlay_env, proxy_degraded_notice, publish_rejection, refresh_spawn_model_effort,
    resolve_mcp_servers, McpHostEnv, McpPaths, McpSandboxScope,
};
use super::teardown::{settle_sweeping_if_owed, tear_down_runner, wait_for_exit};
use super::{
    lock_recover, publish_next_persisted, publish_with_next_seq, BroadcastSink, Launcher,
    PendingContextReset, ResumeReservation, SeqMap, SharedSet, StartupFailure, Supervisor,
    SupervisorError, WorkerKind, Workers, MAX_RESPAWNS_IN_WINDOW, RESPAWN_BACKOFF, RESTART_WINDOW,
};
use crate::acp::acp_client::{AcpClient, AcpError, ControlLoss, SpawnConfig};
use crate::acp::runner_lifecycle::{
    InstallError, Lease, LifecycleTable, PrimeOwnership, ProcessControl, RunnerIdentity,
    WorkerPhase,
};

/// Bounds recovery of a live runner whose control channel closed.
const CONTROL_REATTACH_ATTEMPTS: u32 = 3;
const CONTROL_REATTACH_DEADLINE: Duration = Duration::from_secs(3);
use crate::acp::state::{AcpSessionId, Event, IntegrationLostReason, StartupCause};
use crate::process::worker_registry;

#[cfg(test)]
static DEFERRED_REGISTRY_OBSERVED: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static RESPAWN_BACKOFF_OBSERVED: std::sync::Mutex<
    Option<(String, tokio::sync::oneshot::Sender<()>)>,
> = std::sync::Mutex::new(None);

impl<S: BroadcastSink> Supervisor<S> {
    pub(super) fn start_drain_task(
        &self,
        session_id: String,
        lease: Lease,
        inbound: mpsc::Receiver<Event>,
        context_reset: Option<PendingContextReset>,
    ) -> JoinHandle<()> {
        self.spawn_drain(session_id, lease, inbound, context_reset, false, None)
    }

    pub(super) fn start_retiring_drain(
        &self,
        session_id: String,
        lease: Lease,
        inbound: mpsc::Receiver<Event>,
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
        let _ = ready.send(());
    }

    fn spawn_drain(
        &self,
        session_id: String,
        lease: Lease,
        inbound: mpsc::Receiver<Event>,
        context_reset: Option<PendingContextReset>,
        identity_only: bool,
        registered: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> JoinHandle<()> {
        let drain = Drain {
            session_id,
            sink: Arc::clone(&self.sink),
            workers: Arc::clone(&self.workers),
            next_seqs: Arc::clone(&self.next_seqs),
            incompatible_binaries: Arc::clone(&self.incompatible_binaries),
            lifecycle: Arc::clone(&self.lifecycle),
            process_control: Arc::clone(&self.process_control),
            launcher: Arc::clone(&self.launcher),
            notify: Arc::clone(&self.worker_notify),
            startup_failures: Arc::clone(&self.startup_failures),
            rate_limit_wake: Arc::clone(&self.rate_limit_wake),
            pending_context_resets: Arc::clone(&self.pending_context_resets),
            context_reset: if identity_only { None } else { context_reset },
            identity_only,
            respawned_in_place: Arc::clone(&self.respawned_in_place),
            recovery: None,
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

struct Drain<S> {
    session_id: String,
    identity_only: bool,
    sink: Arc<S>,
    workers: Workers,
    next_seqs: Arc<SeqMap>,
    incompatible_binaries: Arc<std::sync::Mutex<HashMap<String, String>>>,
    lifecycle: Arc<std::sync::Mutex<LifecycleTable>>,
    process_control: Arc<dyn ProcessControl>,
    launcher: Launcher,
    notify: Arc<tokio::sync::Notify>,
    startup_failures: Arc<std::sync::Mutex<HashMap<String, StartupFailure>>>,
    rate_limit_wake: Arc<tokio::sync::Notify>,
    pending_context_resets: SharedSet,
    context_reset: Option<PendingContextReset>,
    respawned_in_place: SharedSet,
    recovery: Option<Recovery>,
}

impl<S> Drain<S> {
    fn reservation_for_lease(&self, lease: Lease) -> super::ResumeReservation {
        super::ResumeReservation {
            lease,
            expected_lifecycle_generation: None,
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
        }
    }
}

/// What a worker's event stream said before it closed.
#[derive(Default)]
struct StreamEnd {
    agent_unresponsive: bool,
    startup_rate_limited: bool,
    startup_failed: bool,
    fork_rejection: Option<Arc<super::fork_rejection::QualifiedForkRejection>>,
    superseded: bool,
    established: bool,
}

enum OwnedPublication {
    Published,
    Discarded,
    Superseded,
}

struct PublicationWait {
    fence: Arc<crate::session::NativeInputFence>,
    custody: Option<Arc<super::teardown::RetiringIdentityScope>>,
}

/// One recovery of a runner whose control channel closed, spanning attempts.
#[derive(Clone, Copy)]
struct Recovery {
    loss: ControlLoss,
    attempts: u32,
}

#[derive(Debug)]
enum RestartDecision {
    Respawn(Box<SpawnConfig>),
    BudgetBurned,
    /// An `Attached` worker's connection died. There is no spawn config to
    /// respawn from, and parking would strand an adopted session behind a
    /// banner nobody may be watching, so the handle is dropped and a startup
    /// failure recorded for the reconciler to fresh-spawn from.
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
        publish_next_persisted(
            self.sink.as_ref(),
            &self.next_seqs,
            &self.session_id,
            &event,
        );
    }

    async fn run(mut self, mut lease: Lease, mut inbound: mpsc::Receiver<Event>) {
        loop {
            let end = self.pump(&mut inbound, &lease).await;
            if self.identity_only
                || lease.retirement().binding_checkpoint().is_some()
                || end.superseded
            {
                return;
            }
            if let Some(receipt) = &end.fork_rejection {
                let cancellation = lease.cancellation();
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return,
                    _ = receipt.wait() => {}
                }
                if !receipt.committed() {
                    self.drop_handle(&lease).await;
                    return;
                }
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
            if end.startup_rate_limited && end.fork_rejection.is_none() {
                info!(
                    target: "acp.supervisor",
                    session = %self.session_id,
                    "startup rate-limited; leaving continuation to the quota governor"
                );
                self.drop_handle(&lease).await;
                self.rate_limit_wake.notify_one();
                return;
            }
            if (end.startup_failed && self.recovery.is_none()) || end.fork_rejection.is_some() {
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
                        return;
                    }
                    let failure = end
                        .fork_rejection
                        .map_or(StartupFailure::Retry, StartupFailure::ForkRejected);
                    lock_recover(&self.startup_failures).insert(self.session_id.clone(), failure);
                }
                self.drop_handle(&lease).await;
                return;
            }
            if !end.agent_unresponsive {
                if let Some(next_inbound) = self.recover_control_loss(&lease, &end).await {
                    inbound = next_inbound;
                    continue;
                }
            }
            // Recovery belongs to this connection and cannot carry into a new lease.
            self.recovery = None;
            let Some(config) = self.approve_respawn(&lease).await else {
                return;
            };
            match self.respawn(&lease, config).await {
                Some((next_lease, next_inbound)) => {
                    lease = next_lease;
                    inbound = next_inbound;
                }
                None => return,
            }
        }
    }

    /// Fence publication with the installed worker or exact retained retirement custody.
    async fn publish_owned(
        &self,
        lease: &Lease,
        event: &mut Event,
        control_loss: Option<(&AcpClient, ControlLoss)>,
    ) -> OwnedPublication {
        loop {
            match self.try_publish_owned(lease, event, control_loss).await {
                Ok(result) => return result,
                Err(wait) => {
                    // No worker/lifecycle/cache guard survives this wait. The
                    // unchanged event is retried under every current fence.
                    let settled = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                        drop(wait.fence.lock_observation_matching(|row| {
                            wait.custody
                                .as_ref()
                                .is_none_or(|custody| custody.matches(row))
                        })?);
                        Ok(())
                    })
                    .await;
                    if settled.is_err() {
                        return OwnedPublication::Superseded;
                    }
                }
            }
        }
    }

    async fn try_publish_owned(
        &self,
        lease: &Lease,
        event: &mut Event,
        control_loss: Option<(&AcpClient, ControlLoss)>,
    ) -> Result<OwnedPublication, PublicationWait> {
        let mut workers = self.workers.lock().await;
        let lifecycle = lock_recover(&self.lifecycle);
        if lifecycle.current_lease(&self.session_id).as_ref() != Some(lease) {
            return Ok(OwnedPublication::Superseded);
        }
        if let Some((client, _)) = control_loss {
            if !lifecycle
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
        let handle = match workers.get_mut(&self.session_id) {
            Some(handle) if handle.lease == *lease => Some(handle),
            Some(_) => return Ok(OwnedPublication::Superseded),
            None => {
                if lifecycle.phase(&self.session_id) != WorkerPhase::Stopping
                    || !lease.retirement().has_retained_drain()
                {
                    return Ok(OwnedPublication::Superseded);
                }
                None
            }
        };
        let native_owner = handle
            .as_ref()
            .and_then(|handle| handle.client.connected_runner())
            .or_else(|| lease.spawned_runner());
        let retiring_identity = lease.retirement().identity_scope();
        let binding_checkpoint = lease.retirement().binding_checkpoint();
        if let (Some(change), Some(owner)) = (
            crate::acp::state::AcpSessionChange::from_event(event),
            native_owner,
        ) {
            if owner.birth_fingerprint.is_some() {
                if let Ok(Some(original)) = lease.native_scope() {
                    let store = handle
                        .as_ref()
                        .and_then(|handle| handle.client.native_store.clone())
                        .or_else(|| lease.retirement().binding_store(owner));
                    lease
                        .retirement()
                        .record_binding(super::QualifiedBindingReceipt {
                            source_context: original.context,
                            producer: lease.epoch(),
                            owner,
                            change,
                            store,
                        });
                }
            }
        }
        let native_scope = if let Some(custody) = &retiring_identity {
            if native_owner != Some(custody.owner) {
                return Ok(OwnedPublication::Superseded);
            }
            Some(custody.scope.clone())
        } else if let Some(checkpoint) = &binding_checkpoint {
            Some(checkpoint.destination.clone())
        } else {
            match lease.native_scope() {
                Ok(scope) => scope,
                Err(()) => return Ok(OwnedPublication::Superseded),
            }
        };
        let _native_lifecycle = match native_scope.as_ref() {
            Some(scope) => {
                match scope.fence.try_lock_observation_matching(|row| {
                    retiring_identity
                        .as_ref()
                        .is_none_or(|custody| custody.matches(row))
                        && binding_checkpoint.as_ref().is_none_or(|checkpoint| {
                            checkpoint
                                .destination
                                .choice
                                .as_ref()
                                .is_some_and(|choice| choice.matches(row))
                        })
                }) {
                    Ok(Some(guard)) => Some(guard),
                    Ok(None) => {
                        return Err(PublicationWait {
                            fence: Arc::clone(&scope.fence),
                            custody: retiring_identity,
                        })
                    }
                    Err(_) => return Ok(OwnedPublication::Superseded),
                }
            }
            None => None,
        };
        if let Some((client, loss)) = control_loss {
            if matches!(event, Event::Stopped { .. }) && !client.claim_lost_turn(loss) {
                return Ok(OwnedPublication::Discarded);
            }
        }
        if self.identity_only || retiring_identity.is_some() || binding_checkpoint.is_some() {
            match event {
                // Custody preserves only the correlated binding, never channel
                // readiness, turn/status edges or actionable native controls.
                Event::AcpSessionAssigned {
                    connection_ready, ..
                } => *connection_ready = false,
                _ => return Ok(OwnedPublication::Discarded),
            }
        }
        if let Some(handle) =
            handle.filter(|_| retiring_identity.is_none() && binding_checkpoint.is_none())
        {
            match event {
                Event::AcpSessionAssigned { acp_session_id, .. } => {
                    handle.native_session_id = Some(acp_session_id.clone());
                    if let WorkerKind::Runner { spawn_config } = &mut handle.kind {
                        spawn_config.stored_acp_session_id = Some(acp_session_id.clone());
                        spawn_config.seed_history_replay = false;
                    }
                    if self.clear_pending_context_reset() {
                        self.notify.notify_waiters();
                    }
                }
                Event::SessionContextReset { .. } => {
                    handle.native_session_id = None;
                    if let WorkerKind::Runner { spawn_config } = &mut handle.kind {
                        spawn_config.stored_acp_session_id = None;
                        spawn_config.fork_from = None;
                    }
                }
                _ => {}
            }
        }
        if let Event::PromptRuntimeError {
            evidence: Some(evidence),
            ..
        } = event
        {
            evidence.generation = Some(crate::session::ErrorEvidenceGeneration::AcpWorker(
                lease.epoch(),
            ));
        }
        let native_subject = native_scope.as_ref().map(|scope| {
            crate::acp::state::NativeEventSubject::channel(scope.context, native_owner, event)
        });
        if let Some(subject) = native_subject {
            event.set_native_subject(subject);
        }
        publish_with_next_seq(&self.next_seqs, &self.session_id, |seq| {
            self.sink.publish_from_worker(
                &self.session_id,
                seq,
                event,
                lease.epoch(),
                native_subject,
            )
        });
        if matches!(
            event,
            Event::AcpSessionAssigned {
                connection_ready: true,
                ..
            }
        ) {
            // Assignment clears the notice. Only this worker's record can re-assert it.
            let degraded = native_owner.and_then(|owner| {
                worker_registry::load(&self.session_id)
                    .ok()
                    .flatten()
                    .filter(|record| owner.owns_record(record))
                    .and_then(|record| record.degraded)
            });
            if let Some(name) = degraded {
                let notice = proxy_degraded_notice(&name);
                let subject = native_scope.as_ref().map(|scope| {
                    crate::acp::state::NativeEventSubject::channel(
                        scope.context,
                        native_owner,
                        &notice,
                    )
                });
                publish_with_next_seq(&self.next_seqs, &self.session_id, |seq| {
                    self.sink.publish_from_worker(
                        &self.session_id,
                        seq,
                        &notice,
                        lease.epoch(),
                        subject,
                    )
                });
            }
        }
        Ok(OwnedPublication::Published)
    }

    async fn pump(&mut self, inbound: &mut mpsc::Receiver<Event>, lease: &Lease) -> StreamEnd {
        let mut end = StreamEnd::default();
        let mut established = false;
        while let Some(mut event) = inbound.recv().await {
            // A runner stopped on purpose closes its connection with an error that is no
            // failure: not published, and not a startup failure before the session is assigned.
            if matches!(event, Event::AgentStartupError { .. }) && self.restart_intended() {
                continue;
            }
            if let Event::SessionContextReset {
                fork_rejection: Some(proof),
                ..
            } = &event
            {
                let receipt = {
                    let workers = self.workers.lock().await;
                    let lifecycle = lock_recover(&self.lifecycle);
                    let original_custody = workers
                        .get(&self.session_id)
                        .filter(|handle| handle.lease == *lease)
                        .is_some_and(|handle| {
                            handle.client.connected_runner() == Some(proof.owner)
                        })
                        || lease.retirement().retains_original_client(proof.owner)
                        || lease.retirement().fork_rejection().is_some();
                    // Existing custody accepts only the very same proof Arc.
                    if original_custody
                        && lifecycle.current_lease(&self.session_id).as_ref() == Some(lease)
                    {
                        lease.retirement().receive_fork_rejection(lease, proof)
                    } else {
                        None
                    }
                };
                if let Some(receipt) = receipt {
                    #[cfg(test)]
                    if let Some(observed) = receipt.drain_observer.lock().unwrap().take() {
                        let _ = observed.send(());
                    }
                    end.fork_rejection = Some(receipt.clone());
                    let lifecycle = self.lifecycle.clone();
                    let original = lease.clone();
                    crate::task_util::spawn_supervised(
                        "acp.fork_rejection_checkpoint",
                        crate::task_util::PanicPolicy::Log,
                        async move {
                            super::fork_rejection::checkpoint(&lifecycle, &original, &receipt).await
                        },
                    );
                }
            }
            let retiring = self.identity_only || lease.retirement().binding_checkpoint().is_some();
            if retiring {
                self.context_reset = None;
                if !matches!(
                    event,
                    Event::AcpSessionAssigned { .. }
                        | Event::SessionContextReset { .. }
                        | Event::SessionCleared
                ) {
                    continue;
                }
            }
            if matches!(event, Event::AgentStartupError { .. })
                && self.recovery.is_some()
                && !established
            {
                end.startup_failed = true;
                continue;
            }
            if let Event::AcpSessionAssigned { acp_session_id, .. } = &event {
                if let Some(pending) = self.context_reset.take() {
                    let mut reset = Event::SessionContextReset {
                        reason: pending.reason,
                        fork_rejection: None,
                    };
                    match self.publish_owned(lease, &mut reset, None).await {
                        OwnedPublication::Published => {}
                        OwnedPublication::Discarded => continue,
                        OwnedPublication::Superseded => {
                            end.superseded = true;
                            return end;
                        }
                    }
                    let id = self.session_id.clone();
                    let assigned = acp_session_id.clone();
                    let generation = lease.epoch();
                    let acknowledged = tokio::task::spawn_blocking(move || {
                    crate::migrations::v033_isolate_sandbox_content::acknowledge_context_reset(
                        &pending.profile,
                        &id,
                        crate::migrations::v033_isolate_sandbox_content::NativeContextView::Structured,
                        generation,
                        &pending.transactions,
                        Some(&assigned),
                    )
                }).await;
                    let failure = match acknowledged {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error.to_string()),
                        Err(error) => Some(error.to_string()),
                    };
                    if let Some(error) = failure {
                        let mut failure = Event::startup_error(format!(
                            "Could not commit the isolated native context: {error}"
                        ));
                        match self.publish_owned(lease, &mut failure, None).await {
                            OwnedPublication::Published => {}
                            OwnedPublication::Discarded => continue,
                            OwnedPublication::Superseded => {
                                end.superseded = true;
                                return end;
                            }
                        }
                        end.startup_failed = true;
                        let client = self
                            .workers
                            .lock()
                            .await
                            .get(&self.session_id)
                            .filter(|handle| handle.lease == *lease)
                            .map(|handle| Arc::clone(&handle.client));
                        if let Some(client) = client {
                            let _ = client.shutdown().await;
                        }
                        return end;
                    }
                }
            }
            match self.publish_owned(lease, &mut event, None).await {
                OwnedPublication::Published => {}
                OwnedPublication::Discarded => continue,
                OwnedPublication::Superseded if retiring => continue,
                OwnedPublication::Superseded => {
                    end.superseded = true;
                    return end;
                }
            }
            if retiring || lease.retirement().identity_scope().is_some() {
                continue;
            }
            match &event {
                Event::Stopped { reason } => match reason.as_str() {
                    "agent_unresponsive" | "prompt_orphaned" | "user_forced" => {
                        end.agent_unresponsive = true;
                    }
                    "rate_limited" if !established => end.startup_rate_limited = true,
                    _ => {}
                },
                Event::AgentStartupError { .. } if !established => {
                    end.startup_failed = true;
                }
                Event::AcpSessionAssigned { .. } => {
                    established = true;
                    end.startup_rate_limited = false;
                    self.recovery = None;
                    // A new connection retires the degraded notice, so a degraded worker re-asserts it.
                    let degraded = worker_registry::load(&self.session_id)
                        .ok()
                        .flatten()
                        .and_then(|record| record.degraded);
                    if let Some(name) = degraded {
                        let mut notice = proxy_degraded_notice(&name);
                        if matches!(
                            self.publish_owned(lease, &mut notice, None).await,
                            OwnedPublication::Superseded
                        ) {
                            end.superseded = true;
                            return end;
                        }
                    }
                }
                _ => {}
            }
        }
        end.established = established;
        end
    }

    /// Whether a restart is pending for the runner on record. A marker naming another
    /// generation belongs to a different runner, so a replacement's genuine error passes.
    fn restart_intended(&self) -> bool {
        let Some(marker) = worker_registry::peek_restart_marker(&self.session_id) else {
            return false;
        };
        let generation = worker_registry::load(&self.session_id)
            .ok()
            .flatten()
            .map_or(0, |record| record.generation);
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

    /// Keep ownership until a native, requested, or unprovable teardown settles.
    async fn drop_handle(&self, lease: &Lease) {
        let retirement = loop {
            match self.try_drop_handle(lease).await {
                Ok(retirement) => break retirement,
                Err(()) if self.wait_for_registry(lease).await => {}
                Err(()) => return,
            }
        };
        if let Some(lease) = retirement {
            super::teardown::retire_registered_clients(&self.lifecycle, &lease).await;
            let settlement =
                super::teardown::tear_down_lease(&*self.process_control, &lease, false).await;
            self.settle_retirement(&lease, settlement).await;
        }
        if self.clear_pending_context_reset() {
            self.notify.notify_waiters();
        }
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

    async fn try_drop_handle(&self, lease: &Lease) -> Result<Option<Lease>, ()> {
        let mut workers = self.workers.lock().await;
        let mut lifecycle = lock_recover(&self.lifecycle);
        let Some((current, identity)) = lifecycle.running(&self.session_id) else {
            return Ok(None);
        };
        if &current != lease
            || workers
                .get(&self.session_id)
                .is_some_and(|handle| handle.lease != *lease)
        {
            return Ok(None);
        }
        let Ok(Some(registry)) = worker_registry::try_registry_lock(&self.session_id) else {
            #[cfg(test)]
            if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                let _ = entered.send(());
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
                #[cfg(test)]
                if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                return Err(());
            }
        };
        let record = match registry.record() {
            Ok(record) => record,
            Err(_) if owner_ended => None,
            Err(_) => return Err(()),
        };
        let needs_retirement = requested || owner_ended
            || record.as_ref().is_some_and(|record|
                record.agent_key == "prime-agent" || record.prime_runtime.is_some())
            || workers.get(&self.session_id).is_some_and(|handle| matches!(
                &handle.kind, WorkerKind::Runner { spawn_config } if spawn_config.uses_native_prime()));
        if !needs_retirement {
            drop(lifecycle);
            workers.remove(&self.session_id);
            self.detach_stopped_worker_work();
            lock_recover(&self.lifecycle).release_running(lease);
            return Ok(None);
        }
        let decision = if requested {
            lifecycle.begin_stop(&self.session_id, "user_stopped", false)
        } else {
            lifecycle.begin_connection_retirement(lease)
        };
        let crate::acp::runner_lifecycle::StopDecision::TearDown { lease, identity } = decision
        else {
            return Ok(None);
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
        Ok(Some(lease))
    }

    /// The closed worker's tailer and task tracking died with it, so the
    /// sub-agents and tasks it left open will never report their end.
    fn detach_stopped_worker_work(&self) {
        super::publish::detach_orphaned_background_agents_on(
            &*self.sink,
            &self.next_seqs,
            &self.session_id,
            "the worker that was tracking this sub-agent stopped; tracking stopped",
        );
    }

    /// A runner that closed only its control channel still owns its agent and
    /// turn, so dial it again under the same lease rather than replace it.
    /// Reports the loss when the worker cannot be recovered that way.
    async fn recover_control_loss(
        &mut self,
        lease: &Lease,
        end: &StreamEnd,
    ) -> Option<mpsc::Receiver<Event>> {
        // Take before fallible lookups so early exits cannot retain recovery state.
        let recovery = self.recovery.take().filter(|_| !end.established);
        let (client, observed) = {
            let workers = self.workers.lock().await;
            let handle = workers
                .get(&self.session_id)
                .filter(|handle| handle.lease == *lease)?;
            if matches!(&handle.kind, WorkerKind::Runner { spawn_config } if spawn_config.uses_native_prime())
            {
                return None;
            }
            (Arc::clone(&handle.client), handle.client.control_loss())
        };
        // A failed attempt continues its recovery; anything else ends it.
        let (loss, attempts) = match recovery {
            Some(recovery) if end.startup_failed || observed.is_some() => {
                (recovery.loss, recovery.attempts)
            }
            Some(recovery) => {
                self.report_control_loss(lease, &client, recovery.loss)
                    .await;
                return None;
            }
            None => (observed?, 0),
        };
        let reattached = self
            .reattach_same_runner(lease, &client, loss, attempts)
            .await;
        match reattached {
            Some((inbound, recovery)) => {
                self.recovery = Some(recovery);
                Some(inbound)
            }
            None => {
                self.report_control_loss(lease, &client, loss).await;
                None
            }
        }
    }

    async fn report_control_loss(&self, lease: &Lease, client: &AcpClient, loss: ControlLoss) {
        // Nothing continues unproxied: the next respawn relaunches the proxy.
        let diagnostic = if loss.proxied && !self.restart_intended() {
            Event::IntegrationLost {
                reason: IntegrationLostReason::ProxyExited,
            }
        } else {
            Event::startup_error("ACP connection failed: runner control channel closed")
        };
        for mut event in [
            Event::Stopped {
                reason: "runner_control_lost".into(),
            },
            diagnostic,
        ] {
            if matches!(
                self.publish_owned(lease, &mut event, Some((client, loss)))
                    .await,
                OwnedPublication::Superseded
            ) {
                return;
            }
        }
    }

    /// Dials the runner until one attempt is installed. The client bounds the
    /// wait for resume confirmation while the drain publishes its replay.
    async fn reattach_same_runner(
        &self,
        lease: &Lease,
        lost: &Arc<AcpClient>,
        loss: ControlLoss,
        attempts: u32,
    ) -> Option<(mpsc::Receiver<Event>, Recovery)> {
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
            if worker_registry::stop_requested(session_id) {
                return None;
            }
            let resume_by = tokio::time::Instant::now() + CONTROL_REATTACH_DEADLINE;
            // The runner may hold this lock to record the detach we just saw.
            let observed = match worker_registry::registry_lock_until(session_id, resume_by).await {
                Ok(registry) => registry.record(),
                Err(error) => {
                    warn!(
                        target: "acp.supervisor",
                        session = %session_id,
                        %error,
                        "could not read runner registry for control channel recovery"
                    );
                    return None;
                }
            };
            if worker_registry::stop_requested(session_id) {
                return None;
            }
            let record = match observed {
                Ok(Some(record))
                    if identity.owns_record(&record)
                        && worker_registry::is_record_live(&record) =>
                {
                    record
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
                        .install_reattached(lease, identity, lost, next, loss)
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
        &self,
        lease: &Lease,
        identity: RunnerIdentity,
        lost: &Arc<AcpClient>,
        mut client: AcpClient,
        loss: ControlLoss,
    ) -> Option<mpsc::Receiver<Event>> {
        let session_id = &self.session_id;
        let inbound = client.take_inbound()?;
        let client = Arc::new(client);
        lease.retirement().replace_client(lost, &client);
        let installed = {
            let mut workers = self.workers.lock().await;
            let current = !worker_registry::stop_requested(session_id)
                && lock_recover(&self.lifecycle)
                    .running(session_id)
                    .is_some_and(|(current, running)| {
                        current == *lease && running == Some(identity)
                    });
            match workers
                .get_mut(session_id)
                .filter(|handle| current && handle.lease == *lease)
            {
                Some(handle) => {
                    handle.client = Arc::clone(&client);
                    true
                }
                None => false,
            }
        };
        if !installed {
            // Whatever won owns the runner; release only this channel.
            let _ = client.shutdown().await;
            return None;
        }
        // The runner settled the lost channel's reverse calls, and the lost
        // connection's tailers ended with it.
        super::publish::cancel_orphaned_requests_on(&*self.sink, &self.next_seqs, session_id);
        let resumable = super::publish::collect_resumable_background_agent_launches(
            &*self.sink,
            &self.next_seqs,
            session_id,
        );
        let open_tasks = self.sink.unresolved_background_task_launches(session_id);
        if !resumable.is_empty() {
            let _ = client.resume_background_tailing(resumable).await;
        }
        if !open_tasks.is_empty() {
            let _ = client.resume_task_tailing(open_tasks).await;
        }
        info!(
            target: "acp.supervisor",
            session = %session_id,
            pid = identity.pid,
            turn_in_flight = loss.turn_in_flight,
            "reattached to the same runner after its control channel closed"
        );
        Some(inbound)
    }

    /// Decide whether the closed worker respawns, publishing why when it does not.
    async fn approve_respawn(&self, lease: &Lease) -> Option<SpawnConfig> {
        let session_id = &self.session_id;
        match restart_decision(&self.workers, &self.lifecycle, session_id, lease).await {
            RestartDecision::Respawn(config) => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    command = %config.spec.command,
                    stored_id = ?config.stored_acp_session_id,
                    "respawn approved; sleeping {}ms before restart",
                    RESPAWN_BACKOFF.as_millis()
                );
                return Some(*config);
            }
            RestartDecision::BudgetBurned => {
                warn!(
                    target: "acp.supervisor",
                    session = %session_id,
                    max_respawns = MAX_RESPAWNS_IN_WINDOW,
                    window_secs = RESTART_WINDOW.as_secs(),
                    "restart budget burned; parking session"
                );
                let mut error = Event::startup_error(format!(
                    "ACP agent crashed more than {} times in {}s; \
                     not respawning. Use the web dashboard to retry.",
                    MAX_RESPAWNS_IN_WINDOW,
                    RESTART_WINDOW.as_secs()
                ));
                if !matches!(
                    self.publish_owned(lease, &mut error, None).await,
                    OwnedPublication::Published
                ) {
                    return None;
                }
            }
            RestartDecision::LeaveToReconciler => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    "attached worker connection died; leaving the fresh spawn to the reconciler"
                );
                let workers = self.workers.lock().await;
                let lifecycle = lock_recover(&self.lifecycle);
                if lifecycle.current_lease(session_id).as_ref() != Some(lease)
                    || !workers
                        .get(session_id)
                        .is_some_and(|handle| handle.lease == *lease)
                {
                    return None;
                }
                lock_recover(&self.startup_failures)
                    .insert(session_id.clone(), StartupFailure::Retry);
            }
            RestartDecision::Gone => return None,
            RestartDecision::Fenced => {
                // Kernel-qualified exit can retire its own custody, not grant
                // the unreadable or missing file authority over a live runner.
                self.drop_handle(lease).await;
                return None;
            }
            RestartDecision::UserStopped => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    "worker stop requested; settling its handle without respawn"
                );
                self.drop_handle(lease).await;
                return None;
            }
        }
        self.drop_handle(lease).await;
        None
    }

    /// Relaunch the worker under a fresh respawn epoch; returns the new lease
    /// and event stream once it is installed.
    async fn respawn(
        &self,
        lease: &Lease,
        mut config: SpawnConfig,
    ) -> Option<(Lease, mpsc::Receiver<Event>)> {
        let session_id = &self.session_id;
        let original_prime = lease.prime();
        #[cfg(test)]
        {
            let mut observed = RESPAWN_BACKOFF_OBSERVED.lock().unwrap();
            if observed.as_ref().is_some_and(|(id, _)| id == session_id) {
                let (_, entered) = observed.take().unwrap();
                let _ = entered.send(());
            }
        }
        let container = config
            .sandbox_info
            .as_ref()
            .filter(|sandbox| sandbox.enabled)
            .map(|sandbox| sandbox.container_name.clone());
        let container = tokio::select! {
            biased;
            _ = lease.cancellation().cancelled() => return None,
            (_, state) = async {
                tokio::join!(tokio::time::sleep(RESPAWN_BACKOFF), async {
                    match container {
                        Some(name) => probe_sandbox_container(name).await,
                        None => ContainerState::Present,
                    }
                })
            } => state,
        };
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
                                workers.get_mut(session_id).expect("matching handle").lease =
                                    next.clone();
                            }
                            Some(begun)
                        }
                    }
                    _ => {
                        #[cfg(test)]
                        if let Some(entered) = DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take() {
                            let _ = entered.send(());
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
        config.generation = respawn_lease.epoch();
        config.launch_lease = Some(respawn_lease.clone());
        if let Err(error) =
            super::fork_rejection::prepare_fork_seed(&respawn_lease, config.fork_from.as_deref())
                .await
        {
            self.fail_launch(
                &respawn_lease,
                previous,
                &config,
                AcpError::Spawn(error.to_string()),
            )
            .await;
            return None;
        }

        let cancelled = lock_recover(&self.lifecycle).cancel_requested(&respawn_lease);
        if cancelled.is_some() {
            if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                self.finish_cancelled(&respawn_lease, previous).await;
            }
            return None;
        }
        // A respawn can't reach a removed container; only an explicit start rebuilds it.
        if container == ContainerState::Gone {
            warn!(
                target: "acp.supervisor",
                session = %session_id,
                "sandbox container is gone; parking session instead of respawning"
            );
            if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                self.publish(Event::AgentStartupError {
                    message: "This Session's sandbox container is gone. Recreate it or start a new Session and container."
                        .into(),
                    cause: Some(StartupCause::ContainerMissing),
                    native_subject: None,
                });
                self.finish_cancelled(&respawn_lease, previous).await;
            }
            return None;
        }

        if original_prime != crate::acp::runner_lifecycle::PrimeOwnership::NotPrime {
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
        respawn_lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        let refreshed = await_resume_to_completion(
            reservation.cancellation(),
            Self::refresh_launch_env(&self.session_id, &mut config, container.runtime_use()),
        )
        .await
        .is_ok();
        self.refuse_if_dismissed(&config).await;
        let cancelled = lock_recover(&self.lifecycle).cancel_requested(&respawn_lease);
        if !refreshed || cancelled.is_some() {
            if lock_recover(&self.lifecycle).convert_to_stopping(&respawn_lease) {
                self.finish_cancelled(&respawn_lease, previous).await;
            }
            return None;
        }
        if let Some((wrapper, base)) = &config.wrapper_substitution {
            log_wrapper_substitution(session_id, &config.tool, wrapper, base);
        }
        // Like spawn_inner, keep the cooperative handshake result so a
        // concurrent permanent stop can retire its adapter-side session.
        let mut launched = (self.launcher)(config.clone(), AcpSessionId(session_id.clone())).await;
        let mut degraded = None;
        if let Err(err) = &launched {
            if let Some(name) = neutral_boot_fallback(
                &self.lifecycle,
                &*self.process_control,
                &respawn_lease,
                &config,
                err,
            )
            .await
            {
                config.proxy = None;
                config.degraded = Some(name.clone());
                degraded = Some(name);
                launched = (self.launcher)(config.clone(), AcpSessionId(session_id.clone())).await;
            }
        }
        let mut client = match launched {
            Ok(client) => client,
            Err(error @ (AcpError::RegistryBusy | AcpError::RetainedRuntimeUnavailable(_))) => {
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
        if let Some(name) = &degraded {
            self.publish(proxy_degraded_notice(name));
        }
        Some((respawn_lease, inbound))
    }

    fn defer_respawn_install(
        &self,
        workers: &mut HashMap<String, super::WorkerHandle>,
        reservation: &mut ResumeReservation,
        client: Arc<crate::acp::acp_client::AcpClient>,
        inbound: mpsc::Receiver<Event>,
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
            },
        )));
    }

    /// Re-resolve what may have changed since the first launch: model pins,
    /// host hook env, and MCP servers.
    async fn refresh_launch_env(
        session_id: &str,
        config: &mut SpawnConfig,
        runtime: crate::acp::mcp_rewrite::RuntimeUse,
    ) {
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

        let (target, native) = config.wrapper_substitution.as_ref().map_or(
            (config.agent_key.as_str(), config.agent_key.as_str()),
            |(wrapper, base)| (wrapper.as_str(), base.as_str()),
        );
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

        let resolved_mcp = resolve_mcp_servers(
            discovery_key(config.sandbox_info.is_some(), &config.agent_key, native),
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
            },
            McpSandboxScope {
                sandbox_info: config.sandbox_info.as_ref(),
                workspace_info: config.workspace_info.as_ref(),
                runtime,
            },
            "MCP re-resolution on respawn failed",
        )
        .await;
        config.mcp_servers = resolved_mcp.servers;
        config.mcp_credentials = resolved_mcp.credentials;
    }

    /// Route an archived, trashed or purged row through the stop path, so the cancellation retires
    /// the replacement and the runner it replaces.
    async fn refuse_if_dismissed(&self, config: &SpawnConfig) {
        let refusal =
            match admit_stored_row(config.source_profile.as_deref(), &self.session_id).await {
                Ok(()) => return,
                Err(SupervisorError::Blocked(blocked)) => blocked.code(),
                Err(SupervisorError::SessionGone(_)) => "session_gone",
                Err(error) => {
                    warn!(
                        target: "acp.supervisor",
                        session = %self.session_id,
                        error = %error,
                        "durable admission check failed on respawn; continuing without it"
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
        let rate_limited = matches!(e, AcpError::RateLimited(_));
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
                if !publish_rejection(&e, |event| self.publish(event)) {
                    self.publish(Event::startup_error(format!(
                        "ACP agent respawn failed: {e}"
                    )));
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

/// What the respawn probe learned about a sandbox container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerState {
    Gone,
    Present,
    /// A runtime error, or a probe slower than the respawn backoff; the slow probe is killed.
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

async fn probe_sandbox_container(name: String) -> ContainerState {
    let cancel = tokio_util::sync::CancellationToken::new();
    // Also kills the probe when a cancelled respawn drops this future.
    let _kill = cancel.clone().drop_guard();
    let probe = tokio::task::spawn_blocking(move || {
        crate::containers::get_container_runtime()
            .does_container_exist_until_cancelled(&name, &cancel)
    });
    match tokio::time::timeout(RESPAWN_BACKOFF, probe).await {
        Ok(Ok(Ok(false))) => ContainerState::Gone,
        Ok(Ok(Ok(true))) => ContainerState::Present,
        _ => ContainerState::Unknown,
    }
}

async fn restart_decision(
    workers: &Workers,
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    session_id: &str,
    lease: &Lease,
) -> RestartDecision {
    let mut guard = workers.lock().await;
    let Some(handle) = guard.get_mut(session_id) else {
        debug!(
            target: "acp.supervisor",
            session = %session_id,
            "restart_decision: worker entry gone (shutdown / delete)"
        );
        return RestartDecision::Gone;
    };
    let lifecycle = lock_recover(lifecycle);
    if handle.lease != *lease || lifecycle.current_lease(session_id).as_ref() != Some(lease) {
        return RestartDecision::Gone;
    }
    let runner_managed = matches!(
        handle.kind,
        WorkerKind::Runner { .. } | WorkerKind::Attached
    );
    if runner_managed {
        let Ok(Some(registry)) = worker_registry::try_registry_lock(session_id) else {
            return RestartDecision::Fenced;
        };
        let identity = lifecycle
            .running(session_id)
            .and_then(|(_, identity)| identity);
        match super::launch::claimed_stop_for_lease(&registry, lease, identity) {
            Ok(Some(_)) => return RestartDecision::UserStopped,
            Err(_) => return RestartDecision::Fenced,
            Ok(None) => {}
        }
        if !matches!(registry.record(), Ok(Some(_))) {
            return RestartDecision::Fenced;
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
    match &handle.kind {
        _ if count > MAX_RESPAWNS_IN_WINDOW => RestartDecision::BudgetBurned,
        WorkerKind::Runner { spawn_config } => RestartDecision::Respawn(spawn_config.clone()),
        // Attached: the previous daemon owned the runner and there is no spawn
        // config here, so hand the session to the reconciler rather than park
        // an adopted worker behind a banner nobody may be watching.
        WorkerKind::Attached => RestartDecision::LeaveToReconciler,
        // In-proc test fixture with no subprocess to respawn.
        #[cfg(test)]
        WorkerKind::Stdio => RestartDecision::BudgetBurned,
    }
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
            let _ = std::fs::remove_file(socket_path);
        }
    }
    control.forget(identity);
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::daemon::AcpWorkerState;

    #[tokio::test]
    #[serial_test::serial]
    async fn registry_contention_at_channel_close_eventually_settles_the_dead_original() {
        let (_home, tmp) = isolate_home();
        let id = "drain-observation-recovery";
        let mut runner = HeldAttachRunner::ready(id, tmp.path(), 17, None, None).await;
        runner.record.scope = worker_registry::ScopeOwnership::Unscoped;
        worker_registry::save(&runner.record).unwrap();
        let control = Arc::new(ObservedProcessControl::default());
        let (sink, store, mut frames, _database) = channel_sink();
        sink.publish(
            id,
            1,
            &Event::AgentMessageChunk {
                text: "history before registry refusal".into(),
                message_id: None,
            },
        );
        let sup = Supervisor::new(sink).with_process_control(control.clone());
        sup.hydrate_seqs([(id.to_owned(), 1)]);
        sup.attach(id.into(), tmp.path().into(), vec![], false, None)
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), runner.resumed_session())
                .await
                .unwrap(),
            runner.record.stored_acp_session_id.clone().unwrap()
        );
        let (ended, original_epoch) = {
            let workers = sup.workers.lock().await;
            let handle = workers.get(id).unwrap();
            (handle.drain_task.abort_handle(), handle.lease.epoch())
        };
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
        *DEFERRED_REGISTRY_OBSERVED.lock().unwrap() = Some(observed_tx);
        let registry = worker_registry::try_registry_lock(id).unwrap().unwrap();
        runner.exit_peer();
        tokio::time::timeout(Duration::from_secs(5), observed_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            control.signals().is_empty(),
            "a refused observation cannot signal the captured actor"
        );
        drop(registry);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ended.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the original decision driver must progress after exclusion is released");
        sup.sink.flush();
        assert!(
            runner_record(id).await.is_none(),
            "the dead original's registry record must be settled"
        );
        let reservation = sup
            .reserve_spawn(
                id,
                super::super::ResumeKind::Spawn,
                worker_registry::ResumeAuthority::Explicit,
            )
            .await;
        assert!(
            reservation.is_ok(),
            "the qualified dead original must release its occupied slot: {reservation:?}"
        );
        drop(reservation);
        assert!(store
            .replay_from(id, 0)
            .iter()
            .any(|(_, event)| matches!(event,
            Event::AgentMessageChunk { text, .. } if text == "history before registry refusal")));
        let history = store.replay_from(id, 0);
        assert!(!history.iter().any(|(_, event)| {
            matches!(event, Event::SessionContextReset { .. })
                || matches!(event, Event::Stopped { reason } if reason == "runner_control_lost")
        }));
        let diagnostics: Vec<_> = history
            .iter()
            .filter_map(|(_, event)| match event {
                Event::AgentStartupError { message, cause, .. } => Some((message.as_str(), cause)),
                _ => None,
            })
            .collect();
        assert_eq!(
            diagnostics,
            [(
                "ACP connection failed: runner control channel closed",
                &None
            )]
        );
        let diagnostic = loop {
            let frame = frames
                .try_recv()
                .expect("the original diagnostic was published");
            if matches!(frame.event.as_ref(), Event::AgentStartupError { .. }) {
                break frame;
            }
        };
        assert_eq!(diagnostic.worker_generation, Some(original_epoch));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_flock_contention_releases_global_guards_and_rechecks_before_publication() {
        let (_home, _temp) = isolate_home();
        for (supersede, profile_writer, control_report, stopping) in [
            (false, false, false, false),
            (true, false, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, true, true),
        ] {
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            let mut row = crate::session::Instance::new("native contention", "/tmp");
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            storage
                .update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            // Seed first, then capture an actual physically bound profile.
            let storage = Arc::new(crate::session::Storage::open_reference("default").unwrap());
            let (sink, store, mut frames, _db) = channel_sink();
            let supervisor = Supervisor::new(sink.clone());
            let lease = supervisor.test_install_stdio(&row.id).await;
            let client = Arc::clone(&supervisor.workers.lock().await[&row.id].client);
            lease.set_admission(Some(super::super::LaunchAdmission {
                store: storage.clone(),
                generation: row.lifecycle_generation,
                namespace: None,
                native_scope: Some(
                    crate::acp::state::NativeObservationScope::capture(&row, &storage).unwrap(),
                ),
            }));
            let drain = Drain {
                session_id: row.id.clone(),
                identity_only: false,
                sink: Arc::clone(&supervisor.sink),
                workers: Arc::clone(&supervisor.workers),
                next_seqs: Arc::clone(&supervisor.next_seqs),
                incompatible_binaries: Arc::clone(&supervisor.incompatible_binaries),
                lifecycle: Arc::clone(&supervisor.lifecycle),
                process_control: Arc::clone(&supervisor.process_control),
                launcher: Arc::clone(&supervisor.launcher),
                notify: Arc::clone(&supervisor.worker_notify),
                startup_failures: Arc::clone(&supervisor.startup_failures),
                rate_limit_wake: Arc::clone(&supervisor.rate_limit_wake),
                pending_context_resets: Arc::clone(&supervisor.pending_context_resets),
                context_reset: None,
                respawned_in_place: Arc::clone(&supervisor.respawned_in_place),
                recovery: None,
            };
            let native = if profile_writer {
                crate::session::acquire_storage_flock(
                    storage.sessions_path().parent().unwrap(),
                    crate::session::STORAGE_LOCK_FILENAME,
                )
                .unwrap()
            } else {
                storage.acquire_instance_lifecycle_lock(&row.id).unwrap()
            };
            let mut event = Event::PromptRuntimeError {
                message: "retain this completed outcome exactly once".into(),
                evidence: None,
                native_subject: None,
            };
            let publishing = async {
                if control_report {
                    drain
                        .report_control_loss(
                            &lease,
                            &client,
                            ControlLoss {
                                turn_in_flight: true,
                                io_error: None,
                                proxied: false,
                            },
                        )
                        .await;
                    None
                } else {
                    Some(drain.publish_owned(&lease, &mut event, None).await)
                }
            };
            tokio::pin!(publishing);
            assert!(futures_util::poll!(&mut publishing).is_pending());
            assert!(supervisor.workers.try_lock().is_ok());
            assert!(supervisor.lifecycle.try_lock().is_ok());
            assert!(
                supervisor.capture_retirement(&row.id).is_ok(),
                "native-flock owners must still be able to capture lifecycle custody"
            );
            assert!(!supervisor.next_seqs.lock().unwrap().contains_key(&row.id));
            assert!(store.replay_from(&row.id, 0).is_empty());
            if supersede {
                storage
                    .update(|rows, _| {
                        rows.iter_mut()
                            .find(|current| current.id == row.id)
                            .unwrap()
                            .lifecycle_generation += 1;
                        Ok(())
                    })
                    .unwrap();
            }
            if stopping {
                let mut workers = supervisor.workers.lock().await;
                let decision =
                    lock_recover(&supervisor.lifecycle).begin_stop(&row.id, "user_stopped", false);
                let crate::acp::runner_lifecycle::StopDecision::TearDown {
                    lease: stopping_lease,
                    identity,
                } = decision
                else {
                    panic!("the live worker must enter stopping");
                };
                let handle = workers.remove(&row.id).unwrap();
                super::super::teardown::retain_worker(&stopping_lease, handle, identity);
                assert!(!worker_registry::stop_requested(&row.id));
            }
            drop(native);
            let result = tokio::time::timeout(Duration::from_secs(5), publishing)
                .await
                .unwrap();
            sink.flush();
            if supersede || stopping {
                assert!(control_report || matches!(result, Some(OwnedPublication::Superseded)));
                assert!(!supervisor.next_seqs.lock().unwrap().contains_key(&row.id));
                assert!(store.replay_from(&row.id, 0).is_empty());
                assert!(matches!(
                    frames.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
            } else if control_report {
                let terminal = frames.try_recv().unwrap();
                assert_eq!(terminal.seq, 1);
                assert!(
                    matches!(terminal.event.as_ref(), Event::Stopped { reason } if reason == "runner_control_lost")
                );
                let diagnostic = frames.try_recv().unwrap();
                assert_eq!(diagnostic.seq, 2);
                assert!(matches!(
                    diagnostic.event.as_ref(),
                    Event::AgentStartupError { .. }
                ));
                assert_eq!(store.replay_from(&row.id, 0).len(), 2);
                assert!(matches!(
                    frames.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
            } else {
                assert!(matches!(result, Some(OwnedPublication::Published)));
                let frame = frames.try_recv().unwrap();
                assert_eq!(frame.seq, 1);
                assert!(
                    matches!(frame.event.as_ref(), Event::PromptRuntimeError { message, .. }
                    if message == "retain this completed outcome exactly once")
                );
                assert_eq!(store.replay_from(&row.id, 0).len(), 1);
                assert!(matches!(
                    frames.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_absent_worker_without_retained_custody_cannot_publish() {
        use crate::acp::state::{AcpState, AgentName};
        let (_home, _temp) = isolate_home();
        for stopping in [false, true] {
            let id = if stopping {
                "s-uncaptured-stopping"
            } else {
                "s-uninstalled-running"
            };
            let cache = Arc::new(crate::acp::control_cache::ControlStateCache::new());
            let (sink, store, mut frames, _db) = channel_sink_with_cache(cache.clone());
            cache.get_or_hydrate(id, || {
                (
                    AcpState::new(AcpSessionId(id.into()), AgentName("gemini".into()), None),
                    0,
                )
            });
            let supervisor = Supervisor::new(sink.clone());
            let lease = supervisor.test_install_stdio(id).await;
            let removed = {
                let mut workers = supervisor.workers.lock().await;
                let removed = workers.remove(id).unwrap();
                if stopping {
                    assert!(matches!(
                        lock_recover(&supervisor.lifecycle).begin_stop(id, "user_stopped", false),
                        crate::acp::runner_lifecycle::StopDecision::TearDown { .. }
                    ));
                }
                removed
            };
            removed.drain_task.abort();
            drop(removed);
            assert_eq!(
                lock_recover(&supervisor.lifecycle)
                    .current_lease(id)
                    .as_ref(),
                Some(&lease)
            );
            assert!(!lease.retirement().has_retained_drain());
            let (events, inbound) = mpsc::channel(1);
            events
                .send(Event::AcpSessionAssigned {
                    acp_session_id: "uncaptured-native-sid".into(),
                    connection_ready: false,
                    native_subject: None,
                })
                .await
                .unwrap();
            drop(events);
            let drain = supervisor.start_drain_task(id.into(), lease, inbound, None);
            tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .unwrap()
                .unwrap();
            sink.flush();
            assert!(store.replay_from(id, 0).is_empty());
            assert!(!supervisor.next_seqs.lock().unwrap().contains_key(id));
            assert!(matches!(
                frames.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            let state = cache.get_or_hydrate(id, || panic!("warm state must survive"));
            assert_eq!(state.last_seq, 0);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn superseded_worker_errors_never_allocate_persist_or_fold() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        use crate::session::{
            ErrorEvidenceGeneration, ErrorEvidenceSource, ErrorOperation, OperationErrorEvidence,
            Status,
        };
        let (_home, _temp) = isolate_home();
        let id = "s-evidence-fence";
        let cache = Arc::new(crate::acp::control_cache::ControlStateCache::new());
        let (sink, store, mut frames, _db) = channel_sink_with_cache(cache.clone());
        cache.get_or_hydrate(id, || {
            (
                AcpState::new(AcpSessionId(id.into()), AgentName("gemini".into()), None),
                0,
            )
        });
        let supervisor = Supervisor::new(sink.clone());
        let old = supervisor.test_install_stdio(id).await;
        let error = || Event::PromptRuntimeError {
            message: "operation failed".into(),
            evidence: Some(OperationErrorEvidence::new(
                ErrorEvidenceSource::LocalPromptResult,
                ErrorOperation::Prompt,
            )),
            native_subject: None,
        };
        let (queued, inbound) = mpsc::channel(4);
        queued.send(error()).await.unwrap();
        queued
            .send(Event::Stopped {
                reason: "prompt_failed".into(),
            })
            .await
            .unwrap();
        supervisor.test_remove_worker(id).await;
        let replacement = supervisor.test_install_stdio(id).await;
        assert_ne!(old, replacement);
        let old_drain = supervisor.start_drain_task(id.into(), old.clone(), inbound, None);
        tokio::time::timeout(Duration::from_secs(5), old_drain)
            .await
            .unwrap()
            .unwrap();
        let (closed, inbound) = mpsc::channel(1);
        drop(closed);
        let empty_old_drain = supervisor.start_drain_task(id.into(), old, inbound, None);
        tokio::time::timeout(Duration::from_secs(5), empty_old_drain)
            .await
            .unwrap()
            .unwrap();
        sink.flush();
        assert!(supervisor
            .workers
            .lock()
            .await
            .get(id)
            .unwrap()
            .restart_history
            .is_empty());
        assert!(store.replay_from(id, 0).is_empty());
        assert!(!supervisor.next_seqs.lock().unwrap().contains_key(id));
        assert!(matches!(
            frames.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        let state = cache.get_or_hydrate(id, || panic!("the warm fold must survive"));
        assert_eq!(state.last_seq, 0);
        assert_eq!(state.operation_error, None);
        assert_eq!(supervisor.worker_state(id).await, AcpWorkerState::Running);
        assert!(supervisor.take_startup_failures().is_empty());

        let (events, inbound) = mpsc::channel(4);
        let drain = supervisor.start_drain_task(id.into(), replacement.clone(), inbound, None);
        events
            .send(crate::acp::state::test_support::prompt("explicit request"))
            .await
            .unwrap();
        events.send(error()).await.unwrap();
        events
            .send(Event::Stopped {
                reason: "prompt_failed".into(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = frames.recv().await.unwrap();
                if matches!(&*frame.event, Event::Stopped { reason } if reason == "prompt_failed") {
                    assert_eq!(frame.seq, 3, "stale evidence consumed no sequence");
                    break;
                }
            }
        })
        .await
        .unwrap();
        let state = cache.get_or_hydrate(id, || panic!("fold remains warm"));
        assert_eq!(state.sidebar_status(), Status::Error);
        assert!(!state.turn_active);
        assert_eq!(
            state.operation_error.unwrap().generation,
            Some(ErrorEvidenceGeneration::AcpWorker(replacement.epoch()))
        );
        assert_eq!(store.replay_from(id, 0).len(), 3);
        assert_eq!(supervisor.worker_state(id).await, AcpWorkerState::Running);
        assert!(supervisor
            .workers
            .lock()
            .await
            .get(id)
            .unwrap()
            .restart_history
            .is_empty());
        drain.abort();
        let _ = drain.await;
    }

    /// The session-assigned event retires the degraded notice, so a degraded
    /// worker's drain must publish it after the assignment, never before.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_degraded_worker_reasserts_its_notice_after_each_session_assignment() {
        let (_home, _tmp) = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242);
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone()).with_process_control(control);
        let id = "s-degraded-assigned";
        let socket = worker_registry::socket_path_for(id).unwrap();
        let mut record = worker_record(id, 4242, socket.clone());
        record.degraded = Some("Fake".into());
        let identity = RunnerIdentity::from_record(&record);
        worker_registry::save(&record).unwrap();
        let lease = sup
            .test_install_runner(id, runner_config(socket), Some(identity))
            .await;
        let (tx, rx) = mpsc::channel::<Event>(4);
        let drain = sup.start_drain_task(id.into(), lease, rx, None);
        for sid in ["acp-1", "acp-2"] {
            tx.send(Event::AcpSessionAssigned {
                acp_session_id: sid.into(),
                connection_ready: true,
                native_subject: None,
            })
            .await
            .unwrap();
        }
        let tags = || -> Vec<&'static str> {
            sink.frames
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(_, _, event)| match event {
                    Event::AcpSessionAssigned { .. } => Some("assigned"),
                    Event::SessionNotice { key, .. }
                        if key.as_deref() == Some(crate::acp::state::PROXY_DEGRADED_NOTICE_KEY) =>
                    {
                        Some("degraded")
                    }
                    _ => None,
                })
                .collect()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while tags().len() < 4 && Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        assert_eq!(tags(), ["assigned", "degraded", "assigned", "degraded"]);
        drain.abort();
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
            tx.send(Event::AcpSessionAssigned {
                acp_session_id: "native-context".into(),
                connection_ready: false,
                native_subject: None,
            })
            .await
            .unwrap();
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
    async fn unattested_native_drain_retains_replacement_fencing() {
        use crate::acp::runner_lifecycle::WorkerPhase;

        for key in ["prime-agent", "audit-prime"] {
            let _home = isolate_home();
            let control =
                Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
            let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
            let lifecycle = Arc::clone(&sup.lifecycle);
            control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));
            let id = "native-drop-sweep";
            let mut config = runner_config(worker_registry::socket_path_for(id).unwrap());
            config.agent_key = key.into();
            if key != "prime-agent" {
                config.wrapper_substitution = Some((key.into(), "prime-agent".into()));
            }
            let lease = sup.test_install_runner(id, config, None).await;
            let (tx, rx) = mpsc::channel(4);
            let drain = sup.start_drain_task(id.into(), lease, rx, None);
            tx.send(Event::Stopped {
                reason: "rate_limited".into(),
            })
            .await
            .unwrap();
            drop(tx);
            tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                control.releases(),
                [(id.into(), Some(WorkerPhase::Stopping))]
            );
            let mut lifecycle = lock_recover(&sup.lifecycle);
            assert!(matches!(
                lifecycle.admit(id, crate::acp::runner_lifecycle::ResumeKind::Spawn),
                Err(crate::acp::runner_lifecycle::AdmitError::TeardownPending)
            ));
            assert_eq!(lifecycle.occupied_slots(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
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
        let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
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
        // The route disappears after approval, before the post-backoff recheck.
        std::fs::remove_file(worker_registry::record_path(id).unwrap()).unwrap();
        tokio::time::advance(RESPAWN_BACKOFF).await;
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
                    restart_decision(&sup.workers, &sup.lifecycle, "s-1", &first_lease).await,
                    RestartDecision::Respawn(_)
                ),
                "decision #{i} should be Respawn",
            );
        }
        assert!(matches!(
            restart_decision(&sup.workers, &sup.lifecycle, "s-1", &first_lease).await,
            RestartDecision::BudgetBurned
        ));
        let decision =
            restart_decision(&sup.workers, &sup.lifecycle, "s-stop", &stopped_lease).await;
        assert!(
            matches!(decision, RestartDecision::Fenced),
            "missing ownership is not a user-stop receipt: {decision:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_model_config_pick_reaches_the_respawn_config() {
        let (_home, tmp) = isolate_home();
        let sup = Supervisor::new(VecSink::new());
        let socket = tmp.path().join("pick.sock");
        worker_registry::save(&worker_record("s-pick", std::process::id(), socket.clone()))
            .unwrap();
        let lease = sup
            .test_install_runner("s-pick", runner_config(socket), None)
            .await;

        sup.refresh_cached_model_config("s-pick", "ultracode", "on")
            .await;

        let RestartDecision::Respawn(config) =
            restart_decision(&sup.workers, &sup.lifecycle, "s-pick", &lease).await
        else {
            panic!("a runner worker respawns");
        };
        assert_eq!(
            config
                .default_model_config
                .get("ultracode")
                .map(String::as_str),
            Some("on")
        );
    }

    /// An `Attached` worker (reattached to a runner a previous daemon owned)
    /// has no spawn config to respawn from. A crash after the session was
    /// established must hand the session to the reconciler rather than park it
    /// behind the crash-loop banner. A missing record permits the existing
    /// non-destructive park, but is not a user-stop receipt.
    #[tokio::test]
    #[serial_test::serial]
    async fn drain_rearms_an_attached_crash_for_the_reconciler() {
        // (session, registry record saved, handed to the reconciler)
        for (id, registry_saved, expect_rearm) in [
            ("s-attach-rearm", true, true),
            ("s-attach-user-stop", false, false),
        ] {
            let (_home, tmp) = isolate_home();
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            if registry_saved {
                // Only the readable original record permits management reattachment.
                worker_registry::save(&worker_record(
                    id,
                    std::process::id(),
                    tmp.path().join("attach.sock"),
                ))
                .unwrap();
            }
            let (client, _client_tx) = crate::acp::acp_client::AcpClient::fake_for_test(
                crate::acp::state::AcpSessionId(id.into()),
            );
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(16);
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            inbound_tx
                .send(Event::AcpSessionAssigned {
                    acp_session_id: "acp-1".into(),
                    connection_ready: false,
                    native_subject: None,
                })
                .await
                .unwrap();
            inbound_tx
                .send(Event::startup_error(
                    "ACP connection failed: native binary failed to launch",
                ))
                .await
                .unwrap();
            drop(inbound_tx);
            tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .expect("drain task should exit within 2s of inbound close")
                .unwrap();

            assert!(
                !sup.workers.lock().await.contains_key(id),
                "{id}: the closed management handle is parked without a destructive claim"
            );
            assert_eq!(
                sup.take_startup_failures(),
                if expect_rearm {
                    vec![(id.to_string(), super::super::StartupFailure::Retry)]
                } else {
                    Vec::new()
                },
                "{id}: only a registry-backed attached crash re-arms"
            );
            let banner_published = sink.frames.lock().unwrap().iter().any(|(_, _, ev)| {
                matches!(ev, Event::AgentStartupError { message, .. } if message.contains("crashed more than"))
            });
            assert!(
                !banner_published,
                "{id}: the crash-loop banner must not be published for an attached worker"
            );
            assert_eq!(
                stopped_reasons(&sink, id)
                    .iter()
                    .filter(|r| *r == "user_stopped")
                    .count(),
                0,
                "{id}: no typed user-stop receipt was supplied"
            );
        }
    }

    /// A runner stopped on purpose closes its connection with an error that is
    /// not a startup failure, before or after the session is assigned. A marker
    /// naming another generation belongs to a different runner, so its error passes.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_deliberate_restart_publishes_no_startup_error() {
        // (name, session assigned first, marker generation, error is a deliberate close)
        let cases = [
            ("after assignment", true, 4, true),
            ("before assignment", false, 4, true),
            ("marker for another runner", false, 3, false),
        ];
        for (name, assigned, marker, deliberate) in cases {
            let (_home, tmp) = isolate_home();
            let id = "s-deliberate";
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            worker_registry::save(
                &worker_record(id, std::process::id(), tmp.path().join("attach.sock"))
                    .with_generation(4),
            )
            .unwrap();
            worker_registry::mark_restart_pending(id, marker).unwrap();
            let (client, _client_tx) = crate::acp::acp_client::AcpClient::fake_for_test(
                crate::acp::state::AcpSessionId(id.into()),
            );
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(16);
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            if assigned {
                inbound_tx
                    .send(Event::AcpSessionAssigned {
                        acp_session_id: "acp-1".into(),
                        connection_ready: false,
                        native_subject: None,
                    })
                    .await
                    .unwrap();
            }
            inbound_tx
                .send(Event::startup_error(
                    "ACP connection failed: agent transport closed",
                ))
                .await
                .unwrap();
            drop(inbound_tx);
            tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .expect("drain task should exit within 2s of inbound close")
                .unwrap();

            let published = sink
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, _, ev)| matches!(ev, Event::AgentStartupError { .. }))
                .count();
            assert_eq!(published, usize::from(!deliberate), "{name}: published");
        }
    }

    /// A runner whose proxied agent is gone loses its integration; a plain
    /// agent, or a runner the daemon is restarting on purpose, fails as before.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_lost_proxied_runner_reports_the_integration_not_a_startup_error() {
        // (name, proxied, restart pending, expect proxy_exited)
        let cases = [
            ("proxied", true, false, true),
            ("plain agent", false, false, false),
            ("deliberate restart", true, true, false),
        ];
        for (name, proxied, restarting, proxy_exited) in cases {
            let (_home, tmp) = isolate_home();
            let id = "s-proxy-lost";
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            worker_registry::save(
                &worker_record(id, std::process::id(), tmp.path().join("attach.sock"))
                    .with_generation(4),
            )
            .unwrap();
            if restarting {
                worker_registry::mark_restart_pending(id, 4).unwrap();
            }
            let (client, _client_tx) = AcpClient::fake_for_test(AcpSessionId(id.into()));
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            let client = Arc::clone(&sup.workers.lock().await.get(id).unwrap().client);
            recovery_test_drain(&sup, id)
                .report_control_loss(
                    &lease,
                    &client,
                    ControlLoss {
                        io_error: None,
                        turn_in_flight: false,
                        proxied,
                    },
                )
                .await;
            let frames = sink.frames.lock().unwrap();
            let lost = frames.iter().any(|(_, _, ev)| {
                matches!(
                    ev,
                    Event::IntegrationLost {
                        reason: IntegrationLostReason::ProxyExited
                    }
                )
            });
            let startup = frames
                .iter()
                .any(|(_, _, ev)| matches!(ev, Event::AgentStartupError { .. }));
            assert_eq!((lost, startup), (proxy_exited, !proxy_exited), "{name}");
        }
    }

    /// A worker that goes away with no respawn behind it takes its
    /// background-agent tailers with it, so the drain's terminal arms must
    /// detach whatever the log still shows running: otherwise the panel keeps
    /// the sub-agent `Running` and `has_active_background_agent` holds the
    /// sidebar dot lit past the `Stopped` this same arm publishes (#4001).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_terminal_drain_arm_detaches_the_workers_background_agents() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName, BackgroundAgentStatus};

        let id = "s-drain-detach";
        let (_home, _tmp) = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        sink.publish(
            id,
            1,
            &Event::BackgroundAgentLaunched {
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
        sink.publish(
            id,
            2,
            &Event::SubagentUpdated {
                subagent: crate::acp::state::SubagentRecord {
                    session_id: "child".into(),
                    parent_session_id: "root".into(),
                    parent_tool_call_id: Some("msg-1".into()),
                    title: None,
                    description: None,
                    state: crate::acp::state::SubagentState::Running,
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
        let sup = Supervisor::new(sink);
        sup.hydrate_seqs(store.all_session_seqs());
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        // No registry record: `restart_decision` reads that as the user
        // stopping the runner externally and drops the handle without a
        // respawn, which is the arm under test.
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(16);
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
        for (seq, event) in store.replay_from(id, 0) {
            state.apply_event(seq, event).unwrap();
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

    #[tokio::test]
    async fn drain_drops_the_handle_without_respawn_on_terminal_signals() {
        // (session, events, crash message expected, handed to the reconciler)
        let rate_limited = vec![Event::Stopped {
            reason: "rate_limited".into(),
        }];
        let startup_error =
            Event::startup_error("ACP connection failed: native binary failed to launch");
        let established = Event::AcpSessionAssigned {
            acp_session_id: "acp-1".into(),
            connection_ready: false,
            native_subject: None,
        };
        let cases = [
            ("s-rl", rate_limited, false, false),
            ("s-startup", vec![startup_error.clone()], false, true),
            ("s-crash", vec![established, startup_error], true, false),
        ];
        for (id, events, expect_crash_message, startup_failure) in cases {
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(16);
            let lease = sup.test_install_stdio(id).await;
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            for event in &events {
                inbound_tx.send(event.clone()).await.unwrap();
            }
            drop(inbound_tx);
            tokio::time::timeout(Duration::from_secs(2), drain)
                .await
                .expect("drain task should exit within 2s of inbound close")
                .unwrap();

            assert!(!sup.workers.lock().await.contains_key(id), "{id}");
            assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent, "{id}");
            let expected_failures = if startup_failure {
                vec![(id.to_string(), super::super::StartupFailure::Retry)]
            } else {
                Vec::new()
            };
            assert_eq!(sup.take_startup_failures(), expected_failures, "{id}");
            // The drain has ended, so nothing else can signal: a pending wake is this end's.
            let woke = tokio::time::timeout(Duration::from_millis(50), sup.rate_limit_parked())
                .await
                .is_ok();
            assert_eq!(
                woke,
                id == "s-rl",
                "{id}: only a rate-limited end wakes the reconciler"
            );
            let published: Vec<Event> = sink
                .frames
                .lock()
                .unwrap()
                .iter()
                .map(|(_, _, ev)| ev.clone())
                .collect();
            assert_eq!(
                published.len(),
                events.len() + usize::from(expect_crash_message),
                "{id}: the stream's events plus at most the crash message: {published:?}"
            );
            for event in &events {
                assert!(
                    published
                        .iter()
                        .any(|p| format!("{p:?}") == format!("{event:?}")),
                    "{id}: {event:?} must reach the sink"
                );
            }
            let crash_messages = published
                .iter()
                .filter(|ev| {
                    matches!(ev, Event::AgentStartupError { message, .. } if message.contains("crashed more than"))
                })
                .count();
            assert_eq!(crash_messages, usize::from(expect_crash_message), "{id}");
        }
    }

    /// A runner drops its control channel when a frame write takes over 2 s,
    /// so a stalled save must not stop the drain reading the next frames.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_event_save_does_not_stop_the_drain_reading_frames() {
        let (sink, store, _rx, tmp) = channel_sink();
        let sup = Supervisor::new(Arc::clone(&sink));
        let id = "s-stalled-save";
        let lease = sup.test_install_stdio(id).await;
        let blocker = rusqlite::Connection::open(tmp.path().join("acp.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(64);
        let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
        let frames = 256;
        let sent = tokio::time::timeout(Duration::from_secs(2), async {
            for _ in 0..frames {
                inbound_tx.send(Event::ThinkingStarted).await.unwrap();
            }
        })
        .await;
        blocker.execute_batch("COMMIT").unwrap();
        sent.expect("the drain must keep reading frames while a save is stalled");

        // Closing the stream lets the drain take every frame before the flush.
        drop(inbound_tx);
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("drain must end once its stream closes")
            .unwrap();
        sink.flush();
        let stored: Vec<u64> = store
            .replay_from(id, 0)
            .into_iter()
            .filter(|(_, event)| matches!(event, Event::ThinkingStarted))
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(
            stored,
            (1..=frames).collect::<Vec<u64>>(),
            "every frame is stored once, in order"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_context_ack_does_not_publish_later_native_assignments() {
        let (_home, _temp) = isolate_home();
        let id = "s-reset-ack-failure";
        let sink = VecSink::new();
        let supervisor = Supervisor::new(sink.clone());
        let lease = supervisor.test_install_stdio(id).await;
        let (sender, inbound) = mpsc::channel(4);
        let drain = supervisor.start_drain_task(
            id.into(),
            lease,
            inbound,
            Some(PendingContextReset {
                profile: "default".into(),
                reason: "native content changed".into(),
                transactions: vec!["missing-slot".into()],
            }),
        );
        for sid in ["first", "second"] {
            sender
                .send(Event::AcpSessionAssigned {
                    acp_session_id: sid.into(),
                    connection_ready: false,
                    native_subject: None,
                })
                .await
                .unwrap();
        }
        drop(sender);
        tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .unwrap()
            .unwrap();
        {
            let events = sink.frames.lock().unwrap();
            assert!(events
                .iter()
                .any(|(_, _, event)| matches!(event, Event::SessionContextReset { .. })));
            assert!(events.iter().any(|(_, _, event)| matches!(event, Event::AgentStartupError { message, .. } if message.contains("Could not commit the isolated native context"))));
            assert!(!events
                .iter()
                .any(|(_, _, event)| matches!(event, Event::AcpSessionAssigned { .. })));
        }
        assert_eq!(
            supervisor.take_startup_failures(),
            vec![(id.to_string(), super::super::StartupFailure::Retry)]
        );
        assert!(!supervisor.workers.lock().await.contains_key(id));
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
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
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
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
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

    /// A stop recorded while a failed respawn waits for `workers` still
    /// retires both runners and releases the scope before the settle.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_while_a_failed_respawn_waits_for_workers_releases_the_scope() {
        use crate::acp::runner_lifecycle::{StopDecision, WorkerPhase};

        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let gate = Gate::default();
        let failing = Arc::new(tokio::sync::Notify::new());
        let launcher: Launcher = {
            let (entered, open) = (Arc::clone(&gate.entered), Arc::clone(&gate.open));
            let failing = Arc::clone(&failing);
            Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
                let (entered, open) = (Arc::clone(&entered), Arc::clone(&open));
                let failing = Arc::clone(&failing);
                Box::pin(async move {
                    let lease = config
                        .launch_lease
                        .as_ref()
                        .expect("supervisor retains its producer lease");
                    lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                    assert!(lease.record_runner(attested_test_identity(4343, config.generation)));
                    entered.notify_one();
                    open.notified().await;
                    save_attested_test_record(&id.0, 4343, config.generation);
                    failing.notify_one();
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
        let lifecycle = Arc::clone(&sup.lifecycle);
        control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));
        save_attested_test_record("s-respfail", 4242, 0);
        let socket = worker_registry::socket_path_for("s-respfail").unwrap();
        let lease = sup
            .test_install_runner(
                "s-respfail",
                runner_config(socket),
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
        let drain = sup.start_drain_task("s-respfail".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("the replacement records its proof before parking");
        let workers = sup.workers.lock().await;
        gate.open.notify_one();
        // The drain has no await between the failed launch and `workers`,
        // so on this single-threaded runtime it is parked on the held lock.
        tokio::time::timeout(Duration::from_secs(5), failing.notified())
            .await
            .expect("the failed replacement reaches the held workers gate");
        // What `shutdown` does under the `workers` lock it holds.
        assert!(matches!(
            lock_recover(&sup.lifecycle).begin_stop("s-respfail", "idle_auto_stop", false),
            StopDecision::CancelRequested
        ));
        drop(workers);

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        assert_eq!(
            control.releases(),
            [("s-respfail".to_string(), Some(WorkerPhase::Stopping))],
            "the scope is released once, before the settle admits a new start"
        );
        let signals = control.signals();
        assert!(
            signals.contains(&(4343, "TERM")) && signals.contains(&(4242, "TERM")),
            "both the failed replacement and the runner it replaced are retired: {signals:?}"
        );
        assert_eq!(
            stopped_reasons(&sink, "s-respfail"),
            ["idle_auto_stop"],
            "the stop owns the outcome, not the launch error"
        );
        assert_eq!(sup.worker_state("s-respfail").await, AcpWorkerState::Absent);
    }

    /// A stop arriving after a failed respawn began its own teardown gets
    /// `AlreadyStopping`; the teardown still releases the scope before the settle.
    #[tokio::test(start_paused = true)]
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
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
        let drain = sup.start_drain_task("s-late-respawn".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        // Paused time only advances once this task idles, so the teardown
        // waits out its grace until the replacement exits below.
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
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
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

    /// A crash respawn parks a sandboxed Session whose container is known gone, and goes
    /// ahead when the runtime can't say: an error, or a probe slower than the backoff.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_crash_respawn_parks_only_when_the_sandbox_container_is_gone() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_home, tmp) = isolate_home();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker
        })
        .unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let root = tmp.path().display();
        // `alive` is the container; a slow probe blocks until it is killed.
        std::fs::write(
            bin.join("docker"),
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in \"container inspect\")\n\
                 case \"$(cat {root}/mode)\" in\n\
                 unreachable) echo 'Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?' >&2; exit 1 ;;\n\
                 slow) echo $$ > {root}/slow.pid; while :; do sleep 0.05; done ;;\n\
                 esac\n\
                 [ -e {root}/alive ] && exit 0\n\
                 echo \"Error: No such container: $3\" >&2; exit 1 ;;\nesac\nexit 0\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(bin.join("docker"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let _path = crate::session::test_support::path_prepended(&bin);
        // (mode, container alive after the crash, parks)
        for (mode, alive, parks) in [
            ("gone", false, true),
            ("present", true, false),
            ("unreachable", false, false),
            ("slow", false, false),
        ] {
            let id = format!("s-container-{mode}");
            std::fs::write(tmp.path().join("mode"), mode).unwrap();
            // The container exists while the worker runs.
            std::fs::write(tmp.path().join("alive"), "").unwrap();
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
                        assert!(
                            lease.record_runner(attested_test_identity(4343, config.generation))
                        );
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
            save_attested_test_record(&id, 4242, 0);
            let socket = worker_registry::socket_path_for(&id).unwrap();
            let mut config = runner_config(socket);
            config.sandbox_info = Some(sandbox_info());
            let lease = sup
                .test_install_runner(&id, config, Some(attested_test_identity(4242, 0)))
                .await;
            let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
            let drain = sup.start_drain_task(id.clone(), lease, inbound_rx, None);
            if !alive {
                std::fs::remove_file(tmp.path().join("alive")).unwrap();
            }
            drop(inbound_tx);
            if mode == "slow" {
                tokio::time::timeout(Duration::from_secs(5), launched.notified())
                    .await
                    .expect("a slow probe must not hold back the respawn");
                // The cap kills the blocked inspect rather than leaving it to its own timeout.
                let pid: i32 = std::fs::read_to_string(tmp.path().join("slow.pid"))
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
            tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .expect("drain task must finish")
                .unwrap();

            assert_eq!(
                launches.load(Ordering::SeqCst),
                usize::from(!parks),
                "{mode}"
            );
            let typed: Vec<String> = sink
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(_, _, event)| match event {
                    Event::AgentStartupError {
                        message,
                        cause: Some(StartupCause::ContainerMissing),
                        ..
                    } => Some(message.clone()),
                    _ => None,
                })
                .collect();
            let expected: &[&str] = if parks {
                &["This Session's sandbox container is gone. Recreate it or start a new Session and container."]
            } else {
                &[]
            };
            assert_eq!(typed, expected, "{mode}");
            assert_eq!(
                sup.worker_state(&id).await,
                AcpWorkerState::Absent,
                "{mode}"
            );
        }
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
            let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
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

    /// An archive or trash that lands while the `before_session` hook runs reaches no launcher.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_dismissed_during_the_hook_launches_nothing() {
        type Dismiss = fn(&mut Vec<crate::session::Instance>);
        let cases: [(&str, &str, Dismiss); 2] = [
            ("s-hook-archived", "session_archived", |rows| {
                rows[0].archive()
            }),
            ("s-hook-trashed", "session_trashed", |rows| rows[0].trash()),
        ];
        for (id, reason, dismiss) in cases {
            let (_home, temp) = isolate_home();
            let entered = temp.path().join("hook-entered");
            let release = temp.path().join("hook-release");
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::create_dir_all(&app_dir).unwrap();
            std::fs::write(
                app_dir.join("config.toml"),
                format!(
                    "[host_hooks]\nbefore_session = \"touch {entered}; while [ ! -e {release} ]; do sleep 0.02; done\"\n",
                    entered = entered.display(),
                    release = release.display(),
                ),
            )
            .unwrap();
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
            save_attested_test_record(id, 4242, 0);
            let socket = worker_registry::socket_path_for(id).unwrap();
            let mut config = runner_config(socket);
            config.source_profile = Some(profile);
            let lease = sup
                .test_install_runner(id, config, Some(attested_test_identity(4242, 0)))
                .await;
            let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
            let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
            drop(inbound_tx);

            tokio::time::timeout(Duration::from_secs(5), async {
                while !entered.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("hook must start");
            storage
                .update(|rows, _| {
                    dismiss(rows);
                    Ok(())
                })
                .unwrap();
            std::fs::write(&release, "").unwrap();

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
            assert!(storage.load().unwrap()[0].ensure_startable().is_err());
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
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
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

    /// A trash that lands before the launcher fails reports the dismissal and retires the
    /// predecessor, not a launch error.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_respawn_after_a_trash_reports_the_dismissal() {
        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242);
        let gate = Gate::default();
        let launcher: Launcher = {
            let entered = Arc::clone(&gate.entered);
            let open = Arc::clone(&gate.open);
            Arc::new(move |_: SpawnConfig, _: AcpSessionId| {
                let entered = Arc::clone(&entered);
                let open = Arc::clone(&open);
                Box::pin(async move {
                    entered.notify_one();
                    open.notified().await;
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
        let (storage, profile) = seed_row("s-trash-failed");
        save_attested_test_record("s-trash-failed", 4242, 0);
        let socket = worker_registry::socket_path_for("s-trash-failed").unwrap();
        let mut config = runner_config(socket);
        config.source_profile = Some(profile);
        let lease = sup
            .test_install_runner(
                "s-trash-failed",
                config,
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
        let drain = sup.start_drain_task("s-trash-failed".into(), lease, inbound_rx, None);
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
        control.exit(4242);

        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain task must finish")
            .unwrap();
        assert_eq!(
            stopped_reasons(&sink, "s-trash-failed"),
            ["session_trashed".to_string()]
        );
        assert_eq!(
            sup.worker_state("s-trash-failed").await,
            AcpWorkerState::Absent
        );
    }

    /// The reconciler reads this flag to remind the agent its `Monitor` died.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_installed_crash_respawn_is_flagged_for_the_reconciler() {
        let _home = isolate_home();
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let gate = Gate::default();
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(gated_launcher(&gate, 4343)),
        );
        save_record("s-crash", 4242, 0);
        let socket = worker_registry::socket_path_for("s-crash").unwrap();
        let lease = sup
            .test_install_runner(
                "s-crash",
                runner_config(socket),
                Some(RunnerIdentity::unattested(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
        let _drain = sup.start_drain_task("s-crash".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        gate.entered.notified().await;
        assert!(sup.take_respawned_in_place().is_empty());
        gate.open.notify_one();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut flagged = Vec::new();
        while flagged.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "respawn was not flagged"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            flagged = sup.take_respawned_in_place();
        }
        assert_eq!(flagged, vec!["s-crash".to_string()]);
        sup.shutdown("s-crash").await.expect("shutdown");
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

        Drain::<VecSink>::refresh_launch_env("s-withdraw", &mut config, Default::default()).await;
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
    async fn respawn_forwards_a_workspace_launch_repo_project_mcp_servers() {
        let (_home, temp) = isolate_home();
        let _env = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let repo = temp.path().join("repo");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            repo.join(".mcp.json"),
            r#"{ "mcpServers": { "project-only": { "command": "pl" } } }"#,
        )
        .unwrap();
        let servers = crate::session::mcp::project_mcp::load_project_mcp_servers(&repo).unwrap();
        let hash = crate::session::mcp::project_mcp::fingerprint(&servers);
        crate::session::config::repo_config::trust_repo(&repo, None, Some(&hash)).unwrap();

        let mut config = runner_config(worker_registry::socket_path_for("s-ws-mcp").unwrap());
        config.cwd = workspace;
        config.config_path = repo;
        config.base_host_environment = vec![("HOME".into(), temp.path().display().to_string())];
        config.host_environment = config.base_host_environment.clone();

        Drain::<VecSink>::refresh_launch_env("s-ws-mcp", &mut config, Default::default()).await;

        let forwarded = serde_json::to_value(&config.mcp_servers).unwrap();
        assert!(
            forwarded
                .as_array()
                .unwrap()
                .iter()
                .any(|server| server["name"] == "project-only"),
            "{forwarded}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_discovers_declared_codex_wrapper_store_on_host_only() {
        let (_home, _temp, account) = codex_wrapper_fixture();
        // A sandbox applies no override, so it must not read the base store.
        for (sandboxed, expected) in [(false, vec!["account"]), (true, vec![])] {
            let mut config =
                runner_config(worker_registry::socket_path_for("s-codex-wrapper").unwrap());
            config.agent_key = "work-codex".into();
            config.tool = "work-codex".into();
            config.wrapper_substitution = Some(("work-codex".into(), "codex".into()));
            config.sandbox_info = sandboxed.then(sandbox_info);

            Drain::<VecSink>::refresh_launch_env(
                "s-codex-wrapper",
                &mut config,
                Default::default(),
            )
            .await;

            let names: Vec<_> = config
                .mcp_servers
                .iter()
                .map(|server| match server {
                    agent_client_protocol::v1::schema::McpServer::Stdio(server) => {
                        server.name.as_str()
                    }
                    _ => "unknown",
                })
                .collect();
            assert_eq!(names, expected, "sandboxed={sandboxed}");
            assert_eq!(
                config
                    .host_environment
                    .iter()
                    .find(|(key, _)| key == "CODEX_HOME")
                    .map(|(_, value)| value.as_str()),
                (!sandboxed)
                    .then(|| account.join(".codex-work"))
                    .as_deref()
                    .and_then(|p| p.to_str()),
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_runs_the_rewrite_hook_with_the_sandbox_mounts() {
        use crate::acp::mcp_rewrite::test_support::{
            outside_main_mount, workspace_info, RecordingRewriter, SlotGuard, OUTSIDE_MAIN,
        };
        use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};
        use agent_client_protocol::v1::schema::McpServer;
        use std::path::Path;

        let (_home, temp) = isolate_home();
        let rewriter = RecordingRewriter::returning(vec![ProjectMcpServer {
            name: "rewritten".into(),
            transport: ProjectMcpTransport::Stdio {
                command: "gateway".into(),
                args: Vec::new(),
                env: Default::default(),
            },
        }]);
        let _slot = SlotGuard::install(rewriter.clone());

        let mut config = runner_config(worker_registry::socket_path_for("s-hook").unwrap());
        config.cwd = temp.path().to_path_buf();
        config.sandbox_info = Some(crate::session::SandboxInfo {
            enabled: true,
            container_id: None,
            image: "aoe-sandbox:test".into(),
            container_name: "aoe-sandbox-hook".into(),
            extra_env: None,
            custom_instruction: None,
            container_workdir: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            provider: None,
        });
        config.workspace_info = Some(workspace_info(
            temp.path(),
            &[("alpha", Path::new(OUTSIDE_MAIN))],
        ));
        Drain::<VecSink>::refresh_launch_env("s-hook", &mut config, Default::default()).await;

        let sandboxes = rewriter.sandboxes.lock().unwrap();
        let [Some(sandbox)] = sandboxes.as_slice() else {
            panic!("one sandboxed call expected: {sandboxes:?}");
        };
        assert!(
            sandbox.mounts.contains(&outside_main_mount()),
            "respawn reports the workspace mounts: {sandbox:?}"
        );
        assert!(matches!(
            config.mcp_servers.as_slice(),
            [McpServer::Stdio(server)] if server.name == "rewritten"
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_reinjects_plugin_served_servers() {
        use crate::acp::mcp_rewrite::test_support::SlotGuard;
        use crate::plugin::mcp_serve::test_support::{names, ServingRewriter};
        use crate::server::daemon_endpoint::{test_support::EndpointGuard, DaemonEndpoint};
        use crate::server::session_credential::McpSessionSecret;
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
            secret: secret.clone(),
        });

        let mut config = runner_config(worker_registry::socket_path_for("s-plugin").unwrap());
        config.cwd = temp.path().to_path_buf();
        Drain::<VecSink>::refresh_launch_env("s-plugin", &mut config, Default::default()).await;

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

        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let (config_tx, mut config_rx) = mpsc::unbounded_channel();
        let held_senders: Arc<std::sync::Mutex<Vec<mpsc::Sender<Event>>>> = Default::default();
        let launcher_senders = Arc::clone(&held_senders);
        let launcher: Launcher = Arc::new(move |config, session_id| {
            let config_tx = config_tx.clone();
            let senders = Arc::clone(&launcher_senders);
            Box::pin(async move {
                save_record(&session_id.0, 4343, config.generation);
                config_tx.send(config).unwrap();
                let (client, tx) = crate::acp::acp_client::AcpClient::fake_for_test(session_id);
                senders.lock().unwrap().push(tx);
                Ok(client.with_runner_pid(4343))
            })
        });
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control)
                .with_launcher(launcher),
        );
        save_record("s-store", 4242, 0);
        let socket = worker_registry::socket_path_for("s-store").unwrap();
        let mut config = runner_config(socket);
        config.claude_store_pin = Some(crate::session::capture::ClaudeStorePin {
            store: selected.clone(),
            exported_default_store: None,
        });
        config.host_environment = vec![("CLAUDE_CONFIG_DIR".into(), "stale".into())];
        config.base_host_environment = vec![("HOME".into(), temp.path().display().to_string())];
        let lease = sup
            .test_install_runner("s-store", config, Some(RunnerIdentity::unattested(4242, 0)))
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
        let drain = sup.start_drain_task("s-store".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        let launched = tokio::time::timeout(Duration::from_secs(5), config_rx.recv())
            .await
            .expect("respawn should launch")
            .expect("launcher should capture config");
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

        sup.shutdown("s-store").await.expect("shutdown");
        held_senders.lock().unwrap().clear();
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain should stop")
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn respawn_reapplies_declared_config_dir_over_a_hook_value() {
        let (_home, temp) = isolate_home();
        let declared = temp.path().join("declared");
        std::fs::create_dir_all(&declared).unwrap();
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("config.toml"),
            format!(
                "[host_hooks]\nbefore_session = \"printf 'CLAUDE_CONFIG_DIR={}\\n'\"\n\
                 [session.agent_config_dir]\nclaude = \"{}\"\n",
                temp.path().join("hook").display(),
                declared.display()
            ),
        )
        .unwrap();

        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let (config_tx, mut config_rx) = mpsc::unbounded_channel();
        let held_senders: Arc<std::sync::Mutex<Vec<mpsc::Sender<Event>>>> = Default::default();
        let launcher_senders = Arc::clone(&held_senders);
        let launcher: Launcher = Arc::new(move |config, session_id| {
            let config_tx = config_tx.clone();
            let senders = Arc::clone(&launcher_senders);
            Box::pin(async move {
                save_record(&session_id.0, 4343, config.generation);
                config_tx.send(config).unwrap();
                let (client, tx) = crate::acp::acp_client::AcpClient::fake_for_test(session_id);
                senders.lock().unwrap().push(tx);
                Ok(client.with_runner_pid(4343))
            })
        });
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control)
                .with_launcher(launcher),
        );
        save_record("s-declared", 4242, 0);
        let socket = worker_registry::socket_path_for("s-declared").unwrap();
        let mut config = runner_config(socket);
        config.agent_key = "claude".into();
        config.tool = "claude".into();
        config.base_host_environment = vec![("HOME".into(), temp.path().display().to_string())];
        let lease = sup
            .test_install_runner(
                "s-declared",
                config,
                Some(RunnerIdentity::unattested(4242, 0)),
            )
            .await;
        let (inbound_tx, inbound_rx) = mpsc::channel::<Event>(4);
        let drain = sup.start_drain_task("s-declared".into(), lease, inbound_rx, None);
        drop(inbound_tx);

        let launched = tokio::time::timeout(Duration::from_secs(5), config_rx.recv())
            .await
            .expect("respawn should launch")
            .expect("launcher should capture config");
        assert_eq!(
            launched
                .host_environment
                .iter()
                .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
                .map(|(_, value)| value.as_str()),
            declared.to_str()
        );

        sup.shutdown("s-declared").await.expect("shutdown");
        held_senders.lock().unwrap().clear();
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("drain should stop")
            .unwrap();
    }

    /// Losing only the control channel of a live runner mid-turn reattaches
    /// that runner and lets its turn finish, through a stalled attempt, a
    /// resume replaying more updates than the event channel holds, a second
    /// loss and a silence past the resume-idle grace. A dead runner, an
    /// undecodable frame or a stop keeps the replacement or stop path.
    #[tokio::test]
    #[serial_test::serial]
    async fn control_channel_loss_reattaches_only_a_verified_live_runner() {
        for case in [
            ControlLossCase::LiveRunner,
            ControlLossCase::DeadRunner,
            ControlLossCase::Undecodable,
            ControlLossCase::Stopped,
        ] {
            control_channel_loss_case(case).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn live_recovery_resume_refusal_exhausts_attempts_and_reports_the_turn() {
        control_channel_loss_case(ControlLossCase::RefusedResume).await;
    }

    /// A completion claimed and queued behind a full event channel when the
    /// control channel closes still ends the turn once if recovery is
    /// unavailable: no `runner_control_lost` follows its `prompt_complete`.
    #[tokio::test]
    #[serial_test::serial]
    async fn unrecoverable_loss_after_a_queued_completion_publishes_one_terminal() {
        use crate::acp::control_protocol::{self, ControlBody, PromptOutcome};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt as _;
        use tokio::sync::oneshot;

        let (_home, tmp) = isolate_home();
        let id = "s-queued-completion-loss";
        let native = "native-queued-completion";
        let socket = tmp.path().join("runner.sock");
        let listener =
            tokio::net::UnixListener::bind(crate::process::worker::control_socket_sibling(&socket))
                .unwrap();
        let actor = RetainedControlPeer::new(
            id,
            tmp.path(),
            7,
            native,
            crate::process::worker::control_socket_sibling(&socket),
        )
        .await;
        let socket = actor.record.socket_path.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let (fill_tx, fill_rx) = oneshot::channel::<usize>();
        let (sever_tx, sever_rx) = oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let write = |body| control_protocol::encode_frame(&body).unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(&write(ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: id.into(),
                }))
                .await
                .unwrap();
            while let Ok(Some(frame)) = control_protocol::read_frame(&mut stream).await {
                let reply = match frame {
                    ControlBody::Initialize { .. } => ControlBody::Initialized {
                        result: serde_json::json!({"protocolVersion": 1, "agentCapabilities": {}}),
                    },
                    ControlBody::ResumeSession => ControlBody::SessionReady {
                        acp_session_id: native.into(),
                        result: serde_json::json!({}),
                        native_channel: control_protocol::NativeChannelAvailability::Available,
                        adapter_frames: 0,
                    },
                    ControlBody::Prompt { .. } => ControlBody::PromptStarted { prompt_req_id: 77 },
                    _ => continue,
                };
                let prompted = matches!(reply, ControlBody::PromptStarted { .. });
                stream.write_all(&write(reply)).await.unwrap();
                if prompted {
                    break;
                }
            }
            started_tx.send(()).unwrap();
            for n in 0..fill_rx.await.unwrap() {
                let chunk = ControlBody::Notify {
                    method: "session/update".into(),
                    params: serde_json::json!({"sessionId": native, "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": format!("queued-{n}")}
                    }}),
                };
                stream.write_all(&write(chunk)).await.unwrap();
            }
            let completed = ControlBody::PromptCompleted {
                prompt_req_id: 77,
                outcome: PromptOutcome::Completed {
                    stop_reason: Some("end_turn".into()),
                },
            };
            stream.write_all(&write(completed)).await.unwrap();
            sever_rx.await.unwrap();
        });

        let mut client = AcpClient::attach(
            socket.clone(),
            tmp.path().into(),
            vec![],
            native.into(),
            false,
            false,
            AcpSessionId(id.into()),
            None,
            "test-agent".into(),
            None,
            Some(tokio::time::Instant::now() + Duration::from_secs(5)),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let mut inbound = client.take_inbound().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(inbound.recv().await, Some(Event::AcpSessionAssigned { .. })) {}
        })
        .await
        .unwrap();
        client.test_flush_commands().await;
        let settle_gate = client.test_terminal_settle_gate();
        let settle = settle_gate.write().await;
        client.send_prompt("run", &[]).await.unwrap();
        started_rx.await.unwrap();
        fill_tx.send(inbound.max_capacity()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !client.test_terminal_claimed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the completion claims its terminal behind the full channel");
        assert_eq!(inbound.len(), inbound.max_capacity());
        sever_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while client.control_loss().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader records the loss");
        assert!(
            client.control_loss().unwrap().turn_in_flight,
            "EOF snapshots the claimed turn as active"
        );
        drop(settle);

        let sink = VecSink::new();
        let launches = Arc::new(AtomicUsize::new(0));
        let sup = Supervisor::new(sink.clone()).with_launcher(Arc::new({
            let launches = Arc::clone(&launches);
            move |_, _| {
                launches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(AcpError::Spawn("replacement refused".into())) })
            }
        }));
        let kind = WorkerKind::Runner {
            spawn_config: Box::new(runner_config(socket.clone())),
        };
        // No recorded runner identity: same-runner recovery is unavailable.
        let lease = sup.test_install_handle(id, client, kind, None).await;
        let drain = sup.start_drain_task(id.into(), lease, inbound, None);
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("drain settles after the fallback")
            .unwrap();
        assert_eq!(stopped_reasons(&sink, id), ["prompt_complete"]);
        assert!(sink
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|(_, _, event)| matches!(event, Event::AgentStartupError { .. })));
        assert_eq!(launches.load(Ordering::SeqCst), 1, "fallback replacement");
        peer.abort();
        drop(actor);
    }

    fn recovery_test_drain(supervisor: &Supervisor<VecSink>, id: &str) -> Drain<VecSink> {
        Drain {
            identity_only: false,
            session_id: id.into(),
            sink: Arc::clone(&supervisor.sink),
            workers: Arc::clone(&supervisor.workers),
            next_seqs: Arc::clone(&supervisor.next_seqs),
            incompatible_binaries: Arc::clone(&supervisor.incompatible_binaries),
            lifecycle: Arc::clone(&supervisor.lifecycle),
            process_control: Arc::clone(&supervisor.process_control),
            launcher: Arc::clone(&supervisor.launcher),
            notify: Arc::clone(&supervisor.worker_notify),
            startup_failures: Arc::clone(&supervisor.startup_failures),
            rate_limit_wake: Arc::clone(&supervisor.rate_limit_wake),
            pending_context_resets: Arc::clone(&supervisor.pending_context_resets),
            context_reset: None,
            respawned_in_place: Arc::clone(&supervisor.respawned_in_place),
            recovery: None,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn live_recovery_force_stop_does_not_shut_down_the_next_lease() {
        let (_home, _tmp) = isolate_home();
        let id = "s-recovery-force";
        let control =
            Arc::new(crate::acp::runner_lifecycle::test_support::FakeProcessControl::default());
        control.alive(4242).alive(4343);
        let (launched_tx, mut launched_rx) = mpsc::channel(1);
        let supervisor = Supervisor::new(VecSink::new())
            .with_process_control(control)
            .with_launcher(Arc::new(move |config, session_id| {
                let launched_tx = launched_tx.clone();
                Box::pin(async move {
                    let lease = config.launch_lease.as_ref().unwrap();
                    lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                    assert!(lease.record_runner(attested_test_identity(4343, config.generation)));
                    save_attested_test_record(&session_id.0, 4343, config.generation);
                    let (client, events, commands) =
                        AcpClient::fake_for_test_cmd_recording(session_id);
                    launched_tx.send((events, commands)).await.unwrap();
                    Ok(client.with_runner_pid(4343))
                })
            }));
        save_attested_test_record(id, 4242, 0);
        let lease = supervisor
            .test_install_runner(
                id,
                runner_config(worker_registry::socket_path_for(id).unwrap()),
                Some(attested_test_identity(4242, 0)),
            )
            .await;
        supervisor
            .workers
            .lock()
            .await
            .get_mut(id)
            .unwrap()
            .restart_history
            .push(Instant::now());
        let mut driver = recovery_test_drain(&supervisor, id);
        // Seed recovery before the assignment and force-stop events are pumped.
        driver.recovery = Some(Recovery {
            loss: ControlLoss {
                io_error: None,
                turn_in_flight: true,
                proxied: false,
            },
            attempts: 1,
        });
        let (events, inbound) = mpsc::channel(4);
        events
            .send(Event::AcpSessionAssigned {
                acp_session_id: "preserved-native".into(),
                connection_ready: true,
                native_subject: None,
            })
            .await
            .unwrap();
        events
            .send(Event::Stopped {
                reason: "user_forced".into(),
            })
            .await
            .unwrap();
        drop(events);
        let old_epoch = lease.epoch();
        let task = tokio::spawn(driver.run(lease, inbound));
        let (events, commands) = tokio::time::timeout(Duration::from_secs(5), launched_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.workers.lock().await[id].lease.epoch() == old_epoch {
            assert!(Instant::now() < deadline, "the replacement did not install");
            tokio::task::yield_now().await;
        }
        events
            .send(Event::AuthStatusUpdated { status: None })
            .await
            .unwrap();
        while !supervisor
            .sink
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|(_, _, event)| matches!(event, Event::AuthStatusUpdated { .. }))
        {
            assert!(
                Instant::now() < deadline,
                "the new connection did not start pumping"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Hold session assignment while observing the fresh connection across the old deadline.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !commands.lock().unwrap().contains(&"shutdown"),
            "an expired recovery must not close a later lease"
        );
        events
            .send(Event::AcpSessionAssigned {
                acp_session_id: "replacement-native".into(),
                connection_ready: true,
                native_subject: None,
            })
            .await
            .unwrap();
        while supervisor.workers.lock().await[id]
            .native_session_id
            .as_deref()
            != Some("replacement-native")
        {
            assert!(
                Instant::now() < deadline,
                "the replacement never established"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            supervisor.workers.lock().await[id].restart_history.len(),
            2,
            "one recovery and one respawn consume the shared budget"
        );
        assert_eq!(stopped_reasons(&supervisor.sink, id), ["user_forced"]);
        events
            .send(Event::Stopped {
                reason: "rate_limited".into(),
            })
            .await
            .unwrap();
        supervisor
            .shutdown_and_wait(id, Duration::from_secs(5))
            .await
            .unwrap();
        drop(events);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn live_recovery_confirmed_replay_survives_an_elapsed_deadline() {
        use crate::acp::control_protocol::{self, ControlBody};
        use tokio::io::AsyncWriteExt as _;
        let (_home, temp) = isolate_home();
        // A confirmed resume finishes publishing after its attempt deadline.
        let id = "s-deadline-replay";
        let socket = temp.path().join("runner.sock");
        let listener =
            tokio::net::UnixListener::bind(crate::process::worker::control_socket_sibling(&socket))
                .unwrap();
        let actor = RetainedControlPeer::new(
            id,
            temp.path(),
            7,
            "native-deadline",
            crate::process::worker::control_socket_sibling(&socket),
        )
        .await;
        let socket = actor.record.socket_path.clone();
        let (close_tx, close_rx) = tokio::sync::oneshot::channel();
        let mut peer = tokio::task::JoinSet::new();
        peer.spawn(async move {
            let mut close_rx = Some(close_rx);
            for connection in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let write = |body| control_protocol::encode_frame(&body).unwrap();
                stream.write_all(&write(ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: id.into(),
                })).await.unwrap();
                while let Ok(Some(frame)) = control_protocol::read_frame(&mut stream).await {
                    match frame {
                        ControlBody::Attach { .. } => {}
                        ControlBody::Initialize { .. } => {
                            stream.write_all(&write(ControlBody::Initialized {
                                result: serde_json::json!({"protocolVersion": 1, "agentCapabilities": {}}),
                            })).await.unwrap();
                        }
                        ControlBody::ResumeSession => {
                            stream.write_all(&write(ControlBody::SessionReady {
                                acp_session_id: "native-deadline".into(),
                                result: serde_json::json!({}),
                                native_channel: control_protocol::NativeChannelAvailability::Available,
                                adapter_frames: 0,
                            })).await.unwrap();
                            if connection == 1 {
                                for n in 0..100 {
                                    stream.write_all(&write(ControlBody::Notify {
                                        method: "session/update".into(),
                                        params: serde_json::json!({
                                            "sessionId": "native-deadline",
                                            "update": {"sessionUpdate": "agent_message_chunk",
                                                "content": {"type": "text", "text": format!("chunk-{n}")}}
                                        }),
                                    })).await.unwrap();
                                }
                                let _ = close_rx.take().unwrap().await;
                                return;
                            }
                        }
                        other => panic!("unexpected frame {other:?}"),
                    }
                }
            }
        });
        let mut first = AcpClient::attach(
            socket,
            temp.path().into(),
            vec![],
            "native-deadline".into(),
            false,
            false,
            AcpSessionId(id.into()),
            None,
            "test-agent".into(),
            None,
            Some(tokio::time::Instant::now() + Duration::from_secs(5)),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                first.next_event().await,
                Some(Event::AcpSessionAssigned { .. })
            ) {}
        })
        .await
        .expect("the initial connection must establish before shutdown");
        drop(first.take_inbound());
        let supervisor = Supervisor::new(VecSink::new());
        let lease = supervisor
            .test_install_handle(id, first, WorkerKind::Attached, Some(actor.identity))
            .await;
        let first = Arc::clone(&supervisor.workers.lock().await[id].client);
        first.shutdown().await.unwrap();
        let deadline = tokio::time::Instant::now() + CONTROL_REATTACH_DEADLINE;
        let mut next = first
            .reattach("native-deadline".into(), true, deadline, lease.clone())
            .await
            .unwrap();
        let mut inbound = next.take_inbound().unwrap();
        let next = Arc::new(next);
        supervisor.workers.lock().await.get_mut(id).unwrap().client = Arc::clone(&next);
        let within = Instant::now() + Duration::from_secs(5);
        while inbound.len() < 64 {
            assert!(
                Instant::now() < within,
                "the confirmed replay did not fill the channel"
            );
            tokio::task::yield_now().await;
        }
        tokio::time::pause();
        tokio::time::advance(CONTROL_REATTACH_DEADLINE + Duration::from_millis(1)).await;
        tokio::time::resume();
        let mut driver = recovery_test_drain(&supervisor, id);
        let pump = tokio::spawn(async move { driver.pump(&mut inbound, &lease).await });
        let chunks = || {
            supervisor
                .sink
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(_, _, event)| match event {
                    Event::AgentMessageChunk { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let within = Instant::now() + Duration::from_secs(5);
        while chunks().len() < 100 && !pump.is_finished() {
            assert!(Instant::now() < within, "the confirmed replay stalled");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let observed = chunks();
        let _ = close_tx.send(());
        next.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .unwrap()
            .unwrap();
        peer.abort_all();
        assert_eq!(
            observed,
            (0..100).map(|n| format!("chunk-{n}")).collect::<Vec<_>>(),
            "an elapsed resume deadline discarded already-confirmed output"
        );
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum ControlLossCase {
        LiveRunner,
        DeadRunner,
        Undecodable,
        Stopped,
        RefusedResume,
    }

    async fn control_channel_loss_case(case: ControlLossCase) {
        use crate::acp::control_protocol::{self, ControlBody, PromptOutcome};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt as _;
        use tokio::sync::oneshot;

        let _grace = crate::session::test_support::EnvGuard::set(&[
            ("AOE_RESUME_IDLE_GRACE_MS", "100"),
            ("AOE_RESUME_IDLE_CHECK_INTERVAL_MS", "10"),
        ]);
        let (_home, tmp) = isolate_home();
        let id = "s-control-loss";
        let native = "native-control-loss";
        let socket = tmp.path().join("runner.sock");
        let listener =
            tokio::net::UnixListener::bind(crate::process::worker::control_socket_sibling(&socket))
                .unwrap();
        let mut runner = RetainedControlPeer::new(
            id,
            tmp.path(),
            7,
            native,
            crate::process::worker::control_socket_sibling(&socket),
        )
        .await;
        let socket = runner.record.socket_path.clone();
        let record = runner.record.clone();
        let identity = runner.identity;

        // Connection 0 carries the prompt and is severed mid-turn. On a
        // live runner, 1 withholds SessionReady, 2 resumes with a burst of
        // updates and is severed again, and 3 resumes, stays silent, then
        // completes the turn.
        const BURST: usize = 100;
        let update = move |text: String| ControlBody::Notify {
            method: "session/update".into(),
            params: serde_json::json!({
                "sessionId": native,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text}
                }
            }),
        };
        let accepts = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = oneshot::channel();
        let (sever_tx, sever_rx) = oneshot::channel::<()>();
        let (withheld_tx, withheld_rx) = oneshot::channel();
        let (sever_again_tx, sever_again_rx) = oneshot::channel::<()>();
        let (resumed_tx, resumed_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let peer = tokio::spawn({
            let accepts = Arc::clone(&accepts);
            async move {
                let mut started_tx = Some(started_tx);
                let mut sever_rx = Some(sever_rx);
                let mut withheld_tx = Some(withheld_tx);
                let mut sever_again_rx = Some(sever_again_rx);
                let mut resumed_tx = Some(resumed_tx);
                let mut release_rx = Some(release_rx);
                let write = |body| control_protocol::encode_frame(&body).unwrap();
                let ready = || ControlBody::SessionReady {
                    acp_session_id: native.into(),
                    result: serde_json::json!({}),
                    native_channel: control_protocol::NativeChannelAvailability::Available,
                    adapter_frames: 0,
                };
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let connection = accepts.fetch_add(1, Ordering::SeqCst);
                    stream
                        .write_all(&write(ControlBody::Hello {
                            control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                            session_id: id.into(),
                        }))
                        .await
                        .unwrap();
                    while let Ok(Some(frame)) = control_protocol::read_frame(&mut stream).await {
                        match (frame, connection) {
                            (ControlBody::Attach { .. }, _) => {}
                            (ControlBody::Initialize { .. }, _) => {
                                let init = ControlBody::Initialized {
                                    result: serde_json::json!({
                                        "protocolVersion": 1, "agentCapabilities": {}
                                    }),
                                };
                                stream.write_all(&write(init)).await.unwrap();
                            }
                            (ControlBody::ResumeSession, 0) => {
                                stream.write_all(&write(ready())).await.unwrap();
                            }
                            (ControlBody::Prompt { .. }, 0) => {
                                let started = ControlBody::PromptStarted { prompt_req_id: 77 };
                                stream.write_all(&write(started)).await.unwrap();
                                started_tx.take().unwrap().send(()).unwrap();
                                sever_rx.take().unwrap().await.unwrap();
                                if case == ControlLossCase::Undecodable {
                                    stream.write_all(&[0, 0, 0, 1, b'{']).await.unwrap();
                                    while let Ok(Some(_)) =
                                        control_protocol::read_frame(&mut stream).await
                                    {
                                    }
                                }
                                break;
                            }
                            (ControlBody::ResumeSession, connection)
                                if case == ControlLossCase::RefusedResume && connection > 0 =>
                            {
                                let refused = ControlBody::HandshakeFailed {
                                    method: "resume_session".into(),
                                    origin: control_protocol::HandshakeFailureOrigin::LocalState,
                                    error: serde_json::json!({
                                        "code": -32603, "message": "resume refused"
                                    }),
                                };
                                stream.write_all(&write(refused)).await.unwrap();
                                while let Ok(Some(_)) =
                                    control_protocol::read_frame(&mut stream).await
                                {
                                }
                                break;
                            }
                            (ControlBody::ResumeSession, 1) => {
                                while let Ok(Some(_)) =
                                    control_protocol::read_frame(&mut stream).await
                                {
                                }
                                withheld_tx.take().unwrap().send(()).unwrap();
                                break;
                            }
                            (ControlBody::ResumeSession, 2) => {
                                for n in 0..BURST {
                                    let burst = update(format!("progress {n}"));
                                    stream.write_all(&write(burst)).await.unwrap();
                                }
                                // Ordered dispatch denies this foreign-session call
                                // after all updates reach pending admission.
                                let barrier = ControlBody::ServerCall {
                                    call_id: 1,
                                    method: "fs/read_text_file".into(),
                                    params: serde_json::json!({
                                        "sessionId": "unknown", "path": "/unused"
                                    }),
                                };
                                stream.write_all(&write(barrier)).await.unwrap();
                            }
                            (ControlBody::ServerError { call_id: 1, error }, 2) => {
                                assert_eq!(error.code, -32602);
                                stream.write_all(&write(ready())).await.unwrap();
                                sever_again_rx.take().unwrap().await.unwrap();
                                break;
                            }
                            (ControlBody::ResumeSession, 3) => {
                                stream.write_all(&write(ready())).await.unwrap();
                                resumed_tx.take().unwrap().send(()).unwrap();
                                release_rx.take().unwrap().await.unwrap();
                                let chunk = update("original turn completed".into());
                                let completed = ControlBody::PromptCompleted {
                                    prompt_req_id: 77,
                                    outcome: PromptOutcome::Completed {
                                        stop_reason: Some("end_turn".into()),
                                    },
                                };
                                stream.write_all(&write(chunk)).await.unwrap();
                                stream.write_all(&write(completed)).await.unwrap();
                            }
                            (frame, connection) => {
                                panic!("unexpected frame on connection {connection}: {frame:?}")
                            }
                        }
                    }
                }
            }
        });

        let sink = VecSink::new();
        let control = Arc::new(ObservedProcessControl::default());
        let launches = Arc::new(AtomicUsize::new(0));
        // Restart budget charged by the time the replacement launches.
        let charged = Arc::new(AtomicUsize::new(0));
        let sup = Supervisor::new(sink.clone()).with_process_control(control.clone());
        let workers = Arc::clone(&sup.workers);
        let sup = sup.with_launcher(Arc::new({
            let launches = Arc::clone(&launches);
            let charged = Arc::clone(&charged);
            move |_, _| {
                launches.fetch_add(1, Ordering::SeqCst);
                let workers = Arc::clone(&workers);
                let charged = Arc::clone(&charged);
                Box::pin(async move {
                    let history = workers.lock().await[id].restart_history.len();
                    charged.store(history, Ordering::SeqCst);
                    Err(AcpError::Spawn("replacement refused".into()))
                })
            }
        }));
        let mut client = AcpClient::attach(
            socket.clone(),
            tmp.path().into(),
            vec![],
            native.into(),
            false,
            false,
            AcpSessionId(id.into()),
            None,
            "test-agent".into(),
            None,
            Some(tokio::time::Instant::now() + Duration::from_secs(5)),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let inbound = client.take_inbound().unwrap();
        let kind = WorkerKind::Runner {
            spawn_config: Box::new(runner_config(socket.clone())),
        };
        let lease = sup
            .test_install_handle(id, client, kind, Some(identity))
            .await;
        let first = Arc::clone(&sup.workers.lock().await[id].client);
        // Launches register their client for retirement, as here.
        lease.retirement().record_client(&first, false);
        if case == ControlLossCase::LiveRunner {
            let registry = worker_registry::try_registry_lock(id).unwrap().unwrap();
            let driver = recovery_test_drain(&sup, id);
            let loss = ControlLoss {
                io_error: None,
                turn_in_flight: true,
                proxied: false,
            };
            tokio::select! {
                biased;
                _ = driver.reattach_same_runner(&lease, &first, loss, 0) => {
                    panic!("registry contention must not end live-runner recovery");
                }
                _ = std::future::ready(()) => {}
            }
            drop(registry);
        }
        let drain = sup.start_drain_task(id.into(), lease, inbound, None);
        first.send_prompt("run the tests", &[]).await.unwrap();
        started_rx.await.unwrap();
        match case {
            ControlLossCase::DeadRunner => {
                runner.exit_peer();
            }
            ControlLossCase::Stopped => {
                worker_registry::request_stop(&record).unwrap();
            }
            ControlLossCase::LiveRunner
            | ControlLossCase::Undecodable
            | ControlLossCase::RefusedResume => {}
        }
        sever_tx.send(()).unwrap();

        let events = || {
            sink.frames
                .lock()
                .unwrap()
                .iter()
                .map(|(_, _, event)| event.clone())
                .collect::<Vec<_>>()
        };
        let progress = || {
            format!(
                "replacement launches={}, stops={:?}, control connections={}",
                launches.load(Ordering::SeqCst),
                stopped_reasons(&sink, id),
                accepts.load(Ordering::SeqCst)
            )
        };
        if case == ControlLossCase::LiveRunner {
            let within = Duration::from_secs(10);
            tokio::time::timeout(within, withheld_rx)
                .await
                .unwrap_or_else(|_| panic!("no bounded reattach attempt: {}", progress()))
                .unwrap();
            let chunks = || {
                events()
                    .into_iter()
                    .filter_map(|event| match event {
                        Event::AgentMessageChunk { text, .. } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let deadline = std::time::Instant::now() + within;
            while !chunks().contains(&format!("progress {}", BURST - 1)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the resumed replay was not delivered: {} chunks, {}",
                    chunks().len(),
                    progress()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                chunks(),
                (0..BURST)
                    .map(|n| format!("progress {n}"))
                    .collect::<Vec<_>>()
            );
            sever_again_tx.send(()).unwrap();
            tokio::time::timeout(within, resumed_rx)
                .await
                .unwrap_or_else(|_| panic!("no second reattach: {}", progress()))
                .unwrap();
            let deadline = std::time::Instant::now() + within;
            while events()
                .iter()
                .filter(|event| matches!(event, Event::AcpSessionAssigned { .. }))
                .count()
                < 3
            {
                assert!(std::time::Instant::now() < deadline, "{}", progress());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Observe silence beyond the idle grace after resume is committed.
            tokio::time::sleep(Duration::from_millis(400)).await;
            release_tx.send(()).unwrap();
            let deadline = std::time::Instant::now() + within;
            // Only the reattached runner's real completion carries this chunk.
            while !events().iter().any(|event| {
                matches!(event,
                Event::AgentMessageChunk { text, .. } if text == "original turn completed")
            }) || stopped_reasons(&sink, id).is_empty()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the original turn never completed: {}",
                    progress()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(launches.load(Ordering::SeqCst), 0, "no replacement");
            assert_eq!(accepts.load(Ordering::SeqCst), 4);
            assert!(control.signals().is_empty(), "{:?}", control.signals());
            assert_eq!(stopped_reasons(&sink, id), ["prompt_complete"]);
            assert!(!events()
                .iter()
                .any(|event| matches!(event, Event::AgentStartupError { .. })));
            assert_eq!(sup.running_identity(id), Some(identity));
            sup.detach_all().await;
        } else if case == ControlLossCase::RefusedResume {
            tokio::time::timeout(Duration::from_secs(15), drain)
                .await
                .expect("refused resumes must exhaust their bounded recovery")
                .unwrap();
            assert_eq!(
                accepts.load(Ordering::SeqCst),
                4,
                "initial attach and three attempts"
            );
            assert_eq!(
                launches.load(Ordering::SeqCst),
                1,
                "fallback after recovery exhaustion"
            );
            assert_eq!(stopped_reasons(&sink, id), ["runner_control_lost"]);
            assert!(
                sup.take_startup_failures().is_empty(),
                "recovery owns the retry"
            );
        } else {
            tokio::time::timeout(Duration::from_secs(10), drain)
                .await
                .unwrap_or_else(|_| panic!("{case:?}: drain did not settle"))
                .unwrap();
            assert_eq!(accepts.load(Ordering::SeqCst), 1, "{case:?}: no reattach");
            assert_eq!(
                launches.load(Ordering::SeqCst),
                usize::from(case != ControlLossCase::Stopped),
                "{case:?}"
            );
            let stops = stopped_reasons(&sink, id);
            assert_eq!(
                stops.contains(&"runner_control_lost".to_string()),
                case == ControlLossCase::DeadRunner,
                "{case:?}: {stops:?}"
            );
            if case == ControlLossCase::DeadRunner {
                assert_eq!(
                    charged.load(Ordering::SeqCst),
                    1,
                    "a dead runner is charged only its respawn"
                );
            }
        }
        peer.abort();
    }

    #[derive(Clone, Copy, PartialEq)]
    enum ProxyRespawn {
        Plain,
        Cancelled,
        StuckRunner,
    }

    struct ProxyRespawnRun {
        replacement: bool,
        configs: Vec<SpawnConfig>,
        stored: Option<SpawnConfig>,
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
        let base = Supervisor::new(sink.clone()).with_process_control(control.clone());
        let lifecycle = Arc::clone(&base.lifecycle);
        let sup =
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
                        let (client, _tx) = AcpClient::fake_for_test(session_id);
                        Ok(client.with_runner_pid(4343))
                    })
                }
            }));
        let mut config = runner_config(worker_registry::socket_path_for(id).unwrap());
        config.proxy = Some(crate::acp::acp_client::ProxySpec {
            plugin_id: "fake".into(),
            command: "/bin/proxy".into(),
            args: Vec::new(),
            failure_policy: policy,
            display_name: "Fake".into(),
            compat: Default::default(),
        });
        save_attested_test_record(id, 4343, 0);
        let lease = sup
            .test_install_runner(id, config.clone(), Some(attested_test_identity(4343, 0)))
            .await;
        let driver = recovery_test_drain(&sup, id);
        let replacement = driver.respawn(&lease, config).await.is_some();
        let stored = match sup.workers.lock().await.get(id).map(|handle| &handle.kind) {
            Some(WorkerKind::Runner { spawn_config }) => Some((**spawn_config).clone()),
            _ => None,
        };
        let notices = sink
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, event)| match event {
                Event::SessionNotice { title, .. } => Some(title.clone()),
                _ => None,
            })
            .collect();
        let configs = seen.lock().unwrap().clone();
        ProxyRespawnRun {
            replacement,
            configs,
            stored,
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
    async fn a_respawn_retries_a_neutral_boot_proxy_failure_raw_and_stays_degraded() {
        use crate::acp::acp_client::ProxyFailurePolicy::NeutralBoot;
        let run = respawn_with_proxy(
            "s-respawn-neutral",
            NeutralBoot,
            vec![Err(bad_proxy_hello()), Ok(())],
            ProxyRespawn::Plain,
        )
        .await;
        assert!(run.replacement, "the raw relaunch installs");
        assert_eq!(run.configs.len(), 2);
        assert!(run.configs[0].proxy.is_some() && run.configs[0].degraded.is_none());
        assert!(run.configs[1].proxy.is_none());
        assert_eq!(run.configs[1].degraded.as_deref(), Some("Fake"));
        assert_eq!(run.notices, ["Fake features unavailable"]);
        let stored = run.stored.expect("the replacement keeps its handle");
        assert!(stored.proxy.is_none());
        assert_eq!(stored.degraded.as_deref(), Some("Fake"));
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
}
