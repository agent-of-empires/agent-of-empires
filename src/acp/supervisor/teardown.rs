//! Stopping workers: shutdown, reaping user stops, and proving runners dead.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use super::drain::{container_gone_error, probe_sandbox_container, ContainerState};
use super::{
    lock_recover, BroadcastSink, RestartRequestGuard, Supervisor, SupervisorError, WorkerHandle,
    WorkerKind,
};
use crate::acp::acp_client::{AcpClient, DeleteSessionOutcome};
use crate::acp::runner_lifecycle::{
    Lease, LifecycleTable, PrimeOwnership, ProcessControl, RunnerIdentity, Settlement,
    StopDecision, StopTerminal, WorkerPhase,
};
use crate::acp::state::{BackgroundAgentStatus, Event};
use crate::process::worker_registry;

/// A worker as seen before the probes that decide to stop it: the stop is void once its epoch
/// ended, it admitted a prompt, or, with `latest_seq`, its session published anything.
#[derive(Clone, Copy)]
pub(crate) struct Observed<'a> {
    pub(crate) lease: &'a Lease,
    pub(crate) admissions: u64,
    pub(crate) latest_seq: Option<u64>,
}

/// How a stop treats pending spawns and its closing `Stopped`.
#[derive(Clone)]
struct StopPolicy {
    cancel_pending: bool,
    terminal: StopTerminal,
    /// A restart's own stop leaves the prompts it carries alone.
    keeps_carried: bool,
    initiator: Option<String>,
}

/// Grace after SIGTERM before SIGKILL, and after SIGKILL before parking the teardown.
const TEARDOWN_TERM_GRACE: Duration = Duration::from_secs(2);
const TEARDOWN_KILL_GRACE: Duration = Duration::from_millis(500);
const TEARDOWN_POLL: Duration = Duration::from_millis(50);
/// Retries after which a dead runner whose record cannot be settled is released anyway.
const TEARDOWN_RETRY_CAP: u32 = 30;
/// A teardown claimed this long without settling lost its driver; the retry pass takes over.
const TEARDOWN_ORPHAN_GRACE: Duration = Duration::from_secs(15);

type RetiringDrain = Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;

struct RetiringClient {
    client: Arc<AcpClient>,
    close_requested: std::sync::atomic::AtomicBool,
    close_done: std::sync::atomic::AtomicBool,
    shutdown_done: std::sync::atomic::AtomicBool,
}

/// Original connections and their publisher stay owned across request cancellation.
pub(crate) struct RetirementResources {
    gate: tokio::sync::Mutex<()>,
    pub(super) detaching: std::sync::atomic::AtomicBool,
    pub(super) detach: tokio_util::sync::CancellationToken,
    pub(super) drain_event: tokio::sync::Mutex<()>,
    pub(crate) assigned_seq: std::sync::atomic::AtomicU64,
    clients: std::sync::Mutex<[Option<Arc<RetiringClient>>; 2]>,
    drain: std::sync::Mutex<Option<RetiringDrain>>,
    emit_events: std::sync::atomic::AtomicBool,
}

impl Default for RetirementResources {
    fn default() -> Self {
        Self {
            gate: tokio::sync::Mutex::new(()),
            detaching: std::sync::atomic::AtomicBool::new(false),
            detach: tokio_util::sync::CancellationToken::new(),
            drain_event: tokio::sync::Mutex::new(()),
            assigned_seq: std::sync::atomic::AtomicU64::new(0),
            clients: std::sync::Mutex::new([None, None]),
            drain: std::sync::Mutex::new(None),
            emit_events: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

impl RetirementResources {
    pub(super) fn record_client(&self, client: &Arc<AcpClient>, close: bool) {
        use std::sync::atomic::Ordering;
        let mut clients = lock_recover(&self.clients);
        if let Some(existing) = clients
            .iter()
            .flatten()
            .find(|entry| Arc::ptr_eq(&entry.client, client))
        {
            if close {
                existing.close_requested.store(true, Ordering::Release);
            }
            return;
        }
        let slot = clients
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("one construction retains only its original and refused replacement client");
        *slot = Some(Arc::new(RetiringClient {
            client: Arc::clone(client),
            close_requested: std::sync::atomic::AtomicBool::new(close),
            close_done: std::sync::atomic::AtomicBool::new(false),
            shutdown_done: std::sync::atomic::AtomicBool::new(false),
        }));
    }

    /// A reattach supersedes a lost connection, keeping any close it owed.
    pub(super) fn replace_client(&self, lost: &Arc<AcpClient>, next: &Arc<AcpClient>) {
        use std::sync::atomic::Ordering;
        let mut clients = lock_recover(&self.clients);
        let Some(slot) = clients.iter_mut().find(|slot| {
            slot.as_ref()
                .is_some_and(|entry| Arc::ptr_eq(&entry.client, lost))
        }) else {
            drop(clients);
            return self.record_client(next, false);
        };
        let close = slot
            .as_ref()
            .is_some_and(|entry| entry.close_requested.load(Ordering::Acquire));
        *slot = Some(Arc::new(RetiringClient {
            client: Arc::clone(next),
            close_requested: std::sync::atomic::AtomicBool::new(close),
            close_done: std::sync::atomic::AtomicBool::new(false),
            shutdown_done: std::sync::atomic::AtomicBool::new(false),
        }));
    }

    pub(super) fn record_worker(&self, handle: WorkerHandle) {
        if is_test_worker(&handle) {
            self.emit_events
                .store(false, std::sync::atomic::Ordering::Release);
        }
        self.record_client(&handle.client, true);
        let mut slot = lock_recover(&self.drain);
        assert!(
            slot.is_none(),
            "one worker handle may retire only once per construction"
        );
        *slot = Some(Arc::new(tokio::sync::Mutex::new(Some(handle.drain_task))));
    }

    /// The captured original drainer remains owned while retained or joined.
    /// Never await its slot: that drainer can itself be publishing during join.
    pub(super) fn has_retained_drain(&self) -> bool {
        lock_recover(&self.drain)
            .as_ref()
            .is_some_and(|drain| match drain.try_lock() {
                Ok(slot) => slot.is_some(),
                Err(_) => true,
            })
    }

    pub(crate) fn clear(&self) {
        *lock_recover(&self.clients) = [None, None];
        lock_recover(&self.drain).take();
    }
}

#[derive(Clone, Copy)]
pub(super) enum CompletionPublisher {
    JoinDrain,
    CurrentDrain,
}

async fn quiesce_retained_drain(lease: &Lease) {
    let drain = lock_recover(&lease.retirement().drain).clone();
    if let Some(drain) = drain {
        let mut slot = drain.lock().await;
        if let Some(task) = slot.as_mut() {
            task.abort();
            let _ = task.await;
            slot.take();
        }
    }
}

async fn retire_registered_clients_locked(
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    lease: &Lease,
) {
    use std::sync::atomic::Ordering;
    service_adapter_delete_debt(lifecycle, lease).await;
    let clients = lock_recover(&lease.retirement().clients).clone();
    for owned in clients.into_iter().flatten() {
        if owned.close_requested.load(Ordering::Acquire)
            && !owned.close_done.load(Ordering::Acquire)
        {
            let close = owned.client.close_session().await;
            if matches!(
                close,
                crate::acp::acp_client::CloseSessionOutcome::Failed(_)
                    | crate::acp::acp_client::CloseSessionOutcome::TimedOut
            ) {
                warn!(target: "acp.supervisor", session = lease.session_id(), ?close,
                    "session close failed; continuing owned runtime cleanup");
            }
            owned.close_done.store(true, Ordering::Release);
        }
        service_adapter_delete_debt(lifecycle, lease).await;
        if !owned.shutdown_done.load(Ordering::Acquire) {
            if let Err(error) = owned.client.shutdown().await {
                warn!(target: "acp.supervisor", session = lease.session_id(), %error,
                    "client shutdown failed; frozen physical ownership must still settle");
            }
            owned.shutdown_done.store(true, Ordering::Release);
        }
        mark_adapter_route_retired(lease);
        service_adapter_delete_debt(lifecycle, lease).await;
    }
}

pub(super) async fn retire_registered_clients(
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    lease: &Lease,
) {
    let _driver = lease.retirement().gate.lock().await;
    retire_registered_clients_locked(lifecycle, lease).await;
}

fn finish_stop_completion<S: BroadcastSink>(sink: &S, seqs: &super::SeqMap, lease: &Lease) -> bool {
    let Some(debt) = lease.pending_stop_completion() else {
        return true;
    };
    if lease
        .retirement()
        .emit_events
        .load(std::sync::atomic::Ordering::Acquire)
    {
        let id = lease.session_id();
        for task_id in sink.unresolved_background_task_ids(id) {
            if !super::publish_next_persisted(
                sink,
                seqs,
                id,
                &Event::BackgroundTaskFinished {
                    task_id,
                    // Tracking ended; this does not prove the process died.
                    status: Some(crate::acp::state::BackgroundTaskStatus::Stopped),
                    exit_code: None,
                    ended_at: Some(crate::time::Timestamp::now()),
                },
            )
            .1
            {
                return false;
            }
        }
        for run_id in sink.unresolved_workflow_run_ids(id) {
            if !super::publish_next_persisted(
                sink,
                seqs,
                id,
                &Event::WorkflowRunFinished { run_id },
            )
            .1
            {
                return false;
            }
        }
        for event in super::publish::cancelled_open_subagents(sink, id) {
            if !super::publish_next_persisted(sink, seqs, id, &event).1 {
                return false;
            }
        }
        for agent_id in sink.unresolved_background_agent_ids(id) {
            let event = Event::BackgroundAgentCompleted {
                agent_id,
                status: BackgroundAgentStatus::Detached,
                tools: Vec::new(),
                result: None,
                warning: None,
                ended_at: crate::time::Timestamp::now(),
            };
            if !super::publish_next_persisted(sink, seqs, id, &event).1 {
                return false;
            }
        }
        if let Some(reason) = debt
            .reason
            .clone()
            .filter(|_| debt.terminal == StopTerminal::Publish)
        {
            if let Some(carried) = lease.carried_prompts() {
                carried.close_and_clear();
            }
            if !super::publish_next_persisted(
                sink,
                seqs,
                id,
                &Event::Stopped {
                    reason,
                    initiator: debt.initiator.clone(),
                },
            )
            .1
            {
                return false;
            }
        }
    }
    lease.stop_completion_done_if(&debt)
}

pub(super) async fn tear_down_lease(
    control: &dyn ProcessControl,
    lease: &Lease,
    killed_before: bool,
) -> Settlement {
    if lease.is_borrowed_attach() {
        return Settlement::Unproven(lease.spawned_runner());
    }
    if lease.was_cancelled_before_birth() && lease.retirement_runners().next().is_none() {
        // Birth exclusion proves this constructor never executed. An unrelated
        // registry replacement cannot invalidate that proof; scopes settle below.
        return Settlement::Proven;
    }
    // Only the owner of the original unreaped Child can fill a missing birth.
    let _ = lease.attest_runner().await;
    // A stop can add the captured predecessor while the current runner awaits exit.
    // Its owned Child can also certify a weak current role during another await.
    let mut current_attempted = None;
    let mut previous_attempted = false;
    let mut combined = Settlement::Proven;
    loop {
        let current = lease.spawned_runner();
        let identity = match current.filter(|identity| Some(*identity) != current_attempted) {
            Some(identity) => {
                current_attempted = Some(identity);
                identity
            }
            None if !previous_attempted => {
                let Some(previous) = lease.retirement_previous_runner() else {
                    break;
                };
                previous_attempted = true;
                if Some(previous) == current_attempted {
                    continue;
                }
                previous
            }
            None => break,
        };
        let result = if identity.birth_fingerprint.is_none() {
            // No numeric PID/group signal is authorized by missing birth evidence.
            Settlement::Unproven(Some(identity))
        } else {
            tear_down_runner_from(control, lease.session_id(), Some(identity), killed_before).await
        };
        if combined == Settlement::Proven && result != Settlement::Proven {
            combined = result;
        }
    }
    if current_attempted.is_none() && !previous_attempted {
        return tear_down_runner_from(control, lease.session_id(), None, killed_before).await;
    }
    combined
}

pub(super) fn retain_worker(lease: &Lease, handle: WorkerHandle, identity: Option<RunnerIdentity>) {
    capture_adapter_route(lease, &handle.client, identity);
    lease.retirement().record_worker(handle);
}

/// Frozen retirement authority, captured before committed removal releases exclusion.
#[derive(Clone)]
pub(crate) struct RetirementTarget {
    pub(crate) lease: Option<Lease>,
    pub(crate) identity: Option<RunnerIdentity>,
    pub(crate) scopes: Vec<worker_registry::ScopeOwnership>,
    pub(crate) prime: PrimeOwnership,
    pub(crate) journalled: bool,
}

impl<S: BroadcastSink> Supervisor<S> {
    pub(crate) fn capture_handoff_retirement(
        &self,
        session_id: &str,
        profile: &str,
        profile_identity: (u64, u64),
        source_generation: u64,
    ) -> Result<(RetirementTarget, bool), SupervisorError> {
        let target = self.capture_retirement(session_id)?;
        if target.identity.is_some() {
            return Ok((target, false));
        }
        let Some(lease) = target.lease.as_ref() else {
            return Ok((target, false));
        };
        if lease.was_cancelled_before_birth() {
            return Ok((target, false));
        }
        if !self.native_admission_required
            || !target.scopes.is_empty()
            || lease.previous_runner().is_some()
            || !lock_recover(&self.lifecycle).is_starting_spawn(lease)
        {
            return Err(SupervisorError::TeardownPending(session_id.to_owned()));
        }
        let Some(admission) = lease.admission() else {
            return Err(SupervisorError::TeardownPending(session_id.to_owned()));
        };
        let binding = admission.store.storage();
        let identity = binding
            .bound_profile_identity()
            .map_err(|_| SupervisorError::NativeStoreUnavailable)?;
        if binding.profile() != profile
            || identity != profile_identity
            || admission.generation > source_generation
        {
            return Err(SupervisorError::NativeStoreUnavailable);
        }
        Ok((target, true))
    }

    pub(crate) async fn complete_unowned_fenced_handoff(
        &self,
        session_id: &str,
        stopped_already_persisted: bool,
    ) -> Result<(), SupervisorError> {
        let workers = self.workers.lock().await;
        if !self.native_admission_required
            || workers.contains_key(session_id)
            || lock_recover(&self.lifecycle)
                .current_lease(session_id)
                .is_some()
        {
            return Err(SupervisorError::TeardownPending(session_id.to_owned()));
        }
        for task_id in self.sink.unresolved_background_task_ids(session_id) {
            if !super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                &Event::BackgroundTaskFinished {
                    task_id,
                    // Tracking ended; this does not prove the process died.
                    status: Some(crate::acp::state::BackgroundTaskStatus::Stopped),
                    exit_code: None,
                    ended_at: Some(crate::time::Timestamp::now()),
                },
            )
            .1
            {
                return Err(SupervisorError::TeardownPending(session_id.to_owned()));
            }
        }
        for run_id in self.sink.unresolved_workflow_run_ids(session_id) {
            if !super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                &Event::WorkflowRunFinished { run_id },
            )
            .1
            {
                return Err(SupervisorError::TeardownPending(session_id.to_owned()));
            }
        }
        for event in super::publish::cancelled_open_subagents(self.sink.as_ref(), session_id) {
            if !super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                &event,
            )
            .1
            {
                return Err(SupervisorError::TeardownPending(session_id.to_owned()));
            }
        }
        for agent_id in self.sink.unresolved_background_agent_ids(session_id) {
            if !super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                &Event::BackgroundAgentCompleted {
                    agent_id,
                    status: BackgroundAgentStatus::Detached,
                    tools: Vec::new(),
                    result: None,
                    warning: None,
                    ended_at: crate::time::Timestamp::now(),
                },
            )
            .1
            {
                return Err(SupervisorError::TeardownPending(session_id.to_owned()));
            }
        }
        if !stopped_already_persisted
            && !super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                &Event::Stopped {
                    reason: "user_stopped".to_owned(),
                    initiator: None,
                },
            )
            .1
        {
            return Err(SupervisorError::TeardownPending(session_id.to_owned()));
        }
        Ok(())
    }
    /// A running lease for `session_id`, as a live worker would hold.
    #[cfg(test)]
    pub(crate) fn admit_running_for_test(&self, session_id: &str) -> Lease {
        let mut lifecycle = lock_recover(&self.lifecycle);
        let lease = lifecycle
            .admit(session_id, crate::acp::runner_lifecycle::ResumeKind::Spawn)
            .expect("admit a test lease");
        lifecycle
            .install(&lease, None)
            .expect("install a test lease");
        lease
    }

    pub(crate) fn capture_retirement(
        &self,
        session_id: &str,
    ) -> Result<RetirementTarget, SupervisorError> {
        let (lease, running_identity, pending_attach) = {
            let lifecycle = lock_recover(&self.lifecycle);
            let lease = lifecycle.current_lease(session_id);
            let pending_attach = lease
                .as_ref()
                .is_some_and(|lease| lifecycle.pending_attach(lease));
            (
                lease,
                lifecycle
                    .running(session_id)
                    .and_then(|(_, identity)| identity),
                pending_attach,
            )
        };
        let record = worker_registry::load_strict(session_id).map_err(|error| {
            SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn(error.to_string()))
        })?;
        let constructed = lease.as_ref().map(Lease::constructed_ownership);
        let identity = constructed
            .as_ref()
            .and_then(|(identity, _)| *identity)
            .or(running_identity)
            .or_else(|| {
                (!pending_attach)
                    .then(|| record.as_ref().map(RunnerIdentity::from_record))
                    .flatten()
            });
        let mut scopes = lease.as_ref().map_or_else(Vec::new, Lease::scopes);
        let mut prime = constructed.map(|(_, prime)| prime).unwrap_or_else(|| {
            if record.is_none() {
                PrimeOwnership::NotPrime
            } else {
                PrimeOwnership::Unresolved
            }
        });
        if let Some(record) = record
            .as_ref()
            .filter(|record| identity.is_some_and(|identity| identity.owns_record(record)))
        {
            let recorded = PrimeOwnership::from_record(record);
            if prime == PrimeOwnership::Unresolved {
                prime = recorded;
            } else if prime != recorded {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
            if !scopes.contains(&record.scope) {
                scopes.push(record.scope.clone());
            }
        }
        Ok(RetirementTarget {
            lease,
            identity,
            scopes,
            prime,
            journalled: false,
        })
    }

    pub(crate) fn acknowledge_retirement(
        &self,
        target: &RetirementTarget,
    ) -> Result<(), SupervisorError> {
        if let Some(lease) = &target.lease {
            if !lock_recover(&self.lifecycle).acknowledge_retirement(lease) {
                return Err(SupervisorError::TeardownPending(lease.session_id().into()));
            }
        }
        Ok(())
    }

    pub(crate) async fn shutdown_captured_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_captured_and_wait_with_initiator(session_id, target, deadline, None)
            .await
    }

    pub(crate) async fn shutdown_captured_and_wait_with_initiator(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
        initiator: Option<String>,
    ) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_and_wait_with_policy(session_id, deadline, false, Some(target), initiator)
            .await
    }

    /// Settle the old runner as part of an explicit resume. The caller owns
    /// launch exclusion; this cleanup must preserve its pending spawn and
    /// restart claim while still fencing admission during retirement.
    pub(crate) async fn retire_captured_for_resume_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            "user_stopped",
            deadline,
            false,
            Some(target),
            StopPolicy {
                cancel_pending: false,
                terminal: StopTerminal::Publish,
                keeps_carried: false,
                initiator: None,
            },
        )
        .await
    }
    pub(crate) async fn shutdown_captured_and_delete_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_and_wait_with_policy(session_id, deadline, true, Some(target), None)
            .await
    }
    /// Stop a worker, keeping its agent-side transcript resumable.
    pub async fn shutdown(&self, session_id: &str) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_with_reason(session_id, "user_stopped", false, None, None)
            .await
    }

    /// Stop a worker reclaimed for inactivity; with `observed`, only while that still holds.
    pub(crate) async fn shutdown_idle(
        &self,
        session_id: &str,
        observed: Option<Observed<'_>>,
    ) -> Result<(), SupervisorError> {
        if observed.is_none() {
            self.cancel_restart_request(session_id).await;
        }
        self.shutdown_with_reason(session_id, "idle_auto_stop", false, None, observed)
            .await
    }

    /// Stop the observed epoch of a worker whose turn ended on a usage limit;
    /// its closing `Stopped` is `rate_limited`, so the park stands.
    pub(crate) async fn shutdown_rate_limited(
        &self,
        session_id: &str,
        (lease, admissions): (&Lease, u64),
    ) -> Result<(), SupervisorError> {
        let observed = Observed {
            lease,
            admissions,
            latest_seq: None,
        };
        self.shutdown_with_reason(session_id, "rate_limited", false, None, Some(observed))
            .await
    }

    /// Stop a worker being permanently discarded, releasing agent-side state
    /// via `session/delete`. Reversible stops must not use this.
    pub async fn shutdown_and_delete(&self, session_id: &str) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_with_reason(session_id, "user_stopped", true, None, None)
            .await
    }

    /// Permanently discard a worker and wait for its matching retirement.
    /// Reversible stops must not delete the adapter-side transcript.
    pub async fn shutdown_and_delete_and_wait(
        &self,
        session_id: &str,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_and_wait_with_policy(session_id, deadline, true, None, None)
            .await
    }

    /// Wait for an in-flight launch and its teardown, not merely cancellation.
    pub async fn shutdown_and_wait(
        &self,
        session_id: &str,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_and_wait_with_policy(session_id, deadline, false, None, None)
            .await
    }

    /// [`Self::shutdown_and_wait`] for a session parked on a usage limit: the
    /// closing `Stopped` is `rate_limited`, so the park stands.
    pub(crate) async fn shutdown_parked_and_wait(
        &self,
        session_id: &str,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            "rate_limited",
            deadline,
            false,
            None,
            StopPolicy {
                cancel_pending: true,
                terminal: StopTerminal::Publish,
                keeps_carried: false,
                initiator: None,
            },
        )
        .await
    }

    /// Internal restart teardown preserves the claim that protects the stop/start sequence.
    pub(crate) async fn shutdown_and_wait_for_restart(
        &self,
        session_id: &str,
        deadline: Duration,
        restart: &RestartRequestGuard,
        terminal: StopTerminal,
    ) -> Result<(), SupervisorError> {
        if restart.session_id() != session_id {
            return Err(SupervisorError::RestartInProgress(session_id.to_string()));
        }
        if restart.is_cancelled() {
            return Err(SupervisorError::spawn_cancelled(session_id));
        }
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            "user_stopped",
            deadline,
            false,
            None,
            StopPolicy {
                cancel_pending: true,
                terminal,
                keeps_carried: true,
                initiator: None,
            },
        )
        .await
    }

    async fn shutdown_and_wait_with_policy(
        &self,
        session_id: &str,
        deadline: Duration,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        initiator: Option<String>,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            "user_stopped",
            deadline,
            delete_adapter_state,
            expected,
            StopPolicy {
                cancel_pending: true,
                terminal: StopTerminal::Publish,
                keeps_carried: false,
                initiator,
            },
        )
        .await
    }

    async fn shutdown_and_wait_with_pending_cancellation(
        &self,
        session_id: &str,
        stop_reason: &str,
        deadline: Duration,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        policy: StopPolicy,
    ) -> Result<(), SupervisorError> {
        let record_before = if expected.is_none() {
            worker_registry::load_strict(session_id).map_err(|error| {
                SupervisorError::Acp(crate::acp::acp_client::AcpError::Spawn(error.to_string()))
            })?
        } else {
            None
        };
        let identity_before = expected
            .and_then(|target| target.identity)
            .or_else(|| record_before.as_ref().map(RunnerIdentity::from_record));
        let stopped = self
            .shutdown_with_reason_and_pending_cancellation(
                session_id,
                stop_reason,
                delete_adapter_state,
                expected,
                None,
                policy,
            )
            .await;
        // The existing synchronous teardown grace precedes the settlement wait.
        let deadline = tokio::time::Instant::now() + deadline;
        match stopped {
            Ok(()) => {}
            Err(SupervisorError::UnknownSession(_)) => {
                if record_before
                    .as_ref()
                    .is_some_and(worker_registry::is_record_live)
                {
                    return Err(SupervisorError::TeardownPending(session_id.into()));
                }
            }
            Err(error) => return Err(error),
        }
        let still_owned = || {
            let lifecycle = lock_recover(&self.lifecycle);
            match expected {
                None => lifecycle.is_owned(session_id),
                Some(target) => {
                    lifecycle.is_owned(session_id)
                        && lifecycle.current_lease(session_id).is_some_and(|current| {
                            target.lease.as_ref().map_or_else(
                                || current.spawned_runner() == target.identity,
                                |captured| current == *captured,
                            )
                        })
                }
            }
        };
        loop {
            let notified = self.worker_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !still_owned() {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() && still_owned() {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
        }
        #[cfg(unix)]
        if let Some(identity) = identity_before {
            while self.process_control.is_alive(identity) {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(SupervisorError::TeardownPending(session_id.into()));
                }
                tokio::time::sleep(TEARDOWN_POLL.min(remaining)).await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = identity_before;
            warn!(target: "acp.supervisor", session = %session_id,
                "shutdown_and_wait called on non-Unix host; PID wait is unimplemented for this platform");
        }
        Ok(())
    }

    async fn shutdown_with_reason(
        &self,
        session_id: &str,
        stop_reason: &str,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        observed: Option<Observed<'_>>,
    ) -> Result<(), SupervisorError> {
        self.shutdown_with_reason_and_pending_cancellation(
            session_id,
            stop_reason,
            delete_adapter_state,
            expected,
            observed,
            StopPolicy {
                cancel_pending: true,
                terminal: StopTerminal::Publish,
                keeps_carried: false,
                initiator: None,
            },
        )
        .await
    }

    async fn shutdown_with_reason_and_pending_cancellation(
        &self,
        session_id: &str,
        stop_reason: &str,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        observed: Option<Observed<'_>>,
        policy: StopPolicy,
    ) -> Result<(), SupervisorError> {
        let StopPolicy {
            cancel_pending,
            terminal,
            keeps_carried,
            initiator,
        } = policy;
        // A real stop owns the Stopped of prompts a restart is still carrying.
        // The winner claims it on the debt (a Handoff debt keeps its own) under
        // the carrier's lock, so a stop arriving meanwhile publishes nothing; a
        // failed write reopens the debt for the retry.
        let lease = lock_recover(&self.lifecycle).current_lease(session_id);
        let debt_publishes = lease
            .as_ref()
            .and_then(|lease| lease.pending_stop_completion())
            .is_some_and(|debt| debt.terminal == StopTerminal::Publish);
        let claim = |orphan: Option<&OrphanStop>| {
            if let (false, Some(lease)) = (debt_publishes, &lease) {
                lease.owe_stop_completion_with_initiator(
                    Some("user_stopped"),
                    orphan.map_or(initiator.as_deref(), |owed| {
                        owed.initiator.as_deref().or(initiator.as_deref())
                    }),
                    StopTerminal::Published,
                );
            }
        };
        let (carried, orphan) =
            if terminal == StopTerminal::Publish && observed.is_none() && !keeps_carried {
                self.drop_carried_prompts(
                    session_id,
                    expected.and_then(|target| target.lease.as_ref()),
                    true,
                    claim,
                )
            } else {
                (false, None)
            };
        let terminal = if carried && !debt_publishes {
            let reason = "user_stopped";
            let initiator = orphan
                .as_ref()
                .and_then(|owed| owed.initiator.clone())
                .or_else(|| initiator.clone());
            let persisted = super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                &Event::Stopped {
                    reason: reason.into(),
                    initiator: initiator.clone(),
                },
            )
            .1;
            if persisted {
                StopTerminal::Published
            } else {
                #[cfg(test)]
                if let Some(hook) = self.claim_reopen_hook.lock().unwrap().take() {
                    hook();
                }
                // Reopen first, then see whether the lease retired: a retired
                // lease has no retry, so whoever wins its debt owns the Stopped.
                if let Some(lease) = &lease {
                    lease.reopen_published_claim();
                }
                match &lease {
                    Some(lease) => self.park_if_retired(session_id, lease),
                    None => {
                        lock_recover(&self.orphan_stops)
                            .entry(session_id.to_string())
                            .or_insert(OrphanStop::with_initiator(reason, initiator));
                    }
                }
                terminal
            }
        } else {
            terminal
        };
        // Close the request lane before inspecting lifecycle state. Pending
        // spawns must observe the stop while they still wait on submission or
        // instance guards; admitted launches are cancelled by their Lease.
        let _stop_request = if observed.is_some() {
            None
        } else if cancel_pending {
            Some(
                self.begin_stop_request_with(
                    session_id,
                    stop_reason,
                    expected.and_then(|target| target.lease.as_ref()),
                    expected.is_some(),
                    terminal,
                    initiator.as_deref(),
                )
                .await,
            )
        } else {
            Some(
                self.begin_retirement_request(
                    session_id,
                    expected.and_then(|target| target.lease.as_ref()),
                )
                .await,
            )
        };
        // Same lock order as `begin_resume`, so a resume cannot slip between
        // the decision and the handle removal.
        let mut workers = self.workers.lock().await;
        let decision = {
            let mut lifecycle = lock_recover(&self.lifecycle);
            // Worker events take their seq under this lock, so none lands past the check.
            if observed.is_some_and(|observed| {
                lifecycle.running(session_id).is_none_or(|(lease, _)| {
                    &lease != observed.lease || lease.admissions() != observed.admissions
                }) || observed
                    .latest_seq
                    .is_some_and(|seq| self.latest_seq(session_id) != seq)
            }) {
                return Err(SupervisorError::Superseded(session_id.into()));
            }
            if let Some(target) = expected {
                if !lifecycle.prepare_captured_stop(session_id, target.lease.as_ref()) {
                    return Err(SupervisorError::TeardownPending(session_id.into()));
                }
            }
            if let Some(target) = expected.filter(|target| target.journalled) {
                if let Some(lease) = &target.lease {
                    if !lifecycle.require_retirement_ack(lease) {
                        return Err(SupervisorError::TeardownPending(session_id.into()));
                    }
                }
            }
            lifecycle.begin_stop_with_initiator(
                session_id,
                stop_reason,
                initiator.as_deref(),
                delete_adapter_state,
                terminal,
            )
        };
        match decision {
            StopDecision::TearDown { lease, identity } => {
                if let Some(target) = expected {
                    lease.record_prime(target.prime.clone());
                    for scope in &target.scopes {
                        lease.record_scope(scope.clone());
                    }
                } else {
                    match worker_registry::load_strict(session_id) {
                        Ok(Some(record)) => {
                            if identity.is_some_and(|identity| identity.owns_record(&record)) {
                                if lease.prime() == PrimeOwnership::Unresolved {
                                    lease.record_prime(PrimeOwnership::from_record(&record));
                                }
                                lease.record_scope(record.scope);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            warn!(target: "acp.supervisor", session = %session_id, %error,
                            "stop could not read worker record; retirement scope unknown")
                        }
                    }
                }
                if let Some(handle) = workers.get(session_id) {
                    if handle.lease != lease {
                        return Err(SupervisorError::TeardownPending(session_id.into()));
                    }
                    capture_adapter_route(&lease, &handle.client, identity);
                }
                if let Some(handle) = workers.remove(session_id) {
                    // No await separates removal from ownership transfer.
                    lease.retirement().record_worker(handle);
                }
                drop(workers);
                worker_registry::clear_restart_marker(session_id);
                retire_registered_clients(&self.lifecycle, &lease).await;
                let settlement = tear_down_lease(&*self.process_control, &lease, false).await;
                self.settle_sweeping_if_owed(&lease, settlement).await;
                Ok(())
            }
            StopDecision::CancelRequested => {
                // Attach admission already froze its original runner and scopes.
                // Never fill missing authority from a replacement's registry row.
                drop(workers);
                worker_registry::clear_restart_marker(session_id);
                debug!(target: "acp.supervisor", session = %session_id,
                        "shutdown: resume in flight; matching construction retains completion debt");
                Ok(())
            }
            StopDecision::AlreadyStopping => Ok(()),
            StopDecision::NotOwned => {
                let identity = match expected {
                    Some(target) => target.identity,
                    None => worker_registry::load_strict(session_id)
                        .ok()
                        .flatten()
                        .map(|record| RunnerIdentity::from_record(&record)),
                };
                let Some(identity) = identity else {
                    drop(workers);
                    return Err(SupervisorError::UnknownSession(session_id.into()));
                };
                let lease = {
                    let mut table = lock_recover(&self.lifecycle);
                    table.note_generation(session_id, identity.generation);
                    let lease = table.adopt_for_stop(session_id);
                    if let Some(lease) = &lease {
                        lease.record_runner(identity);
                        if let Some(target) = expected {
                            lease.record_prime(target.prime.clone());
                            for scope in &target.scopes {
                                lease.record_scope(scope.clone());
                            }
                        } else {
                            match worker_registry::load_strict(session_id) {
                                Ok(Some(record)) => {
                                    if identity.owns_record(&record) {
                                        lease.record_prime(PrimeOwnership::from_record(&record));
                                        lease.record_scope(record.scope);
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    warn!(target: "acp.supervisor", session = %session_id, %error,
                                    "stop could not read worker record; retirement scope unknown")
                                }
                            }
                        }
                        // Adopt first, then record the same stop reason/deletion debt.
                        let _ = table.begin_stop_with_initiator(
                            session_id,
                            stop_reason,
                            initiator.as_deref(),
                            delete_adapter_state,
                            terminal,
                        );
                    }
                    lease
                };
                drop(workers);
                worker_registry::clear_restart_marker(session_id);
                if let Some(lease) = lease {
                    retire_registered_clients(&self.lifecycle, &lease).await;
                    let settlement = tear_down_lease(&*self.process_control, &lease, false).await;
                    self.settle_sweeping_if_owed(&lease, settlement).await;
                }
                Ok(())
            }
        }
    }

    /// Drop every worker handle without killing the runners (daemon restart).
    pub async fn detach_all(&self) {
        let drained: Vec<(String, Lease, Arc<AcpClient>)> = {
            let mut workers = self.workers.lock().await;
            workers
                .drain()
                .map(|(id, handle)| {
                    let lease = handle.lease.clone();
                    let client = Arc::clone(&handle.client);
                    let identity = lease.spawned_runner().or_else(|| lease.previous_runner());
                    // Suppress EOF recovery now; stop receiving only after this client closes.
                    lease
                        .retirement()
                        .detaching
                        .store(true, std::sync::atomic::Ordering::Release);
                    retain_worker(&lease, handle, identity);
                    (id, lease, client)
                })
                .collect()
        };
        info!(target: "acp.supervisor", count = drained.len(),
                "detaching structured view workers; they continue running. Use `aoe acp stop` to terminate.");
        for (id, lease, client) in drained {
            debug!(target: "acp.supervisor", session = %id, "detaching");
            let _driver = lease.retirement().gate.lock().await;
            let _ = client.shutdown().await;
            lease.retirement().detach.cancel();
            let clients = lock_recover(&lease.retirement().clients).clone();
            if let Some(owned) = clients
                .iter()
                .flatten()
                .find(|owned| Arc::ptr_eq(&owned.client, &client))
            {
                owned
                    .shutdown_done
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            // Wait for the event already removed from inbound, not for EOF recovery.
            drop(lease.retirement().drain_event.lock().await);
            mark_adapter_route_retired(&lease);
            quiesce_retained_drain(&lease).await;
        }
    }

    pub(super) async fn settle_sweeping_if_owed(&self, lease: &Lease, settlement: Settlement) {
        settle_sweeping_if_owed(
            &self.process_control,
            &self.lifecycle,
            &self.worker_notify,
            StopPublication {
                workers: &self.workers,
                sink: &*self.sink,
                seqs: &self.next_seqs,
            },
            lease,
            settlement,
            CompletionPublisher::JoinDrain,
        )
        .await;
    }

    /// Publishes a `Stopped` owed with no lease. Admission settles it before
    /// installing a replacement, so an entry met under a live lease belongs to
    /// that lease's drain, which settles it before an in-place respawn: it
    /// stays owed here. The caller holds the worker gate.
    /// Returns false while the entry is still owed: a failed write, or a
    /// settle in flight elsewhere that may yet fail.
    pub(super) fn settle_orphan_stop(&self, session_id: &str) -> bool {
        let owed = lock_recover(&self.orphan_stops).contains_key(session_id);
        if owed && lock_recover(&self.lifecycle).phase(session_id) != WorkerPhase::Absent {
            return false;
        }
        settle_orphan_entry(
            &self.orphan_stops,
            self.sink.as_ref(),
            &self.next_seqs,
            session_id,
        )
    }

    /// Settles the `Stopped` owed for one session. False while it stays owed.
    pub(crate) async fn settle_owed_stop(&self, session_id: &str) -> bool {
        // The worker gate excludes admission between the lease check and the append.
        let _workers = self.workers.lock().await;
        self.settle_orphan_stop(session_id)
    }

    #[cfg(test)]
    fn finish_orphan_stop(&self, session_id: &str, settled: bool) {
        finish_orphan_entry(&self.orphan_stops, session_id, settled);
    }

    /// Drive every parked teardown once more.
    pub async fn retry_pending_teardowns(&self) {
        let owed: Vec<_> = lock_recover(&self.orphan_stops).keys().cloned().collect();
        for id in owed {
            // The worker gate excludes admission between the lease check and the append.
            let _workers = self.workers.lock().await;
            self.settle_orphan_stop(&id);
        }
        let ids = lock_recover(&self.lifecycle).retry_ids_after(TEARDOWN_ORPHAN_GRACE);
        for id in ids {
            let claim = lock_recover(&self.lifecycle).claim_retry(&id, TEARDOWN_ORPHAN_GRACE);
            let Some(claim) = claim else {
                continue;
            };
            // A constructor can disappear while its original handle is still installed.
            // Recover only the matching lease; a replacement never supplies our resources.
            {
                let mut workers = self.workers.lock().await;
                let current = lock_recover(&self.lifecycle).current_lease(&id);
                if current.as_ref() != Some(&claim.lease) {
                    continue;
                }
                if workers
                    .get(&id)
                    .is_some_and(|handle| handle.lease == claim.lease)
                {
                    if let Some(handle) = workers.remove(&id) {
                        capture_adapter_route(
                            &claim.lease,
                            &handle.client,
                            claim.identity.or_else(|| claim.lease.spawned_runner()),
                        );
                        claim.lease.retirement().record_worker(handle);
                    }
                }
            }
            retire_registered_clients(&self.lifecycle, &claim.lease).await;
            let identity = claim.identity.or_else(|| claim.lease.spawned_runner());
            let pid = identity.map(|identity| identity.pid);
            let native_unproven = claim.lease.prime() != PrimeOwnership::NotPrime
                || match worker_registry::load_strict(&id) {
                    Ok(Some(record)) => {
                        record.prime_runtime.is_some() || record.agent_key == "prime-agent"
                    }
                    Ok(None) => false,
                    Err(_) => true,
                };
            if !native_unproven
                && claim.attempts > TEARDOWN_RETRY_CAP
                && claim
                    .lease
                    .retirement_runners()
                    .all(|identity| !self.process_control.is_alive(identity))
            {
                warn!(
                    target: "acp.supervisor",
                    session = %id,
                    pid,
                    attempts = claim.attempts,
                    "runner is dead but its registry record could not be settled; releasing the session"
                );
                for identity in claim.lease.retirement_runners() {
                    self.process_control.forget(identity);
                }
                self.settle_sweeping_if_owed(&claim.lease, Settlement::Proven)
                    .await;
                continue;
            }
            match identity {
                // Loud for the first few ticks; past that the process is in the kernel's hands.
                Some(identity) if claim.attempts <= 3 => warn!(
                    target: "acp.supervisor",
                    session = %id,
                    pid = identity.pid,
                    attempt = claim.attempts,
                    "runner still alive after SIGKILL; retrying teardown"
                ),
                Some(identity) => debug!(
                    target: "acp.supervisor",
                    session = %id,
                    pid = identity.pid,
                    attempt = claim.attempts,
                    "runner still alive after SIGKILL; retrying teardown"
                ),
                None => warn!(
                    target: "acp.supervisor",
                    session = %id,
                    attempt = claim.attempts,
                    "teardown has no frozen runner identity"
                ),
            }
            let killed_before = claim.identity.is_some();
            let settlement =
                tear_down_lease(&*self.process_control, &claim.lease, killed_before).await;
            self.settle_sweeping_if_owed(&claim.lease, settlement).await;
        }
    }

    /// Consume a restart marker found outside the reaper; honored only for the
    /// newest generation known for the session.
    pub fn take_late_restart_marker(&self, session_id: &str) -> bool {
        let Some(Some(marker)) = worker_registry::claim_restart_marker(session_id) else {
            return false;
        };
        let on_disk = worker_registry::load(session_id)
            .ok()
            .flatten()
            .map_or(0, |r| r.generation);
        let known = lock_recover(&self.lifecycle)
            .last_generation(session_id)
            .max(on_disk);
        let honored = marker >= known;
        if !honored {
            debug!(
                target: "acp.supervisor",
                session = %session_id,
                marker,
                known,
                "discarding stale restart marker"
            );
        }
        honored
    }

    /// Tear down workers whose registry entry disappeared under a live handle;
    /// returns the sessions whose stop was a restart request.
    pub async fn reap_user_stopped(&self) -> Vec<String> {
        let requested: Vec<String> = self
            .workers
            .lock()
            .await
            .keys()
            .filter(|id| worker_registry::stop_requested(id))
            .cloned()
            .collect();
        for id in requested {
            if let Err(error) = self.shutdown(&id).await {
                warn!(target: "acp.supervisor", %id, %error, "requested worker stop remains unsettled");
            }
        }
        let mut restart_pending = Vec::new();
        for candidate in self.reap_candidates().await {
            let id = candidate.id.clone();
            if self.reap_candidate(candidate).await == Some(true) {
                restart_pending.push(id);
            }
        }
        restart_pending
    }

    /// Candidates with their containers probed, outside both locks and side by side.
    async fn reap_candidates(&self) -> Vec<ReapCandidate> {
        let candidates = self.disowned_candidates().await;
        let probed =
            futures_util::future::join_all(candidates.iter().map(|(_, container)| async {
                match container {
                    Some(name) => Some(probe_sandbox_container(name.clone()).await),
                    None => None,
                }
            }))
            .await;
        candidates
            .into_iter()
            .zip(probed)
            .map(|((candidate, _), container_state)| ReapCandidate {
                container_state,
                ..candidate
            })
            .collect()
    }

    /// Each candidate with the container worth probing: none when a stop or a restart of its
    /// runner was asked for, since the answer would be ignored.
    async fn disowned_candidates(&self) -> Vec<(ReapCandidate, Option<String>)> {
        let workers = self.workers.lock().await;
        let table = lock_recover(&self.lifecycle);
        workers
            .iter()
            .filter(|(_, h)| !is_test_worker(h))
            .filter_map(|(id, handle)| {
                let (lease, identity) = table.running(id)?;
                if !registry_disowns(id, identity) {
                    return None;
                }
                let generation = identity.map_or(0, |identity| identity.generation);
                let container = handle.container.clone().filter(|_| {
                    !worker_registry::stop_requested(id)
                        && worker_registry::peek_restart_marker(id) != Some(generation)
                });
                let candidate = ReapCandidate {
                    id: id.clone(),
                    lease,
                    identity,
                    container_state: None,
                };
                Some((candidate, container))
            })
            .collect()
    }

    /// Tear down one candidate; `None` when a newer epoch replaced it since the snapshot.
    async fn reap_candidate(&self, candidate: ReapCandidate) -> Option<bool> {
        let ReapCandidate {
            id,
            lease,
            identity,
            container_state,
        } = candidate;
        let is_restart = {
            let mut workers = self.workers.lock().await;
            let mut lifecycle = lock_recover(&self.lifecycle);
            if !lifecycle
                .running(&id)
                .is_some_and(|(running, _)| running == lease)
            {
                return None;
            }
            if workers.get(&id).is_some_and(|handle| handle.lease != lease) {
                return None;
            }
            let generation = identity.map_or(0, |identity| identity.generation);
            let restart = worker_registry::take_restart_marker(&id, generation);
            let reason = if restart {
                "restart_pending"
            } else {
                "user_stopped"
            };
            let _ = lifecycle.begin_stop(&id, reason, false);
            if let Some(handle) = workers.remove(&id) {
                capture_adapter_route(&lease, &handle.client, identity);
                lease.retirement().record_worker(handle);
            }
            restart
        };
        let reason = if is_restart {
            "restart_pending"
        } else {
            "user_stopped"
        };
        info!(target: "acp.supervisor", session = %id, reason,
                "registry entry gone while worker handle live; tearing down");
        if !is_restart
            && container_state == Some(ContainerState::Gone)
            && !worker_registry::stop_requested(&id)
        {
            super::publish_next_persisted(
                &*self.sink,
                &self.next_seqs,
                &id,
                &container_gone_error(),
            );
        }
        retire_registered_clients(&self.lifecycle, &lease).await;
        let settlement = tear_down_lease(&*self.process_control, &lease, false).await;
        self.settle_sweeping_if_owed(&lease, settlement).await;
        Some(is_restart)
    }
}

/// Retire only exact units captured by the matching producer/registry authority.
pub(super) async fn release_scope(control: &Arc<dyn ProcessControl>, lease: &Lease) -> bool {
    let control = Arc::clone(control);
    let id = lease.session_id().to_string();
    let scopes = lease.scopes();
    tokio::task::spawn_blocking(move || control.release_scope(&id, &scopes))
        .await
        .unwrap_or(false)
}

fn is_test_worker(handle: &WorkerHandle) -> bool {
    match handle.kind {
        WorkerKind::Runner { .. } | WorkerKind::Attached => false,
        #[cfg(test)]
        WorkerKind::Stdio => true,
    }
}

struct ReapCandidate {
    id: String,
    lease: Lease,
    identity: Option<RunnerIdentity>,
    container_state: Option<ContainerState>,
}

fn registry_disowns(session_id: &str, identity: Option<RunnerIdentity>) -> bool {
    match worker_registry::load_strict(session_id) {
        Ok(None) => true,
        Ok(Some(record)) => identity.is_some_and(|i| i.disowns_record(&record)),
        Err(_) => false,
    }
}

/// A cancelled launch may finish its handshake after a permanent stop was requested.
pub(super) async fn retire_client(
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    lease: &Lease,
    client: &Arc<AcpClient>,
    identity: Option<RunnerIdentity>,
) {
    lease.retirement().record_client(client, false);
    if lease.spawned_runner().is_none() {
        if let Some(identity) = identity {
            lease.record_runner(identity);
        }
    }
    // A registry observation never upgrades an existing weak current role.
    capture_adapter_route(lease, client, lease.spawned_runner());
    retire_registered_clients(lifecycle, lease).await;
}

fn capture_adapter_route(lease: &Lease, client: &Arc<AcpClient>, identity: Option<RunnerIdentity>) {
    if lease.adapter_route().is_some() {
        return;
    }
    let Some(identity) = identity.filter(|identity| identity.birth_fingerprint.is_some()) else {
        return;
    };
    let Ok(Some(record)) = worker_registry::load_strict(lease.session_id()) else {
        return;
    };
    if !identity.owns_record(&record) {
        return;
    }
    let Some(acp_id) = record.stored_acp_session_id else {
        return;
    };
    lease.record_adapter_route(crate::acp::runner_lifecycle::AdapterRetirementRoute {
        client: client.clone(),
        identity,
        acp_id,
        adapter: record.agent_key,
        gate: tokio::sync::Mutex::new(()),
        retired: std::sync::atomic::AtomicBool::new(false),
    });
}

fn mark_adapter_route_retired(lease: &Lease) {
    if let Some(route) = lease.adapter_route() {
        route
            .retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn service_adapter_delete_debt(lifecycle: &std::sync::Mutex<LifecycleTable>, lease: &Lease) {
    if !lock_recover(lifecycle).adapter_delete_pending(lease) {
        return;
    }
    let Some(route) = lease.adapter_route() else {
        warn!(target: "acp.protocol", session = lease.session_id(),
            "session/delete unavailable: original attested adapter route was not captured");
        lock_recover(lifecycle).adapter_delete_handled(lease);
        return;
    };
    let _attempt = route.gate.lock().await;
    if !lock_recover(lifecycle).adapter_delete_pending(lease) {
        return;
    }
    let session_id = lease.session_id();
    let acp_id = &route.acp_id;
    let adapter = &route.adapter;
    let started = Instant::now();
    let outcome = if route.retired.load(std::sync::atomic::Ordering::SeqCst) {
        DeleteSessionOutcome::Failed("original adapter connection already retired".into())
    } else {
        match worker_registry::load_strict(session_id) {
            Ok(Some(record)) if route.identity.owns_record(&record) => {
                route.client.delete_session(acp_id.clone()).await
            }
            _ => DeleteSessionOutcome::Failed(
                "original adapter route is unavailable or its registry owner changed".into(),
            ),
        }
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match outcome {
        DeleteSessionOutcome::Deleted => debug!(
            target: "acp.protocol",
            session = %session_id,
            adapter = %adapter,
            acp_session_id = %acp_id,
            elapsed_ms,
            "session/delete RPC succeeded"
        ),
        DeleteSessionOutcome::UnsupportedMethod => debug!(
            target: "acp.protocol",
            session = %session_id,
            adapter = %adapter,
            acp_session_id = %acp_id,
            "adapter does not support session/delete; proceeding to SIGTERM"
        ),
        DeleteSessionOutcome::TimedOut => warn!(
            target: "acp.protocol",
            session = %session_id,
            adapter = %adapter,
            acp_session_id = %acp_id,
            elapsed_ms,
            "session/delete RPC timed out; proceeding to SIGTERM"
        ),
        DeleteSessionOutcome::Failed(msg) => warn!(
            target: "acp.protocol",
            session = %session_id,
            adapter = %adapter,
            acp_session_id = %acp_id,
            elapsed_ms,
            "session/delete RPC failed: {msg}; proceeding to SIGTERM"
        ),
    }
    lock_recover(lifecycle).adapter_delete_handled(lease);
}

/// Signal only the frozen runner identity and prove it gone.
/// SIGTERM and SIGKILL have bounded waits before settling its record.
pub(super) async fn tear_down_runner(
    control: &dyn ProcessControl,
    session_id: &str,
    identity: Option<RunnerIdentity>,
) -> Settlement {
    tear_down_runner_from(control, session_id, identity, false).await
}

/// `killed_before` skips straight to SIGKILL for a process that already ignored a full escalation.
async fn tear_down_runner_from(
    control: &dyn ProcessControl,
    session_id: &str,
    identity: Option<RunnerIdentity>,
    killed_before: bool,
) -> Settlement {
    let Some(identity) = identity else {
        return match worker_registry::load_strict(session_id) {
            Ok(None) => Settlement::Proven,
            _ => Settlement::Unproven(None),
        };
    };
    if worker_registry::load_strict(session_id)
        .ok()
        .flatten()
        .is_some_and(|record| record.pid == identity.pid && !identity.owns_record(&record))
    {
        return Settlement::Unproven(Some(identity));
    }
    let pid = identity.pid;
    if !killed_before {
        // Sent even to a dead leader: its group's descendants still need the signal.
        control.terminate_group(identity);
        wait_for_exit(control, identity, TEARDOWN_TERM_GRACE).await;
    }
    if control.is_alive(identity) {
        if !killed_before {
            warn!(
                target: "acp.supervisor",
                session = %session_id,
                pid,
                "runner ignored SIGTERM; escalating to SIGKILL"
            );
        }
        control.kill_group(identity);
        wait_for_exit(control, identity, TEARDOWN_KILL_GRACE).await;
    }
    if control.is_alive(identity) {
        warn!(
            target: "acp.supervisor",
            session = %session_id,
            pid,
            "runner survived SIGKILL; holding the session until it exits"
        );
        return Settlement::Unproven(Some(identity));
    }
    let cleanup = match worker_registry::load_strict(session_id) {
        Ok(Some(record)) if identity.owns_record(&record) => Some(record),
        Ok(Some(record)) if identity.disowns_record(&record) => None,
        Ok(None) => None,
        _ => return Settlement::Unproven(Some(identity)),
    };
    if let Some(record) = cleanup {
        if !matches!(
            tokio::task::spawn_blocking(move || worker_registry::cleanup_runtime(&record)).await,
            Ok(Ok(()))
        ) {
            warn!(target: "acp.supervisor", session = %session_id, "native runtime termination unproven; retaining registry route");
            return Settlement::Unproven(Some(identity));
        }
    }
    if !worker_registry::delete_if_owned_by(session_id, identity) {
        warn!(
            target: "acp.supervisor",
            session = %session_id,
            pid,
            "runner exited but its registry record could not be read; retrying settlement"
        );
        return Settlement::Unproven(Some(identity));
    }
    control.forget(identity);
    Settlement::Proven
}

/// Polls on the tokio clock so paused-time tests advance through the grace.
pub(super) async fn wait_for_exit(
    control: &dyn ProcessControl,
    identity: RunnerIdentity,
    grace: Duration,
) {
    let deadline = tokio::time::Instant::now() + grace;
    while control.is_alive(identity) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(TEARDOWN_POLL).await;
    }
}

pub(super) fn settle_lease(
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    notify: &tokio::sync::Notify,
    lease: &Lease,
    settlement: Settlement,
) {
    lock_recover(lifecycle).settle(lease, settlement);
    notify.notify_waiters();
}

pub(super) struct StopPublication<'a, S> {
    pub(super) workers: &'a super::Workers,
    pub(super) sink: &'a S,
    pub(super) seqs: &'a super::SeqMap,
}

/// Scope retirement precedes Proven; a failed stop preserves cleanup debt and authority.
pub(super) async fn settle_sweeping_if_owed<S: BroadcastSink>(
    control: &Arc<dyn ProcessControl>,
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    notify: &tokio::sync::Notify,
    publication: StopPublication<'_, S>,
    lease: &Lease,
    settlement: Settlement,
    publisher: CompletionPublisher,
) {
    if lease.is_borrowed_attach() {
        return;
    }
    let StopPublication {
        workers,
        sink,
        seqs,
    } = publication;
    let _driver = lease.retirement().gate.lock().await;
    if lock_recover(lifecycle)
        .current_lease(lease.session_id())
        .as_ref()
        != Some(lease)
    {
        return;
    }
    lease.owe_stop_completion(None);
    retire_registered_clients_locked(lifecycle, lease).await;
    if matches!(publisher, CompletionPublisher::JoinDrain) {
        quiesce_retained_drain(lease).await;
    }
    // Share admission's workers gate; call the sink without the lifecycle mutex.
    let workers_gate = workers.lock().await;
    if lock_recover(lifecycle)
        .current_lease(lease.session_id())
        .as_ref()
        != Some(lease)
    {
        return;
    }
    if workers_gate
        .get(lease.session_id())
        .is_some_and(|handle| handle.lease != *lease)
    {
        drop(workers_gate);
        settle_lease(
            lifecycle,
            notify,
            lease,
            Settlement::Unproven(lease.spawned_runner()),
        );
        return;
    }
    if !finish_stop_completion(sink, seqs, lease) {
        drop(workers_gate);
        settle_lease(
            lifecycle,
            notify,
            lease,
            Settlement::Unproven(lease.spawned_runner()),
        );
        return;
    }
    drop(workers_gate);
    // Logical completion is final even if a physical proof needs another tick.
    if settlement != Settlement::Proven {
        settle_lease(lifecycle, notify, lease, settlement);
        return;
    }
    let Some(owed) = lock_recover(lifecycle).sweep_owed(lease) else {
        return;
    };
    let mut empty = if owed {
        release_scope(control, lease).await
    } else {
        let control = Arc::clone(control);
        let id = lease.session_id().to_owned();
        let scopes = lease.scopes();
        tokio::task::spawn_blocking(move || control.scopes_stopped(&id, &scopes))
            .await
            .unwrap_or(false)
    };
    if empty {
        let prime = lease.prime();
        empty = matches!(
            tokio::task::spawn_blocking(move || prime.retire()).await,
            Ok(Ok(()))
        );
    }
    // Recheck frozen respawn authority under admission exclusion after physical proof.
    let _workers_gate = workers.lock().await;
    let mut table = lock_recover(lifecycle);
    if table.current_lease(lease.session_id()).as_ref() != Some(lease) {
        return;
    }
    let unproven_runner = lease
        .retirement_runners()
        .find(|identity| identity.birth_fingerprint.is_none() || control.is_alive(*identity));
    let settlement = if empty && unproven_runner.is_none() {
        Settlement::Proven
    } else {
        Settlement::Unproven(unproven_runner.or_else(|| lease.spawned_runner()))
    };
    table.settle(lease, settlement);
    drop(table);
    notify.notify_waiters();
}

/// A `Stopped` owed with no lease. `in_flight` marks a settle claimed by one
/// consumer; `reason` is what the settle publishes.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OrphanStop {
    pub(super) in_flight: bool,
    pub(super) reason: &'static str,
    pub(super) initiator: Option<String>,
}

impl OrphanStop {
    pub(super) fn owed(reason: &'static str) -> Self {
        Self::with_initiator(reason, None)
    }

    pub(super) fn with_initiator(reason: &'static str, initiator: Option<String>) -> Self {
        Self {
            in_flight: false,
            reason,
            initiator,
        }
    }
}

pub(super) type OrphanStops = std::sync::Mutex<std::collections::HashMap<String, OrphanStop>>;

/// Claims and publishes the `Stopped` owed in `orphans` for `session_id`.
/// False while it is still owed: a failed write, or a claim held elsewhere.
pub(super) fn settle_orphan_entry<S: BroadcastSink + ?Sized>(
    orphans: &OrphanStops,
    sink: &S,
    seqs: &super::SeqMap,
    session_id: &str,
) -> bool {
    let (claimed, reason, initiator) = match lock_recover(orphans).get_mut(session_id) {
        None => return true,
        Some(owed) => (
            !std::mem::replace(&mut owed.in_flight, true),
            owed.reason,
            owed.initiator.clone(),
        ),
    };
    if !claimed {
        return false;
    }
    let settled = super::publish_next_persisted(
        sink,
        seqs,
        session_id,
        &Event::Stopped {
            reason: reason.into(),
            initiator,
        },
    )
    .1;
    finish_orphan_entry(orphans, session_id, settled);
    settled
}

/// Ends a claimed settle. A failed one re-parks only an entry a forget has
/// not removed meanwhile.
fn finish_orphan_entry(orphans: &OrphanStops, session_id: &str, settled: bool) {
    let mut orphans = lock_recover(orphans);
    if settled {
        orphans.remove(session_id);
    } else if let Some(owed) = orphans.get_mut(session_id) {
        owed.in_flight = false;
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::Launcher;
    use super::super::{AcpWorkerState, ResumeKind, ResumeReservationOutcome};
    use super::*;
    use crate::acp::acp_client::{AcpError, SpawnConfig};
    use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
    use crate::acp::state::AcpSessionId;
    use std::sync::Arc;

    #[tokio::test]
    #[serial_test::serial]
    async fn detach_keeps_workers_publishing_until_their_clients_close() {
        let (_home, _temp) = isolate_home();
        let (sink, store, mut frames, _db) = channel_sink();
        let supervisor = Supervisor::new(sink);
        let mut sources = Vec::new();
        for id in ["s-detach-first", "s-detach-second"] {
            let lease = supervisor.test_install_stdio(id).await;
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let task = supervisor.start_drain_task(id.into(), lease.clone(), rx, None);
            supervisor
                .workers
                .lock()
                .await
                .get_mut(id)
                .unwrap()
                .drain_task = task;
            sources.push((id, lease, tx));
        }
        let mut closing = Vec::new();
        for (_, lease, _) in &sources {
            closing.push(lease.retirement().gate.lock().await);
        }
        let detach = supervisor.detach_all();
        tokio::pin!(detach);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(detach.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(supervisor.workers.lock().await.is_empty());

        for (id, _, tx) in &sources {
            tx.try_send(Event::AgentMessageChunk {
                text: (*id).into(),
                message_id: None,
            })
            .unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv())
                .await
                .expect("a worker still waiting for shutdown must publish")
                .unwrap();
            assert_eq!(frame.session_id, *id);
            assert!(matches!(
                store.replay_from(id, 0).as_slice(),
                [(1, Event::AgentMessageChunk { text, .. })] if text == *id
            ));
        }
        drop(closing);
        tokio::time::timeout(Duration::from_secs(5), detach)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn retained_drain_custody_ends_when_the_join_slot_is_quiesced() {
        let resources = RetirementResources::default();
        assert!(!resources.has_retained_drain());
        let task = tokio::spawn(std::future::pending::<()>());
        let retained = Arc::new(tokio::sync::Mutex::new(Some(task)));
        *lock_recover(&resources.drain) = Some(retained.clone());
        assert!(resources.has_retained_drain());
        let mut joining = retained.lock().await;
        assert!(
            resources.has_retained_drain(),
            "joining cannot block the original publisher"
        );
        let task = joining.as_mut().unwrap();
        task.abort();
        let _ = task.await;
        joining.take();
        drop(joining);
        assert!(
            !resources.has_retained_drain(),
            "an empty retained slot is not publication custody"
        );
    }

    struct CompletionAppendFailure {
        inner: Arc<super::super::ChannelSink>,
        fail_stopped: bool,
        failed: std::sync::atomic::AtomicBool,
    }

    impl BroadcastSink for CompletionAppendFailure {
        fn publish(&self, id: &str, seq: u64, event: &Event) {
            self.inner.publish(id, seq, event);
        }

        fn publish_persisted(&self, id: &str, seq: u64, event: &Event) -> bool {
            let rejects = if self.fail_stopped {
                matches!(event, Event::Stopped { .. })
            } else {
                matches!(event, Event::BackgroundAgentCompleted { .. })
            };
            if rejects && !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return false;
            }
            self.inner.publish_persisted(id, seq, event)
        }

        fn unresolved_background_task_ids(&self, id: &str) -> Vec<String> {
            self.inner.unresolved_background_task_ids(id)
        }

        fn unresolved_workflow_run_ids(&self, id: &str) -> Vec<String> {
            self.inner.unresolved_workflow_run_ids(id)
        }

        fn unresolved_background_agent_ids(&self, id: &str) -> Vec<String> {
            self.inner.unresolved_background_agent_ids(id)
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn carried_prompts_get_exactly_one_stopped_from_a_stop_and_a_pending_debt() {
        let _home = isolate_home();
        for debt_first in [true, false] {
            let (sink, store, _rx, _store_tmp) = channel_sink();
            let sup = Supervisor::new(sink);
            let id = "one-owner-of-stopped";
            let (client, _client_tx) =
                crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
            sup.test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            let lease = sup.test_current_lease(id).expect("worker installed");
            let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
            lease.set_carried_prompts(carried.clone());
            if debt_first {
                lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
            }
            sup.shutdown(id).await.unwrap();
            sup.retry_pending_teardowns().await;
            let stopped: Vec<_> = store
                .replay_from(id, 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    Event::Stopped { reason, .. } => Some(reason),
                    _ => None,
                })
                .collect();
            assert_eq!(stopped, ["user_stopped"], "debt_first: {debt_first}");
            assert!(carried.take().is_empty());
        }
    }

    /// A second stop arriving while the first's `Stopped` write is paused
    /// finds the claim, and a failed write is retried once from the orphans.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_second_stop_during_a_paused_stopped_write_leaves_one_stopped() {
        enum Pause {
            /// The inline `Stopped` write itself.
            Write,
            /// A failed write, before its claim is reopened.
            ClaimReopen,
        }
        struct Case {
            name: &'static str,
            fail_write: bool,
            pause: Pause,
            /// A teardown pass runs while the write is paused.
            retry_mid_write: bool,
            retries_after: usize,
        }
        let cases = [
            Case {
                name: "second stop mid-write publishes nothing",
                fail_write: false,
                pause: Pause::Write,
                retry_mid_write: true,
                retries_after: 1,
            },
            Case {
                name: "failed write after retirement is retried from the orphans",
                fail_write: true,
                pause: Pause::Write,
                retry_mid_write: false,
                retries_after: 1,
            },
            Case {
                name: "lease retiring before the claim reopens",
                fail_write: true,
                pause: Pause::ClaimReopen,
                retry_mid_write: false,
                retries_after: 2,
            },
        ];
        let _home = isolate_home();
        for case in cases {
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let paused: Box<dyn FnOnce() + Send> = Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            let (write_hook, reopen_hook): (Box<dyn FnOnce() + Send>, _) = match case.pause {
                Pause::Write => (paused, None),
                Pause::ClaimReopen => (Box::new(|| {}), Some(paused)),
            };
            let sink = Arc::new(StoppedHook {
                inner,
                hook: std::sync::Mutex::new(Some(write_hook)),
                fail_hooked_write: case.fail_write,
            });
            let sup = Arc::new(Supervisor::new(sink));
            let id = "paused-stopped-write";
            let (client, _client_tx) =
                crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            lease.set_carried_prompts(crate::acp::acp_client::CarriedPrompts::for_test(&["a"]));
            if let Some(hook) = reopen_hook {
                *sup.claim_reopen_hook.lock().unwrap() = Some(hook);
            }
            let first = {
                let sup = Arc::clone(&sup);
                tokio::spawn(async move { sup.shutdown(id).await })
            };
            tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
                .await
                .unwrap();
            // The first stop is paused with its claim recorded.
            sup.shutdown(id).await.unwrap();
            if case.retry_mid_write {
                sup.retry_pending_teardowns().await;
            }
            release_tx.send(()).unwrap();
            // The second stop already tore the worker down.
            let _ = first.await.unwrap();
            for _ in 0..case.retries_after {
                sup.retry_pending_teardowns().await;
            }
            let stopped: Vec<_> = store
                .replay_from(id, 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    Event::Stopped { reason, .. } => Some(reason),
                    _ => None,
                })
                .collect();
            assert_eq!(stopped, ["user_stopped"], "{}", case.name);
        }
    }

    /// A stop racing the abandon, mid-write, finds nothing left to own.
    #[tokio::test]
    #[serial_test::serial]
    async fn abandoning_carried_prompts_excludes_a_concurrent_stop() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (raced_tx, raced_rx) = std::sync::mpsc::channel();
        let racer = carried.clone();
        let sink = Arc::new(StoppedHook {
            inner,
            hook: std::sync::Mutex::new(Some(Box::new(move || {
                std::thread::spawn(move || {
                    started_tx.send(()).unwrap();
                    let _ = raced_tx.send(racer.close_and_clear());
                });
                // The racer is running; it can finish only after the write.
                started_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the racing stop starts");
            }))),
            fail_hooked_write: false,
        });
        let sup = Supervisor::new(sink);
        sup.abandon_carried_prompts("racing-stop", &carried);
        let owned = raced_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the racing stop finishes once the write does");
        assert!(!owned, "a second owner");
        let stopped = store
            .replay_from("racing-stop", 0)
            .into_iter()
            .filter(|(_, event)| matches!(event, Event::Stopped { .. }))
            .count();
        assert_eq!(stopped, 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_inline_published_stop_leaves_no_second_stopped_to_a_pending_debt() {
        let _home = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let id = "inline-published";
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Published);
        sup.shutdown(id).await.unwrap();
        let stopped = store
            .replay_from(id, 0)
            .into_iter()
            .filter(|(_, event)| matches!(event, Event::Stopped { .. }))
            .count();
        assert_eq!(stopped, 0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_stale_stop_leaves_a_replacements_carried_prompts_alone() {
        let _home = isolate_home();
        for stale in [true, false] {
            let (sink, store, _rx, _store_tmp) = channel_sink();
            let sup = Supervisor::new(sink);
            let id = "stale-stop";
            let fake = || crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
            let (client, _tx_a) = fake();
            let retired = sup
                .test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            sup.test_remove_worker(id).await;
            let (client, _tx_b) = fake();
            let current = sup
                .test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
            current.set_carried_prompts(carried.clone());
            let target = RetirementTarget {
                lease: Some(if stale { retired } else { current }),
                identity: None,
                scopes: Vec::new(),
                prime: crate::acp::runner_lifecycle::PrimeOwnership::NotPrime,
                journalled: false,
            };
            let result = sup
                .shutdown_captured_and_wait(id, &target, std::time::Duration::from_secs(5))
                .await;
            let stopped = store
                .replay_from(id, 0)
                .into_iter()
                .filter(|(_, event)| matches!(event, Event::Stopped { .. }))
                .count();
            if stale {
                assert!(result.is_err(), "{result:?}");
                assert!(!carried.is_empty());
                assert_eq!(stopped, 0);
            } else {
                result.unwrap();
                assert!(carried.is_empty());
                assert_eq!(stopped, 1);
            }
        }
    }

    /// A failed abandon append is retried once: by the periodic pass with no
    /// lease, or through the lease's stop debt.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_abandon_append_is_retried_once() {
        let _home = isolate_home();
        for with_lease in [false, true] {
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let sink = Arc::new(CompletionAppendFailure {
                inner,
                fail_stopped: true,
                failed: std::sync::atomic::AtomicBool::new(false),
            });
            let sup = Supervisor::new(sink);
            let id = "abandoned-carried";
            let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
            if with_lease {
                let (client, _client_tx) =
                    crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
                let lease = sup
                    .test_install_handle(id, client, WorkerKind::Attached, None)
                    .await;
                sup.abandon_carried_prompts(id, &carried);
                let debt = lease.pending_stop_completion().expect("Stopped is owed");
                assert_eq!(debt.terminal, StopTerminal::Publish);
                sup.shutdown(id).await.unwrap();
            } else {
                sup.abandon_carried_prompts(id, &carried);
            }
            sup.retry_pending_teardowns().await;
            let stopped = || {
                store
                    .replay_from(id, 0)
                    .into_iter()
                    .filter(|(_, event)| matches!(event, Event::Stopped { .. }))
                    .count()
            };
            assert_eq!(stopped(), 1, "with_lease: {with_lease}");
            assert!(carried.is_empty());
            sup.retry_pending_teardowns().await;
            assert_eq!(stopped(), 1, "with_lease: {with_lease}");
        }
    }

    /// A lease retiring during a failed abandon write hands its Stopped debt
    /// to the orphan retry, once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_lease_retiring_during_a_failed_abandon_write_is_retried_once() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let sink = Arc::new(StoppedHook {
            inner,
            hook: std::sync::Mutex::new(Some(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }))),
            fail_hooked_write: true,
        });
        let sup = Arc::new(Supervisor::new(sink));
        let id = "abandon-retired";
        let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        sup.test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let abandon = {
            let (sup, carried) = (Arc::clone(&sup), carried.clone());
            tokio::task::spawn_blocking(move || sup.abandon_carried_prompts(id, &carried))
        };
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();
        sup.test_remove_worker(id).await;
        release_tx.send(()).unwrap();
        abandon.await.unwrap();
        sup.retry_pending_teardowns().await;
        sup.retry_pending_teardowns().await;
        let stopped = store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, event)| match event {
                Event::Stopped { reason, .. } => Some(reason),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stopped, ["user_stopped"]);
    }

    /// Deleting a session drops its owed `Stopped`.
    #[tokio::test]
    #[serial_test::serial]
    async fn forgetting_a_session_drops_its_orphaned_stopped() {
        let _home = isolate_home();
        let (inner, _store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(inner);
        let id = "orphan-deleted";
        lock_recover(&sup.orphan_stops).insert(id.into(), OrphanStop::owed("user_stopped"));
        sup.forget_session(id).unwrap();
        assert!(lock_recover(&sup.orphan_stops).is_empty());
    }

    /// A failed append of an orphaned `Stopped`, from a stop's inline write
    /// or the periodic drain, stays owed for the next pass, which publishes
    /// it once.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_orphan_append_keeps_the_stopped_owed() {
        let _home = isolate_home();
        for via_stop in [true, false] {
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let sink = Arc::new(CompletionAppendFailure {
                inner,
                fail_stopped: true,
                failed: std::sync::atomic::AtomicBool::new(false),
            });
            let sup = Supervisor::new(sink.clone());
            let id = "orphan-append-failure";
            lock_recover(&sup.orphan_stops).insert(
                id.into(),
                OrphanStop::with_initiator("user_stopped", Some("reaper".into())),
            );
            if via_stop {
                let _ = sup.shutdown(id).await;
            } else {
                sup.retry_pending_teardowns().await;
            }
            assert!(
                sink.failed.load(std::sync::atomic::Ordering::SeqCst),
                "via_stop: {via_stop}"
            );
            assert!(lock_recover(&sup.orphan_stops).contains_key(id));
            assert!(store.replay_from(id, 0).is_empty());
            sup.retry_pending_teardowns().await;
            assert!(lock_recover(&sup.orphan_stops).is_empty());
            let stopped: Vec<_> = store
                .replay_from(id, 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    Event::Stopped { initiator, .. } => Some(initiator),
                    _ => None,
                })
                .collect();
            assert_eq!(stopped, vec![Some("reaper".into())], "via_stop: {via_stop}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_user_stop_supersedes_a_non_user_orphan() {
        let _home = isolate_home();
        let (sink, store, _rx, _tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let id = "orphan-user-stop-supersedes-rate-limit";
        lock_recover(&sup.orphan_stops).insert(id.into(), OrphanStop::owed("rate_limited"));

        sup.shutdown_and_wait_with_policy(
            id,
            Duration::from_secs(5),
            false,
            None,
            Some("cos-reaper".into()),
        )
        .await
        .expect("workerless user stop");

        assert!(store.replay_from(id, 0).iter().any(|(_, event)| {
            matches!(
                event,
                Event::Stopped { reason, initiator }
                    if reason == "user_stopped" && initiator.as_deref() == Some("cos-reaper")
            )
        }));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn force_end_does_not_discard_an_attributed_orphan() {
        let _home = isolate_home();
        let (sink, store, _rx, _tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let id = "orphan-force-end";
        lock_recover(&sup.orphan_stops).insert(
            id.into(),
            OrphanStop::with_initiator("user_stopped", Some("reaper".into())),
        );
        sup.force_end_turn(id).await;
        sup.retry_pending_teardowns().await;
        assert!(store.replay_from(id, 0).iter().any(|(_, event)| matches!(
            event,
            Event::Stopped { reason, initiator }
                if reason == "user_stopped" && initiator.as_deref() == Some("reaper")
        )));
    }

    /// One consumer owns an orphan at a time, and a forget mid-settle sticks.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_orphaned_stopped_has_one_owner_and_a_forget_sticks() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(inner);
        let id = "orphan-owned";
        lock_recover(&sup.orphan_stops).insert(
            id.into(),
            OrphanStop {
                in_flight: true,
                ..OrphanStop::owed("user_stopped")
            },
        );
        // A settle is in flight: neither another drain nor a stop takes it.
        sup.settle_orphan_stop(id);
        let _ = sup.shutdown(id).await;
        assert!(store.replay_from(id, 0).is_empty());
        // A failed settle re-parks its entry, unless a forget removed it.
        sup.finish_orphan_stop(id, false);
        assert_eq!(
            lock_recover(&sup.orphan_stops).get(id),
            Some(&OrphanStop::owed("user_stopped"))
        );
        sup.forget_session(id).unwrap();
        lock_recover(&sup.orphan_stops).insert(
            id.into(),
            OrphanStop {
                in_flight: true,
                ..OrphanStop::owed("user_stopped")
            },
        );
        sup.forget_session(id).unwrap();
        sup.finish_orphan_stop(id, false);
        assert!(lock_recover(&sup.orphan_stops).is_empty());
    }

    /// Admission waits for the drain's lease check and append, so the old
    /// `Stopped` never lands after the replacement exists.
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn the_orphan_drain_holds_the_admission_gate_through_its_append() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let sup = Arc::new(Supervisor::new(inner));
        let id = "orphan-admission";
        lock_recover(&sup.orphan_stops).insert(id.into(), OrphanStop::owed("user_stopped"));
        let gate = sup.workers.lock().await;
        let drain = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move { sup.retry_pending_teardowns().await })
        };
        tokio::task::yield_now().await;
        // Admission lands while the drain waits on the gate.
        lock_recover(&sup.lifecycle)
            .admit(id, ResumeKind::Spawn)
            .unwrap();
        drop(gate);
        drain.await.unwrap();
        assert!(store.replay_from(id, 0).is_empty());
    }

    /// An entry met under a live lease stays owed for that lease's drain: the
    /// pass neither publishes it nor drops it.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_teardown_pass_leaves_an_orphan_owed_under_a_live_lease() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(inner);
        let id = "orphan-live-lease";
        lock_recover(&sup.orphan_stops).insert(id.into(), OrphanStop::owed("user_stopped"));
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        sup.test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        sup.retry_pending_teardowns().await;
        assert_eq!(
            lock_recover(&sup.orphan_stops).get(id),
            Some(&OrphanStop::owed("user_stopped"))
        );
        assert!(store.replay_from(id, 0).is_empty());
    }

    async fn admit_replacement(
        sup: &Supervisor<impl BroadcastSink>,
        id: &str,
    ) -> super::super::ResumeReservation {
        match sup
            .begin_resume(
                id,
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await
        {
            Ok(ResumeReservationOutcome::Reserved(reservation)) => reservation,
            other => panic!("expected an admission, got {:?}", other.map(|_| ())),
        }
    }

    fn stopped_count(store: &crate::acp::event_store::EventStore, id: &str) -> usize {
        store
            .replay_from(id, 0)
            .into_iter()
            .filter(|(_, event)| matches!(event, Event::Stopped { .. }))
            .count()
    }

    /// An idle replacement still gets the old turns' `Stopped` ahead of its
    /// own first event, once, whether or not the drain runs afterwards.
    #[tokio::test]
    #[serial_test::serial]
    async fn admitting_a_replacement_settles_the_orphaned_stopped_first() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(inner);
        let id = "orphan-admit";
        lock_recover(&sup.orphan_stops).insert(id.into(), OrphanStop::owed("user_stopped"));
        let _reservation = admit_replacement(&sup, id).await;
        assert!(lock_recover(&sup.orphan_stops).is_empty());
        sup.publish_next(id, &crate::acp::state::test_support::prompt("first turn"));
        sup.retry_pending_teardowns().await;
        let kinds: Vec<_> = store
            .replay_from(id, 0)
            .into_iter()
            .map(|(_, event)| matches!(event, Event::Stopped { .. }))
            .collect();
        assert_eq!(kinds.first(), Some(&true), "{kinds:?}");
        assert_eq!(stopped_count(&store, id), 1);
    }

    /// Admission and the drain contend for one gate: whichever wins, the
    /// `Stopped` is published once.
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn admission_racing_the_orphan_drain_publishes_one_stopped() {
        let _home = isolate_home();
        for drain_first in [true, false] {
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let sup = Arc::new(Supervisor::new(inner));
            let id = "orphan-race";
            lock_recover(&sup.orphan_stops).insert(id.into(), OrphanStop::owed("user_stopped"));
            let gate = sup.workers.lock().await;
            let drain = {
                let sup = Arc::clone(&sup);
                async move { sup.retry_pending_teardowns().await }
            };
            let admit = {
                let sup = Arc::clone(&sup);
                async move { admit_replacement(&*sup, id).await }
            };
            let (drain, admit) = if drain_first {
                let drain = tokio::spawn(drain);
                tokio::task::yield_now().await;
                (drain, tokio::spawn(admit))
            } else {
                let admit = tokio::spawn(admit);
                tokio::task::yield_now().await;
                (tokio::spawn(drain), admit)
            };
            tokio::task::yield_now().await;
            drop(gate);
            let (drained, reservation) = tokio::join!(drain, admit);
            drained.unwrap();
            let _reservation = reservation.unwrap();
            assert_eq!(stopped_count(&store, id), 1, "drain_first: {drain_first}");
            assert!(lock_recover(&sup.orphan_stops).is_empty());
        }
    }

    /// Admission is refused, retryably, while the old `Stopped` is unsettled:
    /// its write failed, or another settle holds the claim and may still
    /// fail. No lease is installed and the entry stays owed. Once settled, a
    /// retry admits and exactly one `Stopped` precedes the replacement.
    #[tokio::test]
    #[serial_test::serial]
    async fn admission_is_refused_until_the_orphaned_stopped_is_settled() {
        let _home = isolate_home();
        for claim_held in [false, true] {
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let sink = Arc::new(CompletionAppendFailure {
                inner,
                fail_stopped: !claim_held,
                failed: std::sync::atomic::AtomicBool::new(false),
            });
            let sup = Supervisor::new(sink.clone());
            let id = "orphan-admit-refused";
            lock_recover(&sup.orphan_stops).insert(
                id.into(),
                OrphanStop {
                    in_flight: claim_held,
                    ..OrphanStop::owed("user_stopped")
                },
            );
            let refused = sup
                .begin_resume(
                    id,
                    ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Automatic,
                )
                .await;
            assert!(
                matches!(refused, Err(SupervisorError::TeardownPending(_))),
                "claim_held: {claim_held}"
            );
            assert_eq!(
                sink.failed.load(std::sync::atomic::Ordering::SeqCst),
                !claim_held
            );
            assert!(lock_recover(&sup.lifecycle).current_lease(id).is_none());
            assert_eq!(
                lock_recover(&sup.orphan_stops).get(id),
                Some(&OrphanStop {
                    in_flight: claim_held,
                    ..OrphanStop::owed("user_stopped")
                }),
                "claim_held: {claim_held}"
            );
            assert_eq!(stopped_count(&store, id), 0);
            if claim_held {
                // The holder's write failed and re-parked the entry.
                sup.finish_orphan_stop(id, false);
            }
            let _reservation = admit_replacement(&sup, id).await;
            sup.publish_next(id, &crate::acp::state::test_support::prompt("first turn"));
            sup.retry_pending_teardowns().await;
            let kinds: Vec<_> = store
                .replay_from(id, 0)
                .into_iter()
                .map(|(_, event)| matches!(event, Event::Stopped { .. }))
                .collect();
            assert_eq!(kinds.first(), Some(&true), "{kinds:?}");
            assert_eq!(stopped_count(&store, id), 1, "claim_held: {claim_held}");
            assert!(lock_recover(&sup.orphan_stops).is_empty());
        }
    }

    /// The winner's claim is reopened for the retry when its write fails.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_stopped_write_for_carried_prompts_is_retried() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let sink = Arc::new(CompletionAppendFailure {
            inner,
            fail_stopped: true,
            failed: std::sync::atomic::AtomicBool::new(false),
        });
        let sup = Supervisor::new(sink.clone());
        let id = "failed-carried-stopped";
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        sup.test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        sup.test_current_lease(id)
            .expect("worker installed")
            .set_carried_prompts(crate::acp::acp_client::CarriedPrompts::for_test(&["a"]));
        sup.shutdown(id).await.unwrap();
        sup.retry_pending_teardowns().await;
        assert!(sink.failed.load(std::sync::atomic::Ordering::SeqCst));
        let stopped: Vec<_> = store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, event)| match event {
                Event::Stopped { reason, .. } => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(stopped, ["user_stopped"]);
    }

    /// A second stop finishing between the carrier's removal and the inline
    /// write finds the claim and publishes nothing.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_second_stop_after_the_carrier_is_cleared_publishes_nothing() {
        let _home = isolate_home();
        let (inner, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(inner.clone());
        let id = "claimed-in-carrier-lock";
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        lease.set_carried_prompts(crate::acp::acp_client::CarriedPrompts::for_test(&["a"]));
        let (seqs, racer_lease) = (Arc::clone(&sup.next_seqs), lease.clone());
        *sup.carried_cleared_hook.lock().unwrap() = Some(Box::new(move || {
            racer_lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
            assert!(finish_stop_completion(&*inner, &seqs, &racer_lease));
        }));
        sup.shutdown(id).await.unwrap();
        sup.retry_pending_teardowns().await;
        let stopped = store
            .replay_from(id, 0)
            .into_iter()
            .filter(
                |(_, event)| matches!(event, Event::Stopped { reason, .. } if reason == "user_stopped"),
            )
            .count();
        assert_eq!(stopped, 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_terminal_append_keeps_admission_fenced_without_replaying_durable_prefix() {
        let _home = isolate_home();
        for fail_stopped in [false, true] {
            let (inner, store, _rx, _store_tmp) = channel_sink();
            let sink = Arc::new(CompletionAppendFailure {
                inner,
                fail_stopped,
                failed: std::sync::atomic::AtomicBool::new(false),
            });
            let sup = Supervisor::new(sink.clone());
            let id = "failed-terminal-append";
            let (client, _client_tx) =
                crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
            sup.test_install_handle(id, client, WorkerKind::Attached, None)
                .await;
            sup.publish_next(
                id,
                &crate::acp::state::test_support::prompt("original turn"),
            );
            sup.publish_next(
                id,
                &Event::CancelRequested {
                    escalates_at: crate::time::Timestamp::now(),
                },
            );
            sup.publish_next(
                id,
                &Event::BackgroundTaskStarted {
                    task_id: "original-task".into(),
                    tool_call_id: None,
                    description: Some("work".into()),
                    workflow: None,
                    started_at: None,
                },
            );
            sup.publish_next(
                id,
                &Event::BackgroundAgentLaunched {
                    agent_id: "original-agent".into(),
                    tool_call_id: "original-tool".into(),
                    description: "background work".into(),
                    prompt: "work".into(),
                    model: "test-model".into(),
                    output_file: String::new(),
                    started_at: crate::time::Timestamp::now(),
                    workflow: None,
                },
            );
            sup.shutdown(id).await.unwrap();
            assert!(sink.failed.load(std::sync::atomic::Ordering::SeqCst));
            let prefix = store.replay_from(id, 0);
            assert_eq!(prefix.iter().filter(|(_, event)|
                matches!(event, Event::BackgroundTaskFinished { task_id, .. } if task_id == "original-task")).count(), 1);
            assert_eq!(prefix.iter().filter(|(_, event)|
                matches!(event, Event::BackgroundAgentCompleted { agent_id, .. } if agent_id == "original-agent")).count(),
                usize::from(fail_stopped));
            assert_eq!(
                prefix
                    .iter()
                    .filter(|(_, event)| matches!(event, Event::Stopped { .. }))
                    .count(),
                0
            );
            let pending = replay_control_state(&store, id);
            assert!(pending.turn_active && pending.cancelling);
            assert_eq!(
                lock_recover(&sup.lifecycle)
                    .admit(id, ResumeKind::Spawn)
                    .unwrap_err(),
                crate::acp::runner_lifecycle::AdmitError::TeardownPending,
            );
            sup.retry_pending_teardowns().await;
            let terminal_seqs = assert_stop_terminals(
                &store,
                id,
                "original-task",
                "original-agent",
                "user_stopped",
            );
            let completed = replay_control_state(&store, id);
            assert!(!completed.turn_active && !completed.cancelling);
            assert!(completed
                .background_tasks
                .iter()
                .all(|t| t.status == crate::acp::state::BackgroundTaskStatus::Stopped));
            assert!(completed
                .background_agents
                .iter()
                .all(|agent| agent.status == BackgroundAgentStatus::Detached));
            assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent);
            sup.retry_pending_teardowns().await;
            assert_eq!(
                assert_stop_terminals(
                    &store,
                    id,
                    "original-task",
                    "original-agent",
                    "user_stopped"
                ),
                terminal_seqs
            );
        }
    }

    fn replay_control_state(
        store: &crate::acp::event_store::EventStore,
        id: &str,
    ) -> crate::acp::state::AcpState {
        let mut state = crate::acp::state::AcpState::new(
            AcpSessionId(id.into()),
            crate::acp::state::AgentName("claude".into()),
            None,
        );
        for (seq, event) in store.replay_from(id, 0) {
            state.apply_event(seq, event).unwrap();
        }
        state
    }

    fn assert_stop_terminals(
        store: &crate::acp::event_store::EventStore,
        id: &str,
        task: &str,
        agent: &str,
        reason: &str,
    ) -> [u64; 3] {
        let mut terminals = [None; 3];
        for (seq, event) in store.replay_from(id, 0) {
            let index = match event {
                Event::BackgroundTaskFinished { task_id, .. } if task_id == task => Some(0),
                Event::BackgroundAgentCompleted {
                    agent_id,
                    status: BackgroundAgentStatus::Detached,
                    ..
                } if agent_id == agent => Some(1),
                Event::Stopped { reason: actual, .. } if actual == reason => Some(2),
                _ => None,
            };
            if let Some(index) = index {
                assert!(
                    terminals[index].replace(seq).is_none(),
                    "duplicate terminal event"
                );
            }
        }
        let terminals = terminals.map(|seq| seq.expect("owed terminal event persisted"));
        assert!(terminals[0] < terminals[2] && terminals[1] < terminals[2]);
        terminals
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn cancelled_shutdown_retries_original_completion_without_stopping_replacement() {
        let _home = isolate_home();
        let mut p = parked(|event| matches!(event, Event::BackgroundTaskStarted { .. }));
        let id = "cancelled-stop-completion";
        let original = attested_test_identity(404404, 41);
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(original.pid);
        Arc::get_mut(&mut p.sup).unwrap().process_control = control.clone();
        save_attested_test_record(id, original.pid, original.generation);
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = p
            .sup
            .test_install_handle(id, client, WorkerKind::Attached, Some(original))
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        p.sup.publish_next(
            id,
            &crate::acp::state::test_support::prompt("original turn"),
        );
        p.sup.publish_next(
            id,
            &Event::CancelRequested {
                escalates_at: crate::time::Timestamp::now(),
            },
        );
        p.sup.publish_next(
            id,
            &Event::BackgroundAgentLaunched {
                agent_id: "original-agent".into(),
                tool_call_id: "original-tool".into(),
                description: "original background work".into(),
                prompt: "work".into(),
                model: "test-model".into(),
                output_file: String::new(),
                started_at: crate::time::Timestamp::now(),
                workflow: None,
            },
        );
        let original_task = Event::BackgroundTaskStarted {
            task_id: "original-task".into(),
            tool_call_id: None,
            description: Some("work".into()),
            workflow: None,
            started_at: None,
        };
        // Park drain joining only after the worker event is durable.
        super::super::publish_with_next_seq(&p.sup.next_seqs, id, |seq| {
            p.sup.sink.inner.publish(id, seq, &original_task)
        });
        assert_eq!(
            p.store.unresolved_background_task_ids(id),
            ["original-task"]
        );
        let sink = Arc::clone(&p.sup.sink);
        let drain = tokio::spawn(async move {
            // Non-cooperative work keeps abort+join pending, so cancelling the
            // shutdown must retain this exact JoinHandle for the retry.
            assert!(sink.park(&original_task));
            let _ = sink.done.send(());
        });
        let previous = {
            let mut workers = p.sup.workers.lock().await;
            std::mem::replace(&mut workers.get_mut(id).unwrap().drain_task, drain)
        };
        previous.abort();
        let _ = previous.await;
        p.entered().await;
        assert!(
            p.sup.workers.try_lock().is_ok(),
            "join-only gate holds no worker fence"
        );
        assert!(
            p.sup.lifecycle.try_lock().is_ok(),
            "join-only gate holds no lifecycle fence"
        );
        let shutdown = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move { sup.shutdown(id).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let retained = loop {
            let retained = lease.retirement().drain.lock().unwrap().clone();
            if let Some(retained) = retained {
                break retained;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "original drain was not retained"
            );
            tokio::task::yield_now().await;
        };
        while retained.try_lock().is_ok() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "stop did not join its retained drain"
            );
            tokio::task::yield_now().await;
        }
        assert!(!p.sup.workers.lock().await.contains_key(id));
        shutdown.abort();
        assert!(shutdown.await.unwrap_err().is_cancelled());
        assert!(
            retained.lock().await.is_some(),
            "cancelled join lost its original handle"
        );
        let before = replay_control_state(&p.store, id);
        assert!(before.turn_active && before.cancelling);
        assert!(before
            .background_agents
            .iter()
            .any(|agent| agent.agent_id == "original-agent"
                && agent.status == BackgroundAgentStatus::Running));
        assert_eq!(
            lock_recover(&p.sup.lifecycle)
                .admit(id, ResumeKind::Spawn)
                .unwrap_err(),
            crate::acp::runner_lifecycle::AdmitError::TeardownPending,
        );
        control.exit(original.pid);
        lock_recover(&p.sup.lifecycle).age_stopping(id, TEARDOWN_ORPHAN_GRACE);
        let retry = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move { sup.retry_pending_teardowns().await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while retained.try_lock().is_ok() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "retry did not rejoin original drain"
            );
            tokio::task::yield_now().await;
        }
        assert!(replay_control_state(&p.store, id).turn_active);
        p.release_and_wait().await;
        tokio::time::timeout(Duration::from_secs(5), retry)
            .await
            .unwrap()
            .unwrap();
        let terminal_seqs = assert_stop_terminals(
            &p.store,
            id,
            "original-task",
            "original-agent",
            "user_stopped",
        );
        let completed = replay_control_state(&p.store, id);
        assert!(!completed.turn_active && !completed.cancelling);
        assert!(completed
            .background_tasks
            .iter()
            .all(|t| t.status == crate::acp::state::BackgroundTaskStatus::Stopped));
        assert!(completed
            .background_agents
            .iter()
            .all(|agent| agent.status == BackgroundAgentStatus::Detached));
        assert_eq!(p.sup.worker_state(id).await, AcpWorkerState::Absent);
        p.sup.retry_pending_teardowns().await;
        assert_eq!(
            assert_stop_terminals(
                &p.store,
                id,
                "original-task",
                "original-agent",
                "user_stopped"
            ),
            terminal_seqs
        );

        let replacement = attested_test_identity(404405, 99);
        control.alive(replacement.pid);
        save_attested_test_record(id, replacement.pid, replacement.generation);
        let (client, _replacement_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let replacement_lease = p
            .sup
            .test_install_handle(id, client, WorkerKind::Attached, Some(replacement))
            .await;
        replacement_lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        p.sup.publish_next(
            id,
            &crate::acp::state::test_support::prompt("replacement turn"),
        );
        super::super::publish_with_next_seq(&p.sup.next_seqs, id, |seq| {
            p.sup.sink.inner.publish(
                id,
                seq,
                &Event::BackgroundTaskStarted {
                    task_id: "replacement-task".into(),
                    tool_call_id: None,
                    description: Some("new work".into()),
                    workflow: None,
                    started_at: None,
                },
            )
        });
        let record_path = worker_registry::record_path(id).unwrap();
        let replacement_record = std::fs::read(&record_path).unwrap();
        p.sup
            .settle_sweeping_if_owed(&lease, Settlement::Proven)
            .await;
        p.sup.retry_pending_teardowns().await;
        let current = replay_control_state(&p.store, id);
        assert!(current.turn_active);
        assert_eq!(
            current
                .background_tasks
                .iter()
                .filter(|t| t.status == crate::acp::state::BackgroundTaskStatus::Running)
                .map(|t| t.task_id.as_str())
                .collect::<Vec<_>>(),
            ["replacement-task"]
        );
        assert!(control.is_alive(replacement));
        assert!(control
            .signals()
            .iter()
            .all(|(pid, _)| *pid == original.pid));
        assert_eq!(std::fs::read(record_path).unwrap(), replacement_record);
        assert_eq!(
            assert_stop_terminals(
                &p.store,
                id,
                "original-task",
                "original-agent",
                "user_stopped"
            ),
            terminal_seqs
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial_test::serial]
    async fn cancelled_birth_attestation_keeps_original_child_proof_and_reaps_it() {
        use tokio::io::AsyncReadExt;

        let _home = isolate_home();
        let (sink, _store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let id = "owned-child-attestation";
        let lease = lock_recover(&sup.lifecycle)
            .admit(id, ResumeKind::Spawn)
            .unwrap();
        lease.record_prime(PrimeOwnership::NotPrime);
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "printf ready"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let mut output = child.stdout.take().unwrap();
        lease.record_spawned_child(
            child,
            RunnerIdentity::unattested(pid, lease.epoch()),
            tokio::sync::watch::channel(None).0,
        );
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await.unwrap();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .expect("unreaped original child");
        let identity = RunnerIdentity {
            pid,
            generation: lease.epoch(),
            birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
        };
        assert_eq!(
            lock_recover(&sup.lifecycle).install(&lease, Some(identity)),
            Err(crate::acp::runner_lifecycle::InstallError::Stale)
        );
        {
            let request = lease.attest_runner();
            tokio::pin!(request);
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(request.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let attested = lease.spawned_runner() == Some(identity);
            let reaped = crate::process::process_birth_identity(pid)
                .unwrap()
                .is_none_or(|current| {
                    crate::process::process_birth_fingerprint(&current)
                        != crate::process::process_birth_fingerprint(&birth)
                });
            if attested && reaped {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "cancelled requester lost original child proof or reaping"
            );
            tokio::task::yield_now().await;
        }
        lock_recover(&sup.lifecycle).age_stopping(id, TEARDOWN_ORPHAN_GRACE);
        sup.retry_pending_teardowns().await;
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent);
        assert!(
            lock_recover(&sup.lifecycle)
                .admit(id, ResumeKind::Spawn)
                .is_ok(),
            "completed original proof must release admission"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn frozen_zero_generation_cannot_capture_or_signal_a_newer_physical_owner() {
        let (_home, temp) = isolate_home();
        let id = "stale-zero";
        let pid = 8803;
        let control = Arc::new(FakeProcessControl::default());
        control.alive(pid);
        let mut record = worker_record(id, pid, temp.path().join("new.sock")).with_generation(9);
        let new_scope = worker_registry::ScopeOwnership::Owned {
            unit: "aoe-session-stale_2dzero-9-new.scope".into(),
        };
        record.scope = new_scope.clone();
        worker_registry::save(&record).unwrap();
        let record_path = worker_registry::record_path(id).unwrap();
        let bytes = std::fs::read(&record_path).unwrap();
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        sup.test_install_runner(
            id,
            runner_config(record.socket_path.clone()),
            Some(RunnerIdentity::unattested(pid, 0)),
        )
        .await;
        let target = sup.capture_retirement(id).unwrap();
        assert!(!target.scopes.contains(&new_scope));
        assert!(sup
            .shutdown_captured_and_delete_and_wait(id, &target, Duration::from_millis(20))
            .await
            .is_err());
        assert!(control.signals().is_empty());
        assert!(control.scope_units().is_empty());
        assert!(control.is_alive(RunnerIdentity::from_record(&record)));
        assert_eq!(std::fs::read(record_path).unwrap(), bytes);
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Stopping);
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn unattested_runner_cannot_borrow_birth_from_a_later_registry_record() {
        let (_home, temp) = isolate_home();
        let id = "weak-original";
        let weak = RunnerIdentity::unattested(8882, 7);
        let certified = attested_test_identity(weak.pid, weak.generation);
        let control = Arc::new(FakeProcessControl::default());
        control.alive(weak.pid);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let lease = sup
            .test_install_runner(id, runner_config(temp.path().join("weak.sock")), Some(weak))
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        save_attested_test_record(id, certified.pid, certified.generation);
        let record_path = worker_registry::record_path(id).unwrap();
        let record_bytes = std::fs::read(&record_path).unwrap();
        assert!(
            !lease.record_runner(certified),
            "matching registry PID and generation cannot attest an existing producer"
        );
        assert_eq!(lease.spawned_runner(), Some(weak));

        sup.shutdown(id).await.unwrap();
        assert!(control.signals().is_empty());
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Stopping);
        assert_eq!(stopped_reasons(&sup.sink, id), ["user_stopped"]);
        assert_eq!(std::fs::read(&record_path).unwrap(), record_bytes);

        control.exit(weak.pid);
        sup.retry_pending_teardowns().await;
        assert_eq!(lease.spawned_runner(), Some(weak));
        assert!(
            control.signals().is_empty(),
            "neither a later registry birth nor PID disappearance grants signal authority"
        );
        assert!(control.releases().is_empty());
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Stopping);
        assert_eq!(stopped_reasons(&sup.sink, id), ["user_stopped"]);
        assert_eq!(std::fs::read(&record_path).unwrap(), record_bytes);
        assert!(sup.forget_session(id).is_err());
        assert!(matches!(
            sup.begin_resume(
                id,
                ResumeKind::Spawn,
                worker_registry::ResumeAuthority::Automatic
            )
            .await,
            Err(SupervisorError::TeardownPending(_)),
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_proof_failure_retains_retirement_authority_after_the_runner_exits() {
        let (_home, temp) = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(8881);
        let mut record =
            worker_record("native-proof", 8881, temp.path().join("native.sock")).with_generation(3);
        record.runner_identity = Some(attested_test_birth(8881, record.generation));
        record.agent_key = "prime-agent".into();
        record.prime_runtime = Some(
            crate::process::prime::PrimeRuntime::new(
                "/bin/false".into(),
                "/tmp/store".into(),
                None,
            )
            .unwrap(),
        );
        worker_registry::save(&record).unwrap();
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        sup.test_install_runner(
            "native-proof",
            runner_config(record.socket_path.clone()),
            Some(RunnerIdentity::from_record(&record)),
        )
        .await;
        sup.shutdown("native-proof").await.unwrap();
        assert!(!control.is_alive(RunnerIdentity::from_record(&record)));
        assert_eq!(
            sup.worker_state("native-proof").await,
            AcpWorkerState::Stopping
        );
        for _ in 0..=TEARDOWN_RETRY_CAP {
            sup.retry_pending_teardowns().await;
        }
        assert_eq!(
            sup.worker_state("native-proof").await,
            AcpWorkerState::Stopping
        );
        assert!(sup.forget_session("native-proof").is_err());
        assert!(control.releases().is_empty());
        let lease = lock_recover(&sup.lifecycle)
            .current_lease("native-proof")
            .unwrap();
        assert_eq!(lease.prime(), PrimeOwnership::from_record(&record));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_exact_scope_retirement_holds_authority_and_preserves_a_newer_scope() {
        let (_home, temp) = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(8801);
        let old_unit = "aoe-session-scope_2downer-1-old.scope";
        let new_unit = "aoe-session-scope_2downer-2-new.scope";
        control.fail_scope(old_unit);
        let mut record =
            worker_record("scope-owner", 8801, temp.path().join("old.sock")).with_generation(1);
        record.runner_identity = Some(attested_test_birth(8801, record.generation));
        let original = RunnerIdentity::from_record(&record);
        record.scope = worker_registry::ScopeOwnership::Owned {
            unit: old_unit.into(),
        };
        worker_registry::save(&record).unwrap();
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        sup.test_install_runner(
            "scope-owner",
            runner_config(record.socket_path),
            Some(original),
        )
        .await;
        sup.shutdown("scope-owner").await.unwrap();
        assert!(!control.is_alive(original), "the leader is already retired");
        assert_eq!(
            sup.worker_state("scope-owner").await,
            AcpWorkerState::Stopping
        );
        sup.forget_session("scope-owner")
            .expect_err("scope exit, not leader exit, releases authority");
        assert!(matches!(
            sup.begin_resume(
                "scope-owner",
                ResumeKind::Spawn,
                worker_registry::ResumeAuthority::Automatic
            )
            .await,
            Err(SupervisorError::TeardownPending(_))
        ));
        assert_eq!(control.scope_units(), [old_unit]);
        let mut replacement =
            worker_record("scope-owner", 8802, temp.path().join("new.sock")).with_generation(2);
        replacement.runner_identity = Some(attested_test_birth(8802, replacement.generation));
        replacement.scope = worker_registry::ScopeOwnership::Owned {
            unit: new_unit.into(),
        };
        worker_registry::save(&replacement).unwrap();
        control.alive(8802);
        control.exit_scope(old_unit);
        sup.retry_pending_teardowns().await;
        assert_eq!(
            sup.worker_state("scope-owner").await,
            AcpWorkerState::Absent
        );
        assert_eq!(control.scope_units(), [old_unit, old_unit]);
        assert!(control.is_alive(RunnerIdentity::from_record(&replacement)));
        assert!(control.signals().iter().all(|(pid, _)| *pid != 8802));
        assert_eq!(
            worker_registry::load("scope-owner").unwrap().unwrap().scope,
            replacement.scope
        );
    }

    /// #4001: teardown must detach every background sub-agent the dying
    /// worker's tailer will never report on again, ahead of the `Stopped` it
    /// already publishes, so a reader folding the log in order sees
    /// `has_active_background_agent` cleared no later than the turn end.
    /// Nothing outstanding adds nothing, and the two arms that never reach
    /// `TearDown` publish neither the detach nor the `Stopped`.
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_detaches_outstanding_background_agents_before_stopped() {
        let (_home, tmp) = isolate_home();
        let sink = VecSink::new();
        *sink.stale_background_agent_ids.lock().unwrap() = vec!["bg-1".into(), "bg-2".into()];
        let sup = Supervisor::new(sink.clone());
        sup.test_install_runner(
            "s-detach",
            runner_config(tmp.path().join("dummy.sock")),
            None,
        )
        .await;

        sup.shutdown("s-detach").await.expect("shutdown");

        let frames = sink.frames.lock().unwrap().clone();
        let mine: Vec<&(String, u64, Event)> = frames
            .iter()
            .filter(|(id, _, _)| id == "s-detach")
            .collect();
        assert_eq!(mine.len(), 3, "two detach completions plus the Stopped");
        for (idx, expected) in [(0, "bg-1"), (1, "bg-2")] {
            match &mine[idx].2 {
                Event::BackgroundAgentCompleted {
                    agent_id, status, ..
                } => assert_eq!(
                    (agent_id.as_str(), *status),
                    (expected, BackgroundAgentStatus::Detached)
                ),
                other => panic!("expected a Detached completion, got {other:?}"),
            }
        }
        assert!(matches!(&mine[2].2, Event::Stopped { reason, .. } if reason == "user_stopped"));
        assert!(
            mine[0].1 < mine[1].1 && mine[1].1 < mine[2].1,
            "detach completions must be seq-ordered ahead of Stopped"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_publishes_no_detach_outside_the_teardown_arm() {
        let (_home, tmp) = isolate_home();
        // Nothing outstanding: only the Stopped teardown always publishes.
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        sup.test_install_runner(
            "s-clean",
            runner_config(tmp.path().join("dummy.sock")),
            None,
        )
        .await;
        sup.shutdown("s-clean").await.expect("shutdown");
        let clean = sink.frames.lock().unwrap().len();
        assert_eq!(clean, 1, "only the Stopped, no synthetic completion");

        // `NotOwned`: a session id nothing ever spawned.
        let sink = VecSink::new();
        *sink.stale_background_agent_ids.lock().unwrap() = vec!["bg-1".into()];
        let sup = Supervisor::new(sink.clone());
        assert!(matches!(
            sup.shutdown("s-never-existed").await,
            Err(SupervisorError::UnknownSession(_))
        ));
        assert!(
            sink.frames.lock().unwrap().is_empty(),
            "an unowned session must publish nothing, detach included"
        );

        // `CancelRequested`: a resume is still in flight, no handle installed.
        let sink = VecSink::new();
        *sink.stale_background_agent_ids.lock().unwrap() = vec!["bg-1".into()];
        let sup = Supervisor::new(sink.clone());
        let _reservation = reserve(
            sup.begin_resume(
                "s-resuming",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await,
        );
        sup.shutdown("s-resuming")
            .await
            .expect("a cancel-in-flight shutdown does not error");
        assert!(
            sink.frames.lock().unwrap().is_empty(),
            "a resume-in-flight cancel must publish nothing, detach included"
        );
    }

    /// The `VecSink` cases above never exercise `ChannelSink`'s own override
    /// or the SQL behind it, so a wrong json path there would pass them all.
    /// Record a launch through a real store, tear the session down through a
    /// real `ChannelSink`, and read the durable log back.
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_detaches_through_a_real_channel_sink_and_event_store() {
        let (_home, tmp) = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        store
            .record(
                "s-real-teardown",
                1,
                &Event::BackgroundAgentLaunched {
                    agent_id: "bg-real".into(),
                    tool_call_id: "tc-real".into(),
                    description: "map backend".into(),
                    prompt: "do it".into(),
                    model: "claude-opus-4-8".into(),
                    output_file: "/tmp/bg-real.output".into(),
                    started_at: crate::time::Timestamp::now(),
                    workflow: None,
                },
            )
            .unwrap();
        let sup = Supervisor::new(sink);
        // That seq=1 went straight to the store, so next_seqs needs the same
        // hydrate a real daemon restart performs; otherwise teardown's publish
        // collides with it and is dropped by INSERT OR IGNORE.
        sup.hydrate_seqs(store.all_session_seqs());
        sup.test_install_runner(
            "s-real-teardown",
            runner_config(tmp.path().join("dummy.sock")),
            None,
        )
        .await;
        assert_eq!(
            store.unresolved_background_agent_ids("s-real-teardown"),
            ["bg-real".to_string()],
            "precondition: the launch is genuinely outstanding before teardown"
        );

        sup.shutdown("s-real-teardown").await.expect("shutdown");

        let replayed = store.replay_from("s-real-teardown", 0);
        assert_eq!(replayed.len(), 3, "launch, detach completion, stopped");
        match &replayed[1] {
            (
                2,
                Event::BackgroundAgentCompleted {
                    agent_id, status, ..
                },
            ) => assert_eq!(
                (agent_id.as_str(), *status),
                ("bg-real", BackgroundAgentStatus::Detached)
            ),
            other => panic!("expected a Detached completion at seq 2, got {other:?}"),
        }
        assert!(matches!(replayed[2], (3, Event::Stopped { .. })));
        assert!(
            store
                .unresolved_background_agent_ids("s-real-teardown")
                .is_empty(),
            "the real ChannelSink override must reach the real scan and close it out"
        );
    }

    /// A runner left on disk by a previous daemon is stopped through the
    /// `NotOwned` arm, which has no worker handle: its persisted open
    /// background work must still be finished, or the session reads busy
    /// forever after the stop.
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_of_an_unowned_runner_finishes_its_open_background_work() {
        let (_home, _tmp) = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let session = "s-unowned-teardown";
        store
            .record(
                session,
                1,
                &Event::BackgroundTaskStarted {
                    task_id: "task-1".into(),
                    tool_call_id: None,
                    description: Some("sleep".into()),
                    workflow: None,
                    started_at: None,
                },
            )
            .unwrap();
        store
            .record(
                session,
                2,
                &Event::BackgroundAgentLaunched {
                    agent_id: "bg-1".into(),
                    tool_call_id: "tc-1".into(),
                    description: "map backend".into(),
                    prompt: "do it".into(),
                    model: "claude-opus-4-8".into(),
                    output_file: String::new(),
                    started_at: crate::time::Timestamp::now(),
                    workflow: None,
                },
            )
            .unwrap();
        store
            .record(
                session,
                3,
                &Event::SubagentUpdated {
                    subagent: crate::acp::state::SubagentRecord {
                        session_id: "child".into(),
                        parent_session_id: "root".into(),
                        parent_tool_call_id: Some("tc-1".into()),
                        title: None,
                        description: None,
                        state: crate::acp::state::SubagentState::RequiresAction,
                        stop_reason: None,
                        error: None,
                        cancel_capable: true,
                        model: None,
                        background: true,
                        runs: 0,
                    },
                    at: crate::time::Timestamp::now(),
                },
            )
            .unwrap();
        store
            .record(
                session,
                4,
                &Event::WorkflowRunStarted {
                    run_id: "run-1".into(),
                    started_at: None,
                },
            )
            .unwrap();
        let dead_pid = {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .spawn()
                .expect("spawn helper");
            let id = child.id();
            let _ = child.wait();
            id
        };
        save_record(session, dead_pid, 1);
        let sup = Supervisor::new(sink);
        sup.hydrate_seqs(store.all_session_seqs());

        sup.shutdown(session).await.expect("unowned shutdown");

        assert!(store.unresolved_background_task_ids(session).is_empty());
        assert!(store.unresolved_workflow_run_ids(session).is_empty());
        assert!(store.unresolved_background_agent_ids(session).is_empty());
        assert!(store.open_subagents(session).is_empty());
        let mut state = crate::acp::state::AcpState::new(
            AcpSessionId(session.into()),
            crate::acp::state::AgentName("claude".into()),
            None,
        );
        for (seq, event) in store.replay_from(session, 0) {
            state.apply_event(seq, event).unwrap();
        }
        assert_eq!(
            state.background_agents[0].status,
            BackgroundAgentStatus::Detached,
            "the child's cancel must not overwrite its agent's detach"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reaper_honors_only_a_restart_marker_for_the_stopped_generation() {
        let _home = isolate_home();
        // (session, runner identity generation, marker generation, want reason)
        let cases = [
            ("s-reap", None, None, "user_stopped"),
            ("s-restart", Some(7), Some(7), "restart_pending"),
            ("s-stale", Some(7), Some(6), "user_stopped"),
        ];
        for (id, generation, marker, reason) in cases {
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            let socket = worker_registry::socket_path_for(id).unwrap();
            let identity =
                generation.map(|generation| RunnerIdentity::unattested(999_999_999, generation));
            sup.test_install_runner(id, runner_config(socket), identity)
                .await;
            if let Some(marker) = marker {
                worker_registry::mark_restart_pending(id, marker);
            }

            let pending = sup.reap_user_stopped().await;
            let want_pending: Vec<String> = if reason == "restart_pending" {
                vec![id.to_string()]
            } else {
                Vec::new()
            };
            assert_eq!(pending, want_pending, "{id}");
            assert!(!sup.workers.lock().await.contains_key(id), "{id}");
            assert_eq!(stopped_reasons(&sink, id), [reason], "{id}");
            assert_eq!(
                worker_registry::peek_restart_marker(id),
                None,
                "{id}: the marker is consumed"
            );
        }
    }

    /// The reaper tears a worker down once its registry record is gone, ahead
    /// of the drain's own detach (it releases the lease first), so it must
    /// finish the open background work itself.
    #[tokio::test]
    #[serial_test::serial]
    async fn reaping_a_disowned_worker_finishes_its_open_background_work() {
        let _home = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let id = "s-reap-open-task";
        store
            .record(
                id,
                1,
                &Event::BackgroundTaskStarted {
                    task_id: "task-1".into(),
                    tool_call_id: None,
                    description: Some("sleep".into()),
                    workflow: None,
                    started_at: None,
                },
            )
            .unwrap();
        let sup = Supervisor::new(sink);
        sup.hydrate_seqs(store.all_session_seqs());
        let socket = worker_registry::socket_path_for(id).unwrap();
        sup.test_install_runner(id, runner_config(socket), None)
            .await;

        sup.reap_user_stopped().await;

        assert!(store.unresolved_background_task_ids(id).is_empty());
    }

    /// Publishes like the production sink, except that an event matching
    /// `park_on` parks inside `publish` until released, then acknowledges once
    /// the publish has returned. The publisher is then mid-publish on its own
    /// thread while a teardown runs.
    struct GatedSink {
        inner: Arc<super::super::ChannelSink>,
        park_on: fn(&Event) -> bool,
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        done: tokio::sync::mpsc::UnboundedSender<()>,
    }

    impl GatedSink {
        fn park(&self, event: &Event) -> bool {
            let parks = (self.park_on)(event);
            if parks {
                let _ = self.entered.send(());
                let _ = self.release.lock().unwrap().recv();
            }
            parks
        }
    }

    impl BroadcastSink for GatedSink {
        fn publish(&self, session_id: &str, seq: u64, event: &Event) {
            let parked = self.park(event);
            self.inner.publish(session_id, seq, event);
            if parked {
                let _ = self.done.send(());
            }
        }
        fn publish_persisted(&self, session_id: &str, seq: u64, event: &Event) -> bool {
            let parked = self.park(event);
            let persisted = self.inner.publish_persisted(session_id, seq, event);
            if parked {
                let _ = self.done.send(());
            }
            persisted
        }
        fn publish_from_worker(&self, session_id: &str, seq: u64, event: &Event, generation: u64) {
            let parked = self.park(event);
            self.inner
                .publish_from_worker(session_id, seq, event, generation);
            if parked {
                let _ = self.done.send(());
            }
        }
        fn unresolved_background_task_ids(&self, session_id: &str) -> Vec<String> {
            self.inner.unresolved_background_task_ids(session_id)
        }
        fn unresolved_workflow_run_ids(&self, session_id: &str) -> Vec<String> {
            self.inner.unresolved_workflow_run_ids(session_id)
        }
        fn unresolved_background_agent_ids(&self, session_id: &str) -> Vec<String> {
            self.inner.unresolved_background_agent_ids(session_id)
        }
    }

    /// A supervisor over a [`GatedSink`] plus the handles to drive its gate.
    struct Parked {
        sup: Arc<Supervisor<GatedSink>>,
        store: Arc<crate::acp::event_store::EventStore>,
        entered: tokio::sync::mpsc::UnboundedReceiver<()>,
        done: tokio::sync::mpsc::UnboundedReceiver<()>,
        release: std::sync::mpsc::Sender<()>,
        _keep: (
            tokio::sync::broadcast::Receiver<crate::acp::protocol::AcpBroadcastFrame>,
            tempfile::TempDir,
        ),
    }

    fn parked(park_on: fn(&Event) -> bool) -> Parked {
        let (inner, store, rx, store_tmp) = channel_sink();
        let (entered_tx, entered) = tokio::sync::mpsc::unbounded_channel();
        let (done_tx, done) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let sup = Arc::new(Supervisor::new(Arc::new(GatedSink {
            inner,
            park_on,
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
            done: done_tx,
        })));
        Parked {
            sup,
            store,
            entered,
            done,
            release,
            _keep: (rx, store_tmp),
        }
    }

    impl Parked {
        /// Waits until a publish is parked in the gate. The deadline only
        /// bounds a failure.
        async fn entered(&mut self) {
            tokio::time::timeout(Duration::from_secs(5), self.entered.recv())
                .await
                .expect("a publish parked in the gate")
                .expect("sink alive");
        }

        /// Opens the gate and waits for the parked publish to return, so the
        /// event is persisted before anything asserts on the store.
        async fn release_and_wait(&mut self) {
            self.release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), self.done.recv())
                .await
                .expect("the parked publish returned")
                .expect("sink alive");
        }
    }

    /// Publication holds its owner through persistence, before the reaper's final sweep.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_start_in_flight_in_the_drain_cannot_outlive_the_reap_sweep() {
        let _home = isolate_home();
        let mut p = parked(|event| matches!(event, Event::BackgroundTaskStarted { .. }));
        let id = "s-reap-inflight-start";
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = p
            .sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let (inbound_tx, inbound_rx) = tokio::sync::mpsc::channel::<Event>(16);
        let drain = p.sup.start_drain_task(id.into(), lease, inbound_rx, None);
        {
            let mut workers = p.sup.workers.lock().await;
            let handle = workers.get_mut(id).expect("installed worker");
            handle.drain_task.abort();
            handle.drain_task = drain;
        }
        inbound_tx
            .send(Event::BackgroundTaskStarted {
                task_id: "inflight".into(),
                tool_call_id: None,
                description: Some("sleep".into()),
                workflow: None,
                started_at: None,
            })
            .await
            .unwrap();
        p.entered().await;
        assert!(
            p.sup.workers.try_lock().is_err(),
            "publication retains its installed worker"
        );
        assert!(
            p.sup.lifecycle.try_lock().is_err(),
            "publication retains its lifecycle fence"
        );

        let reaper = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move { sup.reap_user_stopped().await })
        };
        p.release_and_wait().await;
        tokio::time::timeout(Duration::from_secs(5), reaper)
            .await
            .unwrap()
            .unwrap();

        assert!(
            p.store.unresolved_background_task_ids(id).is_empty(),
            "the final sweep must finish the already-persisted start"
        );
        assert!(
            p.store
                .replay_from(id, 0)
                .iter()
                .any(|(_, event)| matches!(event, Event::Stopped { .. })),
            "the teardown reached its terminal publication"
        );
    }

    /// While a teardown publishes the finishes of the stopped worker's open
    /// work, a replacement must not be admitted: its own task start could
    /// otherwise be finished by that same sweep.
    async fn assert_replacement_fenced_through_sweep(
        p: &mut Parked,
        id: &str,
        teardown: tokio::task::JoinHandle<()>,
    ) {
        // The sweep is now parked publishing the synthetic finish.
        p.entered().await;
        assert!(
            lock_recover(&p.sup.lifecycle)
                .admit(id, ResumeKind::Spawn)
                .is_err(),
            "a replacement was admitted while the sweep was still publishing"
        );
        p.release_and_wait().await;
        tokio::time::timeout(Duration::from_secs(5), teardown)
            .await
            .expect("the released sweep driver settles")
            .unwrap();
        assert!(
            p.store.unresolved_background_task_ids(id).is_empty(),
            "the sweep finished the open task"
        );
        assert!(
            lock_recover(&p.sup.lifecycle)
                .admit(id, ResumeKind::Spawn)
                .is_ok(),
            "once the teardown settled, a replacement is admitted again"
        );
    }

    fn open_task(store: &crate::acp::event_store::EventStore, id: &str) {
        store
            .record(
                id,
                1,
                &Event::BackgroundTaskStarted {
                    task_id: "open".into(),
                    tool_call_id: None,
                    description: Some("sleep".into()),
                    workflow: None,
                    started_at: None,
                },
            )
            .unwrap();
    }

    fn parks_on_finish(event: &Event) -> bool {
        matches!(event, Event::BackgroundTaskFinished { .. })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn the_reaper_fences_replacement_admission_through_its_sweep() {
        let _home = isolate_home();
        let mut p = parked(parks_on_finish);
        let id = "s-fence-reaper";
        open_task(&p.store, id);
        p.sup.hydrate_seqs(p.store.all_session_seqs());
        let socket = worker_registry::socket_path_for(id).unwrap();
        p.sup
            .test_install_runner(id, runner_config(socket), None)
            .await;
        let teardown = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move {
                sup.reap_user_stopped().await;
            })
        };
        assert_replacement_fenced_through_sweep(&mut p, id, teardown).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn an_owned_shutdown_fences_replacement_admission_through_its_sweep() {
        let _home = isolate_home();
        let mut p = parked(parks_on_finish);
        let id = "s-fence-owned";
        open_task(&p.store, id);
        p.sup.hydrate_seqs(p.store.all_session_seqs());
        let socket = worker_registry::socket_path_for(id).unwrap();
        p.sup
            .test_install_runner(id, runner_config(socket), None)
            .await;
        let teardown = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move { sup.shutdown(id).await.expect("shutdown") })
        };
        assert_replacement_fenced_through_sweep(&mut p, id, teardown).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn an_unowned_shutdown_fences_replacement_admission_through_its_sweep() {
        let _home = isolate_home();
        let mut p = parked(parks_on_finish);
        let id = "s-fence-unowned";
        open_task(&p.store, id);
        p.sup.hydrate_seqs(p.store.all_session_seqs());
        let original = attested_test_identity(5656, 1);
        let control = Arc::new(FakeProcessControl::default());
        Arc::get_mut(&mut p.sup).unwrap().process_control = control.clone();
        save_attested_test_record(id, original.pid, original.generation);
        let teardown = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move { sup.shutdown(id).await.expect("unowned shutdown") })
        };
        assert_replacement_fenced_through_sweep(&mut p, id, teardown).await;
        assert_eq!(control.signals(), [(original.pid, "TERM")]);
        assert!(worker_registry::load_strict(id).unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_closed_worker_fences_replacement_admission_through_its_detach_sweep() {
        let _home = isolate_home();
        let mut p = parked(parks_on_finish);
        let id = "s-fence-eof";
        open_task(&p.store, id);
        p.sup.hydrate_seqs(p.store.all_session_seqs());
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = p
            .sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let (inbound_tx, inbound_rx) = tokio::sync::mpsc::channel::<Event>(16);
        // No registry record, so the closed worker is dropped without a respawn.
        let drain = p.sup.start_drain_task(id.into(), lease, inbound_rx, None);
        drop(inbound_tx);
        let teardown = tokio::spawn(async move { drain.await.unwrap() });
        assert_replacement_fenced_through_sweep(&mut p, id, teardown).await;
    }

    /// A tailer waiting on a task that never reports must not keep the
    /// worker's channel open: with a registry record that still matches the
    /// worker, neither the reaper nor a reconcile steps in, so the drain's own
    /// EOF handling is the only way recovery starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn an_abrupt_worker_loss_is_not_held_open_by_a_pending_task_tailer() {
        use crate::acp::background_agent::TailerStart;
        use crate::acp::task_transcript::TaskTailer;

        let _home = isolate_home();
        let (sink, _store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let id = "s-abrupt-loss";
        save_record(id, std::process::id(), 0);

        // A transcript that holds no notification for the task.
        let claude_home = tempfile::tempdir().unwrap();
        let projects = claude_home.path().join("projects/-enc");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::write(projects.join("sess.jsonl"), "{\"type\":\"user\"}\n").unwrap();

        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let (inbound_tx, inbound_rx) = tokio::sync::mpsc::channel::<Event>(16);
        let drain = sup.start_drain_task(id.into(), lease, inbound_rx, None);
        let (idle_tx, mut idle_rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = TaskTailer {
            claude_home: Some(claude_home.path().to_path_buf()),
            watch: crate::file_watch::FileWatchService::noop(),
            task_id: "task-1".into(),
            tool_call_id: Some("toolu_task".into()),
            session_id: "sess".into(),
            active: Arc::default(),
            event_tx: inbound_tx.downgrade(),
            start: TailerStart::Live,
            idle: Arc::new(move || {
                let _ = idle_tx.send(());
            }),
            workflow: None,
        }
        .spawn(None)
        .await;
        // The tailer is pending: it scanned the transcript and found no end.
        tokio::time::timeout(Duration::from_secs(10), idle_rx.recv())
            .await
            .expect("the tailer reached its wait")
            .expect("hook alive");

        // The connection dies abruptly.
        drop(inbound_tx);
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("the drain reaches EOF handling without a notification or an external stop")
            .unwrap();
    }

    /// A concurrent stop must not settle a teardown the reaper owns, or a
    /// replacement is admitted before the reaper's sweep has run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_concurrent_shutdown_cannot_settle_a_reaper_owned_teardown() {
        let _home = isolate_home();
        let mut p = parked(parks_on_finish);
        let control = Arc::new(FakeProcessControl::default());
        let original = attested_test_identity(4747, 1);
        control.alive(original.pid);
        Arc::get_mut(&mut p.sup).unwrap().process_control = control.clone();
        let id = "s-fence-reaper-shutdown";
        open_task(&p.store, id);
        p.sup.hydrate_seqs(p.store.all_session_seqs());
        let socket = worker_registry::socket_path_for(id).unwrap();
        let lease = p
            .sup
            .test_install_runner(id, runner_config(socket), Some(original))
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        let reaper = {
            let sup = Arc::clone(&p.sup);
            tokio::spawn(async move {
                sup.reap_user_stopped().await;
            })
        };
        // The reaper's sweep is parked publishing the synthetic finish.
        p.entered().await;

        assert_eq!(control.signals(), [(original.pid, "TERM")]);
        assert!(!control.is_alive(original));
        assert_eq!(p.store.unresolved_background_task_ids(id), ["open"]);
        assert_eq!(
            p.store.replay_from(id, 0).len(),
            1,
            "the parked finish has not extended the durable prefix"
        );
        let stopping_supervisor = Arc::clone(&p.sup);
        let shutdown = stopping_supervisor.shutdown(id);
        tokio::pin!(shutdown);
        assert!(
            futures_util::poll!(&mut shutdown).is_pending(),
            "the concurrent shutdown waits for the reaper's final publication gate"
        );
        assert!(
            lock_recover(&p.sup.lifecycle)
                .admit(id, ResumeKind::Spawn)
                .is_err(),
            "the concurrent shutdown settled the reaper's teardown"
        );
        p.release_and_wait().await;
        let shutdown_result = tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .expect("the concurrent shutdown leaves the publication gate");
        assert!(
            matches!(
                shutdown_result,
                Ok(()) | Err(SupervisorError::UnknownSession(_))
            ),
            "the concurrent shutdown completes only after the reaper: {shutdown_result:?}"
        );
        tokio::time::timeout(Duration::from_secs(5), reaper)
            .await
            .expect("the captured reaper teardown settles")
            .unwrap();
        assert!(p.store.unresolved_background_task_ids(id).is_empty());
        let completed = p.store.replay_from(id, 0);
        assert_eq!(completed.len(), 3);
        assert!(matches!(&completed[1].1,
            Event::BackgroundTaskFinished { task_id, .. } if task_id == "open"));
        assert!(matches!(&completed[2].1,
            Event::Stopped { reason, .. } if reason == "user_stopped"));
        assert_eq!(p.sup.worker_state(id).await, AcpWorkerState::Absent);
        p.sup.retry_pending_teardowns().await;
        assert_eq!(
            p.store.replay_from(id, 0).len(),
            completed.len(),
            "a retry cannot replay the durable terminal prefix"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn late_restart_markers_authorize_only_the_newest_generation_once() {
        let _home = isolate_home();
        let sup = Supervisor::new(VecSink::new());
        let reservation = reserve(
            sup.begin_resume(
                "s-x",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await,
        );
        let newest = reservation.lease().epoch();
        drop(reservation);
        worker_registry::mark_restart_pending("s-x", newest - 1);
        assert!(!sup.take_late_restart_marker("s-x"));
        worker_registry::mark_restart_pending("s-x", newest);
        assert!(sup.take_late_restart_marker("s-x"));
        assert!(
            !sup.take_late_restart_marker("s-x"),
            "a marker authorizes one respawn"
        );
        worker_registry::mark_restart_pending("s-x", 0);
        assert!(
            !sup.take_late_restart_marker("s-x"),
            "a legacy marker is stale once a newer generation was admitted"
        );

        {
            let mut table = lock_recover(&sup.lifecycle);
            let lease = table.admit("s-att", ResumeKind::Attach).unwrap();
            table
                .install(&lease, Some(RunnerIdentity::unattested(999_999_998, 5)))
                .unwrap();
            assert!(table.release_running(&lease));
        }
        worker_registry::mark_restart_pending("s-att", 5);
        assert!(
            sup.take_late_restart_marker("s-att"),
            "a marker for the reattached runner's own generation is honored"
        );
        worker_registry::mark_restart_pending("s-legacy", 0);
        assert!(
            sup.take_late_restart_marker("s-legacy"),
            "a legacy marker for a session this daemon never generated is honored"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reaper_skips_a_handle_replaced_since_its_snapshot() {
        let _home = isolate_home();
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        let socket = worker_registry::socket_path_for("s-reap2").unwrap();
        sup.test_install_runner("s-reap2", runner_config(socket.clone()), None)
            .await;
        let candidates = sup.reap_candidates().await;
        assert_eq!(
            candidates.len(),
            1,
            "no record on disk: the handle is a candidate"
        );

        sup.test_remove_worker("s-reap2").await;
        let replacement = sup
            .test_install_runner("s-reap2", runner_config(socket), None)
            .await;
        let outcome = sup
            .reap_candidate(candidates.into_iter().next().unwrap())
            .await;
        assert_eq!(outcome, None, "a stale candidate must be skipped");
        assert_eq!(
            sup.workers
                .lock()
                .await
                .get("s-reap2")
                .map(|h| h.lease.clone()),
            Some(replacement)
        );
        assert_eq!(sup.worker_state("s-reap2").await, AcpWorkerState::Running);
        assert!(stopped_reasons(&sink, "s-reap2").is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_and_wait_refuses_unreadable_records_and_settles_absent_runners() {
        let (_home, _tmp) = isolate_home();
        for (session_id, unreadable_record, malformed_bytes) in [
            ("sw-err", true, None),
            ("sw-malformed", true, Some(b"{\"pid\":".as_slice())),
            ("sw-missing", false, None),
        ] {
            let record_path = worker_registry::record_path(session_id).unwrap();
            if unreadable_record {
                save_record(session_id, std::process::id(), 0);
                std::fs::remove_file(&record_path).unwrap();
                if let Some(bytes) = malformed_bytes {
                    std::fs::write(&record_path, bytes).unwrap();
                } else {
                    std::fs::create_dir(&record_path).unwrap();
                }
                assert!(worker_registry::load_strict(session_id).is_err());
            }
            let sup = Supervisor::new(VecSink::new());
            sup.test_insert_worker(session_id).await;
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                sup.shutdown_and_wait(session_id, Duration::from_secs(2)),
            )
            .await
            .expect("registry admission must settle without waiting for an absent PID");
            if unreadable_record {
                assert!(matches!(result, Err(SupervisorError::Acp(_))));
                assert_eq!(sup.worker_state(session_id).await, AcpWorkerState::Running);
                if let Some(bytes) = malformed_bytes {
                    assert_eq!(std::fs::read(&record_path).unwrap(), bytes);
                }
            } else {
                result.unwrap();
                assert_eq!(sup.worker_state(session_id).await, AcpWorkerState::Absent);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_and_wait_preserves_replacement_control_socket() {
        let (_home, _tmp) = isolate_home();
        let session_id = "sw-replacement-socket";
        let old_pid = std::process::id() + 1;
        let socket_path = worker_registry::socket_path_for(session_id).unwrap();
        let control_path = crate::process::worker::control_socket_sibling(&socket_path);
        let mut record = worker_record(session_id, old_pid, socket_path.clone()).with_generation(1);
        record.runner_identity = Some(attested_test_birth(old_pid, record.generation));
        record.scope = worker_registry::ScopeOwnership::Unscoped;
        worker_registry::save(&record).unwrap();
        let _old_listener = std::os::unix::net::UnixListener::bind(&control_path).unwrap();
        let original_identity = RunnerIdentity::from_record(&record);
        let mut replacement =
            worker_record(session_id, std::process::id(), socket_path).with_generation(2);
        replacement.runner_identity =
            Some(attested_test_birth(replacement.pid, replacement.generation));
        replacement.scope = worker_registry::ScopeOwnership::Unscoped;
        let expected_replacement = serde_json::to_value(&replacement).unwrap();
        let replacement_listener = Arc::new(std::sync::Mutex::new(None));
        let retained_listener = Arc::clone(&replacement_listener);
        let replacement_control = control_path.clone();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(old_pid);
        control.probe_forget(move |retired| {
            assert_eq!(retired, original_identity);
            assert!(worker_registry::load_strict(session_id).unwrap().is_none());
            assert!(!replacement_control.exists());
            let listener = std::os::unix::net::UnixListener::bind(&replacement_control).unwrap();
            worker_registry::save(&replacement).unwrap();
            *retained_listener.lock().unwrap() = Some(listener);
        });
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let (client, _events) =
            AcpClient::fake_for_test(crate::acp::state::AcpSessionId(session_id.into()));
        sup.test_install_handle(
            session_id,
            client,
            WorkerKind::Stdio,
            Some(original_identity),
        )
        .await;

        sup.shutdown_and_wait(session_id, Duration::from_millis(300))
            .await
            .unwrap();
        assert!(!control.is_alive(original_identity));
        assert_eq!(
            serde_json::to_value(worker_registry::load_strict(session_id).unwrap().unwrap())
                .unwrap(),
            expected_replacement
        );
        let _peer = std::os::unix::net::UnixStream::connect(&control_path)
            .expect("old cleanup must preserve the replacement control listener");
        drop(replacement_listener);
        worker_registry::delete_if_owned(session_id, std::process::id()).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_and_wait_retires_a_term_ignoring_runner_before_reaping() {
        use std::os::unix::process::ExitStatusExt;

        let (_home, tmp) = isolate_home();
        let ready = tmp.path().join("old-runner-ready");
        let mut old = tokio::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"trap '' TERM; printf ready > "$1"; IFS= read -r ignored"#,
                "sh",
            ])
            .arg(&ready)
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn old runner stand-in");
        let old_pid = old.id().expect("spawned old runner has a PID");
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !ready.exists() {
            assert!(
                tokio::time::Instant::now() < ready_deadline,
                "old runner stand-in did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let session_id = "sw-physical-retirement";
        let socket_path = worker_registry::socket_path_for(session_id).unwrap();
        let mut record = worker_record(session_id, old_pid, socket_path);
        record.runner_identity = Some(
            crate::process::process_birth_identity(old_pid)
                .unwrap()
                .expect("ready runner has a live process birth identity"),
        );
        worker_registry::save(&record).unwrap();
        let sup = Supervisor::new(VecSink::new());
        let (client, _events) =
            AcpClient::fake_for_test(crate::acp::state::AcpSessionId(session_id.into()));
        sup.test_install_handle(
            session_id,
            client,
            WorkerKind::Stdio,
            Some(RunnerIdentity::from_record(&record)),
        )
        .await;

        sup.shutdown_and_wait(session_id, Duration::from_millis(300))
            .await
            .unwrap();
        let status = old
            .wait()
            .await
            .expect("reap original runner after shutdown");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(worker_registry::load_strict(session_id).unwrap().is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn permanent_retirement_does_not_delete_a_replacement_native_session() {
        let (_home, tmp) = isolate_home();
        for (replace_lease, same_pid) in [(false, false), (false, true), (true, false)] {
            let control = Arc::new(FakeProcessControl::default());
            control.alive(6651).alive(6652);
            let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
            let (client, _events, deleted) = AcpClient::fake_for_test_recording(
                crate::acp::state::AcpSessionId("s-delete-owned".into()),
            );
            sup.test_install_handle(
                "s-delete-owned",
                client,
                WorkerKind::Attached,
                Some(attested_test_identity(6651, 10)),
            )
            .await;
            let old_unit = "aoe-session-s_2ddelete_2downed-old.scope";
            sup.workers
                .lock()
                .await
                .get("s-delete-owned")
                .unwrap()
                .lease
                .record_scope(worker_registry::ScopeOwnership::Owned {
                    unit: old_unit.into(),
                });
            let retirement = sup.capture_retirement("s-delete-owned").unwrap();
            let replacement_pid = if same_pid { 6651 } else { 6652 };
            let mut replacement = worker_record(
                "s-delete-owned",
                replacement_pid,
                tmp.path().join("replacement"),
            )
            .with_generation(11);
            replacement.runner_identity =
                Some(attested_test_birth(replacement_pid, replacement.generation));
            replacement.stored_acp_session_id = Some("replacement-native-session".into());
            replacement.scope = worker_registry::ScopeOwnership::Owned {
                unit: "aoe-session-s_2ddelete_2downed-replacement.scope".into(),
            };
            let replacement_identity = RunnerIdentity::from_record(&replacement);
            worker_registry::save(&replacement).unwrap();
            let replacement_deleted = if replace_lease {
                sup.test_respawn_worker("s-delete-owned").await;
                let (client, _events, deleted) = AcpClient::fake_for_test_recording(
                    crate::acp::state::AcpSessionId("replacement-native-session".into()),
                );
                sup.workers
                    .lock()
                    .await
                    .get_mut("s-delete-owned")
                    .unwrap()
                    .client = Arc::new(client);
                Some(deleted)
            } else {
                None
            };
            let result = sup
                .shutdown_with_reason(
                    "s-delete-owned",
                    "user_stopped",
                    true,
                    Some(&retirement),
                    None,
                )
                .await;
            assert!(!deleted.load(std::sync::atomic::Ordering::SeqCst));
            if replace_lease {
                assert!(matches!(result, Err(SupervisorError::TeardownPending(_))));
                assert!(!replacement_deleted
                    .unwrap()
                    .load(std::sync::atomic::Ordering::SeqCst));
                assert_eq!(
                    sup.worker_state("s-delete-owned").await,
                    AcpWorkerState::Running
                );
                assert!(control.signals().is_empty());
            } else if same_pid {
                result.unwrap();
                assert_eq!(
                    sup.worker_state("s-delete-owned").await,
                    AcpWorkerState::Stopping
                );
                assert!(sup.forget_session("s-delete-owned").is_err());
                assert!(control.signals().is_empty());
            } else {
                result.unwrap();
                assert!(control.signals().contains(&(6651, "TERM")));
                assert!(!control.signals().iter().any(|(pid, _)| *pid == 6652));
            }
            assert_eq!(
                control.scope_units(),
                if replace_lease || same_pid {
                    Vec::<String>::new()
                } else {
                    vec![old_unit.to_owned()]
                },
                "a replacement epoch or same-PID/new-generation mismatch cannot sweep any scope"
            );
            assert!(control.is_alive(replacement_identity));
            let retained = worker_registry::load("s-delete-owned").unwrap().unwrap();
            assert_eq!(
                (
                    retained.pid,
                    retained.generation,
                    retained.stored_acp_session_id
                ),
                (
                    replacement_pid,
                    11,
                    Some("replacement-native-session".into())
                )
            );
            worker_registry::delete_if_owned_by("s-delete-owned", replacement_identity);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn permanent_transcript_retirement_refuses_unattested_original_ownership() {
        let (_home, tmp) = isolate_home();
        for (id, identity) in [
            ("s-delete-missing", None),
            (
                "s-delete-unattested",
                Some(RunnerIdentity::unattested(6651, 0)),
            ),
        ] {
            let sup = Supervisor::new(VecSink::new());
            let (client, _events, deleted) = AcpClient::fake_for_test_recording(
                crate::acp::state::AcpSessionId("original-native-session".into()),
            );
            let lease = sup
                .test_install_handle(id, client, WorkerKind::Stdio, identity)
                .await;
            let client = sup.workers.lock().await.get(id).unwrap().client.clone();
            lock_recover(&sup.lifecycle).begin_stop(id, "user_stopped", true);
            let mut replacement = worker_record(id, 6651, tmp.path().join(id));
            replacement.stored_acp_session_id = Some("replacement-native-session".into());
            worker_registry::save(&replacement).unwrap();
            let path = worker_registry::record_path(id).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            retire_client(&sup.lifecycle, &lease, &client, identity).await;
            assert!(
                !deleted.load(std::sync::atomic::Ordering::SeqCst),
                "an absent or unattested original identity must preserve the replacement transcript"
            );
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn only_permanent_removal_sends_session_delete() {
        use std::io::Write;
        use std::sync::atomic::Ordering;
        let (_home, tmp) = isolate_home();
        let (dead_pid, dead_birth) = {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "read -r release"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("spawn helper");
            let id = child.id();
            let birth = crate::process::process_birth_identity(id)
                .unwrap()
                .expect("blocked helper has a live process birth identity");
            child
                .stdin
                .take()
                .expect("piped helper input")
                .write_all(b"release\n")
                .unwrap();
            assert!(child.wait().expect("wait for helper").success());
            (id, birth)
        };
        let sup = Supervisor::new(VecSink::new());
        let register = |session: &'static str| {
            let mut record = worker_record(session, dead_pid, tmp.path().join(session));
            record.runner_identity = Some(dead_birth.clone());
            record.stored_acp_session_id = Some("acp-test-id".into());
            worker_registry::save(&record).unwrap();
            let (client, _tx, saw_delete) =
                AcpClient::fake_for_test_recording(crate::acp::state::AcpSessionId(session.into()));
            (client, saw_delete, RunnerIdentity::from_record(&record))
        };

        let (client, keep, identity) = register("s-keep");
        sup.test_install_handle("s-keep", client, WorkerKind::Stdio, Some(identity))
            .await;
        sup.shutdown_and_wait("s-keep", Duration::from_secs(5))
            .await
            .expect("shutdown ok");
        assert!(
            !keep.load(Ordering::SeqCst),
            "a reversible stop keeps the transcript resumable"
        );

        let (client, purge, identity) = register("s-del");
        sup.test_install_handle("s-del", client, WorkerKind::Stdio, Some(identity))
            .await;
        sup.shutdown_and_delete_and_wait("s-del", Duration::from_secs(5))
            .await
            .expect("delete ok");
        assert!(
            purge.load(Ordering::SeqCst),
            "permanent removal sends session/delete"
        );

        let (_unused_client, _, identity) = register("s-escalate");
        let (client, closed, deleted) = AcpClient::fake_for_test_held_close(
            crate::acp::state::AcpSessionId("s-escalate".into()),
        );
        sup.test_install_handle("s-escalate", client, WorkerKind::Stdio, Some(identity))
            .await;
        let stopping = sup.shutdown("s-escalate");
        tokio::pin!(stopping);
        assert!(futures_util::poll!(&mut stopping).is_pending());
        let close_response = closed
            .await
            .expect("original close entered after workers removal");
        sup.shutdown_with_reason("s-escalate", "purged", true, None, None)
            .await
            .unwrap();
        close_response
            .send(crate::acp::acp_client::CloseSessionOutcome::Unsupported)
            .unwrap();
        stopping.await.unwrap();
        assert_eq!(deleted.await.unwrap(), "acp-test-id");
        assert!(!sup.is_owned("s-escalate").await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_and_wait_outlasts_a_cancelled_resume() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(4343);
        let gate = Gate::default();
        let birth = attested_test_birth(4343, 1);
        let fingerprint = crate::process::process_birth_fingerprint(&birth);
        let (launcher, deleted) =
            recording_gated_launcher(&gate, 4343, "s-wait", "native-keep-id", Some(birth));
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(launcher),
        );
        let spawner = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-wait"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        gate.entered.notified().await;
        let original = sup
            .capture_retirement("s-wait")
            .unwrap()
            .identity
            .expect("the gated producer has already recorded its birth proof");
        assert_eq!(original.pid, 4343);
        assert_eq!(original.birth_fingerprint, Some(fingerprint));
        assert_eq!(
            RunnerIdentity::from_record(&worker_registry::load_strict("s-wait").unwrap().unwrap()),
            original,
        );

        let waiter = sup.shutdown_and_wait("s-wait", Duration::from_secs(5));
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(&mut waiter).is_pending(),
            "shutdown must cancel and wait for the resume to settle"
        );
        gate.open.notify_one();
        waiter.await.expect("cancel is a soft success");
        assert_eq!(sup.worker_state("s-wait").await, AcpWorkerState::Absent);
        assert!(control.signals().contains(&(original.pid, "TERM")));
        assert!(!control.is_alive(original));
        assert!(worker_registry::load_strict("s-wait").unwrap().is_none());
        assert_eq!(stopped_reasons(&sup.sink, "s-wait"), ["user_stopped"]);
        sup.retry_pending_teardowns().await;
        assert_eq!(stopped_reasons(&sup.sink, "s-wait"), ["user_stopped"]);
        assert!(matches!(
            spawner.await.unwrap(),
            Err(SupervisorError::SpawnCancelled(_))
        ));
        assert!(
            !deleted.load(std::sync::atomic::Ordering::SeqCst),
            "a cancelled reversible stop keeps the native transcript"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_during_spawn_tears_down_the_late_runner() {
        let _home = isolate_home();
        for cancelled_before_publication in [false, true] {
            let control = Arc::new(FakeProcessControl::default());
            control.alive(4242);
            let gate = Gate::default();
            let sink = VecSink::new();
            let launcher: super::super::Launcher = if cancelled_before_publication {
                let entered = gate.entered.clone();
                Arc::new(
                    move |config: crate::acp::acp_client::SpawnConfig, _session_id| {
                        let entered = entered.clone();
                        Box::pin(async move {
                            let lease = config
                                .launch_lease
                                .expect("supervisor must retain its producer lease");
                            lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                            assert!(lease
                                .record_runner(attested_test_identity(4242, config.generation)));
                            entered.notify_one();
                            lease.cancellation().cancelled().await;
                            Err(crate::acp::acp_client::AcpError::Spawn(
                                "constructor cancelled before registry publication".into(),
                            ))
                        })
                    },
                )
            } else {
                gated_launcher(&gate, 4242)
            };
            let sup = Arc::new(
                Supervisor::new(sink.clone())
                    .with_process_control(control.clone())
                    .with_launcher(launcher),
            );
            let spawner = {
                let sup = Arc::clone(&sup);
                tokio::spawn(async move {
                    sup.spawn(
                        spawn_request("s-late"),
                        crate::process::worker_registry::ResumeAuthority::Explicit,
                    )
                    .await
                })
            };
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .expect("the late producer freezes proof before cancellation");
            assert_eq!(sup.worker_state("s-late").await, AcpWorkerState::Resuming);
            assert!(
                worker_registry::load("s-late").unwrap().is_none(),
                "producer has not published its registry record"
            );

            sup.shutdown("s-late")
                .await
                .expect("cancel is a soft success");
            gate.open.notify_one();
            let result = tokio::time::timeout(Duration::from_secs(1), spawner)
                .await
                .expect("active cancellation must settle the producer without registry publication")
                .unwrap();
            assert!(
                matches!(result, Err(SupervisorError::SpawnCancelled(_))),
                "late spawn must report the cancel, got {result:?}"
            );
            assert!(
                control.signals().contains(&(4242, "TERM")),
                "the runner the late spawn built must be signalled: {:?}",
                control.signals()
            );
            assert!(!control.is_alive(RunnerIdentity::unattested(4242, 0)));
            if !cancelled_before_publication {
                assert_eq!(
                    stopped_reasons(&sink, "s-late"),
                    ["user_stopped"],
                    "the honored stop is published so an adopted turn closes"
                );
            }
            assert!(worker_registry::load("s-late").unwrap().is_none());
            assert!(!sup.workers.lock().await.contains_key("s-late"));
            assert_eq!(sup.worker_state("s-late").await, AcpWorkerState::Absent);
            assert!(
                matches!(
                    sup.begin_resume(
                        "s-late",
                        ResumeKind::Spawn,
                        crate::process::worker_registry::ResumeAuthority::Automatic
                    )
                    .await
                    .unwrap(),
                    ResumeReservationOutcome::Reserved(_)
                ),
                "once settled the session admits a fresh resume"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_cancels_a_launcher_that_never_returns() {
        let _home = isolate_home();
        let gate = Gate::default();
        let sup =
            Arc::new(Supervisor::new(VecSink::new()).with_launcher(gated_launcher(&gate, 4545)));
        let spawner = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-cancel-blocked"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        gate.entered.notified().await;
        sup.shutdown("s-cancel-blocked")
            .await
            .expect("shutdown is a soft success while launch is in flight");
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), spawner)
            .await
            .expect("cancellation must not wait for the adapter")
            .expect("spawn task panicked");
        assert!(matches!(result, Err(SupervisorError::SpawnCancelled(_))));
        assert_eq!(
            sup.worker_state("s-cancel-blocked").await,
            AcpWorkerState::Absent
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_cancels_a_second_spawn_waiting_for_agent_warmup() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(4546);
        let gate = Gate::default();
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control)
                .with_launcher(gated_launcher(&gate, 4546)),
        );
        let first = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-warmup-first"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        gate.entered.notified().await;

        let second = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-warmup-second"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while sup.worker_state("s-warmup-second").await != AcpWorkerState::Resuming {
            assert!(
                !second.is_finished() && tokio::time::Instant::now() < deadline,
                "second spawn did not acquire its independent warmup slot"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sup.worker_state("s-warmup-second").await,
            AcpWorkerState::Resuming
        );

        sup.shutdown("s-warmup-second")
            .await
            .expect("shutdown cancels the pending start");
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), second)
            .await
            .expect("shutdown must not wait for the first spawn's warmup lock")
            .expect("second spawn task panicked");
        assert!(matches!(result, Err(SupervisorError::SpawnCancelled(_))));
        assert_eq!(
            sup.worker_state("s-warmup-second").await,
            AcpWorkerState::Absent
        );

        gate.open.notify_one();
        first.await.expect("first spawn task panicked").unwrap();
        sup.shutdown("s-warmup-first")
            .await
            .expect("first worker is cleaned up");
    }

    /// A stop that lands while the launch then fails still releases the scope
    /// the launch may have created, before the settle.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_launch_failing_under_a_stop_releases_its_scope_before_the_settle() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(4444);
        let gate = Gate::default();
        let (entered, open) = (Arc::clone(&gate.entered), Arc::clone(&gate.open));
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
            let (entered, open) = (Arc::clone(&entered), Arc::clone(&open));
            Box::pin(async move {
                let lease = config
                    .launch_lease
                    .as_ref()
                    .expect("supervisor retains its producer lease");
                lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                assert!(lease.record_runner(attested_test_identity(4444, config.generation)));
                entered.notify_one();
                open.notified().await;
                save_attested_test_record(&id.0, 4444, config.generation);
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
        let spawner = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-fail"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("the failed launch captures proof before parking");
        sup.shutdown("s-fail").await.expect("cancel");
        gate.open.notify_one();

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), spawner)
                .await
                .expect("the cancelled failed launch settles")
                .unwrap(),
            Err(SupervisorError::SpawnCancelled(_))
        ));
        assert!(control.signals().contains(&(4444, "TERM")));
        assert_eq!(
            control.releases(),
            [("s-fail".to_string(), Some(WorkerPhase::Stopping))]
        );
        assert_eq!(sup.worker_state("s-fail").await, AcpWorkerState::Absent);
    }

    /// A stop arriving after a failed launch began its own teardown gets
    /// `AlreadyStopping`; the teardown still releases the scope before the settle.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn a_stop_during_a_failed_launch_teardown_releases_the_scope_before_the_settle() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(4545);
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
            Box::pin(async move {
                let lease = config
                    .launch_lease
                    .as_ref()
                    .expect("supervisor retains its producer lease");
                lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                assert!(lease.record_runner(attested_test_identity(4545, config.generation)));
                save_attested_test_record(&id.0, 4545, config.generation);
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
        let spawner = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-late-stop"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        // Paused time only advances once this task idles, so the teardown
        // waits out its grace until the runner exits below.
        tokio::time::timeout(Duration::from_secs(5), control.terminated())
            .await
            .expect("the failed first launch enters captured TERM teardown");
        assert_eq!(
            sup.worker_state("s-late-stop").await,
            AcpWorkerState::Stopping
        );
        sup.shutdown("s-late-stop").await.expect("already stopping");
        assert!(control.releases().is_empty(), "{:?}", control.releases());
        control.exit(4545);

        assert!(tokio::time::timeout(Duration::from_secs(5), spawner)
            .await
            .expect("the failed launch settles after its captured runner exits")
            .unwrap()
            .is_err());
        assert_eq!(
            control.releases(),
            [("s-late-stop".to_string(), Some(WorkerPhase::Stopping))]
        );
        assert_eq!(
            sup.worker_state("s-late-stop").await,
            AcpWorkerState::Absent
        );
    }

    /// A first launch that fails after creating its runner, with no stop
    /// pending, still releases the scope it created before the settle.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_first_launch_releases_its_scope_before_the_settle() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(4646);
        let launcher: Launcher = Arc::new(move |config: SpawnConfig, id: AcpSessionId| {
            Box::pin(async move {
                let lease = config
                    .launch_lease
                    .as_ref()
                    .expect("supervisor retains its producer lease");
                lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
                assert!(lease.record_runner(attested_test_identity(4646, config.generation)));
                save_attested_test_record(&id.0, 4646, config.generation);
                Err(AcpError::Spawn("handshake failed".into()))
            })
        });
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(launcher),
        );
        let lifecycle = Arc::clone(&sup.lifecycle);
        control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));

        assert!(matches!(
            sup.spawn(
                spawn_request("s-nostop"),
                crate::process::worker_registry::ResumeAuthority::Explicit
            )
            .await,
            Err(SupervisorError::Acp(_))
        ));
        assert!(control.signals().contains(&(4646, "TERM")));
        assert_eq!(
            control.releases(),
            [("s-nostop".to_string(), Some(WorkerPhase::Stopping))]
        );
        assert_eq!(sup.worker_state("s-nostop").await, AcpWorkerState::Absent);
    }

    /// A launch whose lease went stale retires only its own runner: a release
    /// would stop every scope of the session, including the newer start's.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stale_launch_tears_down_its_runner_without_releasing_the_scope() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(4242);
        let gate = Gate::default();
        let sup = Arc::new(
            Supervisor::new(VecSink::new())
                .with_process_control(control.clone())
                .with_launcher(gated_launcher(&gate, 4242)),
        );
        let spawner = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.spawn(
                    spawn_request("s-stale"),
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
            })
        };
        gate.entered.notified().await;
        sup.forget_session("s-stale")
            .expect_err("an active producer cannot be forgotten");
        // Force a stale lease for this internal refusal test, not through the public guard.
        lock_recover(&sup.lifecycle).clear();
        let newer = reserve(
            sup.begin_resume(
                "s-stale",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await,
        );

        gate.open.notify_one();
        let stale_launch = spawner.await.unwrap();
        let stale_launch_was_rejected = match &stale_launch {
            Err(SupervisorError::SpawnCancelled(_) | SupervisorError::TeardownPending(_)) => true,
            Err(SupervisorError::Acp(AcpError::Spawn(message))) => {
                message == "constructor cancelled before registry publication"
            }
            _ => false,
        };
        assert!(
            stale_launch_was_rejected,
            "a stale launch must not install a worker: {stale_launch:?}"
        );
        assert!(control.signals().contains(&(4242, "TERM")));
        assert!(control.releases().is_empty(), "{:?}", control.releases());
        assert_eq!(sup.worker_state("s-stale").await, AcpWorkerState::Resuming);
        drop(newer);
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn teardown_retry_holds_the_session_until_the_runner_exits() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(7777);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        save_attested_test_record("s-imm", 7777, 3);
        let socket = worker_registry::socket_path_for("s-imm").unwrap();
        sup.test_install_runner(
            "s-imm",
            runner_config(socket),
            Some(attested_test_identity(7777, 3)),
        )
        .await;

        sup.shutdown("s-imm").await.expect("shutdown returns");
        assert_eq!(control.signals(), vec![(7777, "TERM"), (7777, "KILL")]);
        assert_eq!(sup.worker_state("s-imm").await, AcpWorkerState::Stopping);
        assert!(!sup.is_running("s-imm").await);
        assert!(sup.is_owned("s-imm").await);
        assert!(
            matches!(
                sup.begin_resume(
                    "s-imm",
                    ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Automatic
                )
                .await,
                Err(SupervisorError::TeardownPending(_))
            ),
            "nothing resumes beside a runner that is not proven dead"
        );
        assert!(worker_registry::load("s-imm").unwrap().is_some());

        sup.retry_pending_teardowns().await;
        assert_eq!(sup.worker_state("s-imm").await, AcpWorkerState::Stopping);
        assert_eq!(control.signals().len(), 3, "each retry signals again");

        control.exit(7777);
        sup.retry_pending_teardowns().await;
        assert_eq!(sup.worker_state("s-imm").await, AcpWorkerState::Absent);
        assert!(worker_registry::load("s-imm").unwrap().is_none());
        assert!(matches!(
            sup.begin_resume(
                "s-imm",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic
            )
            .await
            .unwrap(),
            ResumeReservationOutcome::Reserved(_)
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_stop_during_a_failed_resume_refuses_the_fallback_spawn_once() {
        let _home = isolate_home();
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        let reservation = reserve(
            sup.begin_resume(
                "s-lost",
                ResumeKind::Attach,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await,
        );
        sup.shutdown("s-lost")
            .await
            .expect("a stop on a starting lease is a cancel");
        drop(reservation);
        assert!(
            matches!(
                sup.begin_resume(
                    "s-lost",
                    ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Automatic
                )
                .await,
                Err(SupervisorError::TeardownPending(_))
            ),
            "completion debt fences the fallback until the retry pass publishes it"
        );
        sup.retry_pending_teardowns().await;

        assert!(
            matches!(
                sup.begin_resume(
                    "s-lost",
                    ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Automatic
                )
                .await,
                Err(SupervisorError::SpawnCancelled(_))
            ),
            "the fallback spawn must honor the stop"
        );
        assert_eq!(stopped_reasons(&sink, "s-lost"), ["user_stopped"]);
        assert!(
            matches!(
                sup.begin_resume(
                    "s-lost",
                    ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Automatic
                )
                .await,
                Ok(ResumeReservationOutcome::Reserved(_))
            ),
            "a later resume proceeds"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn disk_only_and_orphaned_teardowns_are_finished() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(5858);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let lifecycle = Arc::clone(&sup.lifecycle);
        control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));

        save_attested_test_record("s-gone", 6060, 1);
        sup.shutdown("s-gone")
            .await
            .expect("disk-only runner is stoppable");
        assert_eq!(
            control.signals(),
            vec![(6060, "TERM")],
            "a dead leader still gets the group signal"
        );
        assert_eq!(sup.worker_state("s-gone").await, AcpWorkerState::Absent);
        assert!(worker_registry::load("s-gone").unwrap().is_none());
        assert_eq!(
            control.releases(),
            [("s-gone".to_string(), Some(WorkerPhase::Stopping))]
        );

        save_attested_test_record("s-orphan", 5858, 2);
        {
            let mut table = lock_recover(&sup.lifecycle);
            let lease = table.admit("s-orphan", ResumeKind::Spawn).unwrap();
            let identity = attested_test_identity(5858, 2);
            let record = worker_registry::load_strict("s-orphan").unwrap().unwrap();
            lease.record_prime(PrimeOwnership::from_record(&record));
            lease.record_scope(record.scope.clone());
            table.install(&lease, Some(identity)).unwrap();
            // The stop began, then its driver went away before settling.
            assert!(matches!(
                table.begin_stop("s-orphan", "user_stopped", false),
                StopDecision::TearDown { .. }
            ));
        }
        sup.retry_pending_teardowns().await;
        assert_eq!(
            sup.worker_state("s-orphan").await,
            AcpWorkerState::Stopping,
            "a fresh teardown is left to its driver"
        );
        assert_eq!(control.releases().len(), 1, "{:?}", control.releases());
        lock_recover(&sup.lifecycle).age_stopping("s-orphan", TEARDOWN_ORPHAN_GRACE);
        sup.retry_pending_teardowns().await;
        assert_eq!(sup.worker_state("s-orphan").await, AcpWorkerState::Absent);
        assert!(control.signals().contains(&(5858, "TERM")));
        assert!(worker_registry::load("s-orphan").unwrap().is_none());
        assert_eq!(
            control.releases()[1..],
            [("s-orphan".to_string(), Some(WorkerPhase::Stopping))],
            "the reclaimed teardown sweeps the stopped worker's scope before the settle"
        );
    }

    /// A disk-only stop whose driver went away after adopting the runner is
    /// finished by the retry pass, which still owes the scope sweep.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_orphaned_disk_only_stop_still_releases_the_scope() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(5959);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let lifecycle = Arc::clone(&sup.lifecycle);
        control.probe_phase(move |id| lock_recover(&lifecycle).phase(id));
        save_attested_test_record("s-adopted", 5959, 3);
        let target = sup.capture_retirement("s-adopted").unwrap();
        let lease = lock_recover(&sup.lifecycle)
            .adopt_for_stop("s-adopted")
            .unwrap();
        lease.record_runner(target.identity.unwrap());
        lease.record_prime(target.prime);
        for scope in target.scopes {
            lease.record_scope(scope);
        }

        lock_recover(&sup.lifecycle).age_stopping("s-adopted", TEARDOWN_ORPHAN_GRACE);
        sup.retry_pending_teardowns().await;
        assert_eq!(sup.worker_state("s-adopted").await, AcpWorkerState::Absent);
        assert!(control.signals().contains(&(5959, "TERM")));
        assert_eq!(
            control.releases(),
            [("s-adopted".to_string(), Some(WorkerPhase::Stopping))]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_adopted_disk_only_stop_preserves_initiator() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.alive(5959);
        let (sink, store, _rx, _tmp) = channel_sink();
        let sup = Supervisor::new(sink).with_process_control(control);
        let id = "s-adopted-attributed";
        save_attested_test_record(id, 5959, 3);
        let target = sup.capture_retirement(id).unwrap();
        sup.shutdown_captured_and_wait_with_initiator(
            id,
            &target,
            Duration::from_secs(5),
            Some("reaper".into()),
        )
        .await
        .unwrap();
        assert!(store.replay_from(id, 0).iter().any(|(_, event)| matches!(
            event,
            Event::Stopped { reason, initiator }
                if reason == "user_stopped" && initiator.as_deref() == Some("reaper")
        )));
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn an_unreadable_record_retains_ownership_past_the_retry_cap() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(5757);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        save_record("s-stuck", 5757, 4);

        sup.shutdown("s-stuck").await.expect("stop is accepted");
        assert_eq!(sup.worker_state("s-stuck").await, AcpWorkerState::Stopping);
        control.exit(5757);
        let record = worker_registry::record_path("s-stuck").unwrap();
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir_all(&record).unwrap();

        // The stop itself was attempt one; the cap counts retries after it.
        for _ in 1..TEARDOWN_RETRY_CAP {
            sup.retry_pending_teardowns().await;
            assert_eq!(sup.worker_state("s-stuck").await, AcpWorkerState::Stopping);
        }
        sup.retry_pending_teardowns().await;
        assert_eq!(
            sup.worker_state("s-stuck").await,
            AcpWorkerState::Stopping,
            "unreadable ownership evidence cannot prove native settlement"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn captured_prebirth_stop_preserves_unrelated_replacement_observation() {
        use crate::acp::runner_lifecycle::ProcessControl as _;

        let (_home, tmp) = isolate_home();
        let id = "captured-prebirth-replacement";
        let control = Arc::new(ObservedProcessControl::default());
        let supervisor = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let construction = reserve(
            supervisor
                .begin_resume(
                    id,
                    ResumeKind::SpawnFirst,
                    worker_registry::ResumeAuthority::Automatic,
                )
                .await,
        );
        let target = supervisor.capture_retirement(id).unwrap();
        // Dropping before any launch crosses birth exclusion proves no original child.
        drop(construction);
        let replacement = HeldAttachRunner::new(id, tmp.path(), 18, None);
        let replacement_bytes = std::fs::read(worker_registry::record_path(id).unwrap()).unwrap();
        let observer = reserve(
            supervisor
                .begin_resume(
                    id,
                    ResumeKind::Attach,
                    worker_registry::ResumeAuthority::Automatic,
                )
                .await,
        );
        supervisor
            .shutdown_captured_and_wait(id, &target, Duration::from_secs(5))
            .await
            .unwrap();
        drop(observer);
        assert!(control.signals().is_empty());
        assert!(control.scopes().is_empty());
        assert!(control.is_alive(replacement.identity));
        assert_eq!(
            std::fs::read(worker_registry::record_path(id).unwrap()).unwrap(),
            replacement_bytes
        );
        assert!(worker_registry::is_record_live(&replacement.record));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_captured_with_initiator_persists_initiator_on_stopped() {
        let _home = isolate_home();
        let (sink, store, _rx, _store_tmp) = channel_sink();
        let sup = Supervisor::new(sink);
        let id = "s-initiator";
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        sup.test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let target = sup.capture_retirement(id).expect("capture retirement");
        sup.shutdown_captured_and_wait_with_initiator(
            id,
            &target,
            Duration::from_secs(5),
            Some("cos-reaper".into()),
        )
        .await
        .expect("shutdown with initiator");
        let events = store.replay_from(id, 0);
        assert!(
            events.iter().any(|(_, event)| matches!(
                event,
                Event::Stopped { reason, initiator }
                    if reason == "user_stopped" && initiator.as_deref() == Some("cos-reaper")
            )),
            "expected Stopped with initiator=cos-reaper, got: {events:?}"
        );
    }
}
