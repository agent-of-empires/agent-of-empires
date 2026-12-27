//! Stopping workers: shutdown, reaping user stops, and proving runners dead.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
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
#[cfg(test)]
use crate::acp::state::BackgroundAgentStatus;
use crate::acp::state::Event;
use crate::process::worker_registry;

/// Grace after SIGTERM before SIGKILL, and after SIGKILL before parking the teardown.
const TEARDOWN_TERM_GRACE: Duration = Duration::from_secs(2);
const TEARDOWN_KILL_GRACE: Duration = Duration::from_millis(500);
const TEARDOWN_POLL: Duration = Duration::from_millis(50);
/// Retries after which a dead runner whose record cannot be settled is released anyway.
const TEARDOWN_RETRY_CAP: u32 = 30;
/// A teardown claimed this long without settling lost its driver; the retry pass takes over.
const TEARDOWN_ORPHAN_GRACE: Duration = Duration::from_secs(15);

type RetiringDrain = Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;

#[derive(Clone, Copy, Default)]
struct StopFence<'a> {
    terminal: Option<StopTerminal>,
    keeps_carried: bool,
    initiator: Option<&'a str>,
    stop_reason: Option<&'a str>,
    observed: Option<&'a Lease>,
    activity_seq: Option<u64>,
    preserve_restart: bool,
    claim: Option<(
        &'a worker_registry::StopIntent,
        &'a worker_registry::WorkerRecord,
    )>,
    dormancy_stamp: Option<crate::time::Timestamp>,
    admissions: Option<u64>,
}

pub struct IdleRetirement {
    lease: Lease,
}

struct RetiringClient {
    client: Arc<AcpClient>,
    close_requested: std::sync::atomic::AtomicBool,
    close_done: std::sync::atomic::AtomicBool,
    shutdown_done: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
pub struct NativeBindingCheckpoint {
    pub source_context: crate::acp::state::NativeEventContext,
    pub destination: crate::acp::state::NativeObservationScope,
    pub source: Arc<crate::acp::state::NativeBindingState>,
}

/// A handoff controller's metadata-only custody of its original publisher.
/// This fence is never installed as a worker's native-control admission.
pub struct RetiringIdentityScope {
    pub scope: crate::acp::state::NativeObservationScope,
    pub owner: RunnerIdentity,
    source_context: Option<crate::acp::state::NativeEventContext>,
    key: crate::session::TerminalHandoffKey,
    target_generation: u64,
    source: crate::session::ConversationState,
    context: crate::session::TerminalHandoffContext,
}

impl RetiringIdentityScope {
    pub fn matches(&self, row: &crate::session::Instance) -> bool {
        self.matches_selection(row)
            && row
                .terminal_handoff
                .as_ref()
                .is_some_and(|intent| intent.generation == self.key.generation)
    }

    fn matches_selection(&self, row: &crate::session::Instance) -> bool {
        self.source.matches_checkpoint(row)
            && self
                .scope
                .choice
                .as_ref()
                .is_some_and(|source| source.matches(row))
            && row.terminal_handoff.as_ref().is_some_and(|intent| {
                intent.id == self.key.id
                    && intent.target_generation == self.target_generation
                    && intent.stage == crate::session::TerminalHandoffStage::RetirementPending
                    && intent.source_conversation.same_checkpoint(&self.source)
                    && intent.context == self.context
                    && match (&intent.context, &self.context) {
                        (
                            crate::session::TerminalHandoffContext::Keep {
                                native_store: current,
                            },
                            crate::session::TerminalHandoffContext::Keep {
                                native_store: captured,
                            },
                        ) => current.exported_default_store == captured.exported_default_store,
                        _ => true,
                    }
                    && matches!(
                        &intent.runner,
                        crate::session::purge_owners::RunnerCapture::Captured {
                            pid, generation, birth_fingerprint, ..
                        } if *pid == self.owner.pid
                            && *generation == self.owner.generation
                            && *birth_fingerprint == self.owner.birth_fingerprint
                    )
            })
    }
}

#[cfg(any(test, debug_assertions))]
struct TestDrainPauseRequest {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(any(test, debug_assertions))]
#[derive(Default)]
struct TestDrainPauseState {
    closed: bool,
    paused: bool,
    request: Option<TestDrainPauseRequest>,
}

#[cfg(any(test, debug_assertions))]
#[derive(Default)]
struct TestDrainReceiveControl {
    state: std::sync::Mutex<TestDrainPauseState>,
    changed: tokio::sync::Notify,
}

/// Owns only a test receive pause. Dropping it neither acknowledges nor retires Native work.
#[cfg(any(test, debug_assertions))]
pub struct TestDrainPause {
    release: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(any(test, debug_assertions))]
impl Drop for TestDrainPause {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

/// Captured with the actual drain future, including before its first poll.
#[cfg(any(test, debug_assertions))]
pub(super) struct TestDrainReceiveOwner {
    control: Arc<TestDrainReceiveControl>,
}

#[cfg(any(test, debug_assertions))]
impl TestDrainReceiveOwner {
    pub(super) async fn recv(
        &self,
        inbound: &mut tokio::sync::mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    ) -> Option<crate::acp::event_sender::SdkEvent> {
        loop {
            let changed = self.control.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let request = {
                let mut state = lock_recover(&self.control.state);
                let request = state.request.take();
                if request.is_some() {
                    state.paused = true;
                }
                request
            };
            if let Some(TestDrainPauseRequest { entered, release }) = request {
                // This is the real next-receive boundary: no event has been removed.
                let _ = entered.send(());
                let _ = release.await;
                lock_recover(&self.control.state).paused = false;
                continue;
            }
            tokio::select! {
                biased;
                _ = &mut changed => {}
                event = inbound.recv() => return event,
            }
        }
    }
}

#[cfg(any(test, debug_assertions))]
impl Drop for TestDrainReceiveOwner {
    fn drop(&mut self) {
        let mut state = lock_recover(&self.control.state);
        state.closed = true;
        drop(state.request.take());
        drop(state);
        self.control.changed.notify_waiters();
    }
}

/// A cancelled driver parks only its already accepted lease for the existing
/// retry path. Its frozen resources stay in RetirementResources.
struct StopSettlementOnDrop<'a> {
    lifecycle: &'a std::sync::Mutex<LifecycleTable>,
    notify: &'a tokio::sync::Notify,
    lease: &'a Lease,
    completed: bool,
}

impl Drop for StopSettlementOnDrop<'_> {
    fn drop(&mut self) {
        if !self.completed {
            settle_lease(
                self.lifecycle,
                self.notify,
                self.lease,
                Settlement::Unproven(self.lease.retirement_runners().next()),
            );
        }
    }
}

/// Nested setup work transferred into retirement remains owned across a
/// cancelled or timed-out driver until its clients and publisher have joined.
struct RetiringConstruction {
    work: Option<crate::acp::runner_lifecycle::OriginalConstructionObligation>,
    drain: bool,
}

/// Original connections and their publisher stay owned across request cancellation.
pub struct RetirementResources {
    pub(super) detaching: std::sync::atomic::AtomicBool,
    pub(super) detach: tokio_util::sync::CancellationToken,
    pub(super) pending_publications: std::sync::atomic::AtomicUsize,
    pub assigned_seq: std::sync::atomic::AtomicU64,
    gate: Arc<tokio::sync::Mutex<()>>,
    proxy_retry_gate: std::sync::OnceLock<tokio::sync::Mutex<()>>,
    clients: std::sync::Mutex<[Option<Arc<RetiringClient>>; 2]>,
    drain: std::sync::Mutex<Option<RetiringDrain>>,
    identity_scope: std::sync::Mutex<Option<Arc<RetiringIdentityScope>>>,
    binding_checkpoint: std::sync::Mutex<Option<NativeBindingCheckpoint>>,
    binding_checkpoint_delegated: std::sync::atomic::AtomicBool,
    emit_events: std::sync::atomic::AtomicBool,
    settlement: std::sync::Mutex<Option<Vec<CancellationToken>>>,
    deferred: std::sync::Mutex<Option<super::DeferredConstruction>>,
    retiring_construction: std::sync::Mutex<Option<RetiringConstruction>>,
    deferred_claimed: std::sync::atomic::AtomicBool,
    deferred_cancel: std::sync::OnceLock<tokio_util::sync::CancellationToken>,
    projection: std::sync::Mutex<Option<Arc<crate::acp::event_sender::ProjectionState>>>,
    #[cfg(any(test, debug_assertions))]
    test_receive: std::sync::Mutex<Option<Arc<TestDrainReceiveControl>>>,
}

impl Default for RetirementResources {
    fn default() -> Self {
        Self {
            detaching: std::sync::atomic::AtomicBool::new(false),
            detach: tokio_util::sync::CancellationToken::new(),
            pending_publications: std::sync::atomic::AtomicUsize::new(0),
            assigned_seq: std::sync::atomic::AtomicU64::new(0),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            proxy_retry_gate: std::sync::OnceLock::new(),
            clients: std::sync::Mutex::new([None, None]),
            drain: std::sync::Mutex::new(None),
            identity_scope: std::sync::Mutex::new(None),
            binding_checkpoint: std::sync::Mutex::new(None),
            binding_checkpoint_delegated: std::sync::atomic::AtomicBool::new(false),
            emit_events: std::sync::atomic::AtomicBool::new(true),
            settlement: std::sync::Mutex::new(Some(Vec::new())),
            deferred: std::sync::Mutex::new(None),
            retiring_construction: std::sync::Mutex::new(None),
            deferred_claimed: std::sync::atomic::AtomicBool::new(false),
            deferred_cancel: std::sync::OnceLock::new(),
            projection: std::sync::Mutex::new(None),
            #[cfg(any(test, debug_assertions))]
            test_receive: std::sync::Mutex::new(None),
        }
    }
}

impl RetirementResources {
    pub(super) fn prepare_proxy_retry(&self, config: &crate::acp::acp_client::SpawnConfig) {
        if config.proxy.as_ref().is_some_and(|proxy| {
            proxy.failure_policy == crate::acp::acp_client::ProxyFailurePolicy::NeutralBoot
        }) {
            self.proxy_retry_gate
                .get_or_init(|| tokio::sync::Mutex::new(()));
        }
    }

    pub(super) fn proxy_retry_gate(&self) -> Option<&tokio::sync::Mutex<()>> {
        self.proxy_retry_gate.get()
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) fn begin_test_receive(&self) -> TestDrainReceiveOwner {
        let control = Arc::new(TestDrainReceiveControl::default());
        let mut current = lock_recover(&self.test_receive);
        assert!(
            current
                .as_ref()
                .is_none_or(|owner| lock_recover(&owner.state).closed),
            "one actual live receive owner per original worker"
        );
        *current = Some(control.clone());
        TestDrainReceiveOwner { control }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn request_test_receive_pause(
        &self,
    ) -> anyhow::Result<(TestDrainPause, tokio::sync::oneshot::Receiver<()>)> {
        let control = lock_recover(&self.test_receive)
            .clone()
            .ok_or_else(|| anyhow::anyhow!("original worker has no live receive owner"))?;
        let (entered, acknowledged) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        // Owned before publication and ACK wait, so caller cancellation releases the pause.
        let pause = TestDrainPause {
            release: Some(release),
        };
        let mut state = lock_recover(&control.state);
        anyhow::ensure!(!state.closed, "original worker drain has ended");
        anyhow::ensure!(
            !state.paused && state.request.is_none(),
            "original worker drain already has a pause owner"
        );
        state.request = Some(TestDrainPauseRequest {
            entered,
            release: released,
        });
        drop(state);
        control.changed.notify_waiters();
        Ok((pause, acknowledged))
    }

    pub fn delegate_binding_checkpoint(&self, delegated: bool) {
        self.binding_checkpoint_delegated
            .store(delegated, std::sync::atomic::Ordering::Release);
    }

    pub fn binding_checkpoint_delegated(&self) -> bool {
        self.binding_checkpoint_delegated
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn binding_checkpoint(&self) -> Option<NativeBindingCheckpoint> {
        lock_recover(&self.binding_checkpoint).clone()
    }

    pub fn record_binding_checkpoint(&self, checkpoint: NativeBindingCheckpoint) {
        *lock_recover(&self.binding_checkpoint) = Some(checkpoint);
    }

    pub(super) async fn claim_deferred_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate.clone().lock_owned().await
    }

    pub(super) fn deferred_cancellation(&self) -> tokio_util::sync::CancellationToken {
        self.deferred_cancel
            .get_or_init(tokio_util::sync::CancellationToken::new)
            .clone()
    }

    pub fn cancel_deferred_driver(&self) {
        if let Some(cancel) = self.deferred_cancel.get() {
            cancel.cancel();
        }
    }

    pub(crate) fn defer_registration(
        &self,
        connection: crate::acp::acp_client::PendingRunnerConnection,
        constructor: Option<crate::acp::runner_lifecycle::OriginalConstructionObligation>,
    ) {
        self.put_deferred(super::DeferredConstruction::Registration {
            connection: Box::new(connection),
            finish: None,
            constructor,
        });
    }

    pub(super) fn finish_registration(&self, finish: super::ConstructionFinish) -> bool {
        let mut pending = lock_recover(&self.deferred);
        if let Some(super::DeferredConstruction::Registration { finish: slot, .. }) =
            pending.as_mut()
        {
            assert!(slot.is_none(), "one original construction completion");
            *slot = Some(Box::new(finish));
            true
        } else {
            false
        }
    }

    pub fn has_deferred(&self) -> bool {
        lock_recover(&self.deferred)
            .as_ref()
            .is_some_and(super::DeferredConstruction::complete)
    }

    pub fn deferred_is_claimed(&self) -> bool {
        self.deferred_claimed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn release_deferred_claim(&self) {
        self.deferred_claimed
            .store(false, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn take_deferred(&self) -> Option<super::DeferredConstruction> {
        let mut pending = lock_recover(&self.deferred);
        if !self.deferred_is_claimed()
            && pending
                .as_ref()
                .is_some_and(super::DeferredConstruction::complete)
        {
            self.deferred_claimed
                .store(true, std::sync::atomic::Ordering::Release);
            pending.take()
        } else {
            None
        }
    }

    pub(super) fn put_deferred(&self, pending: super::DeferredConstruction) {
        let mut slot = lock_recover(&self.deferred);
        assert!(slot.is_none(), "one pending construction driver");
        *slot = Some(pending);
    }

    pub fn retains_original_client(&self, owner: RunnerIdentity) -> bool {
        lock_recover(&self.clients)
            .iter()
            .flatten()
            .any(|owned| owned.client.connected_runner() == Some(owner))
    }

    /// Prepare under native exclusion; installation follows a committed row.
    pub fn prepare_handoff_identity_scope(
        &self,
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
        owner: RunnerIdentity,
        source_context: Option<crate::acp::state::NativeEventContext>,
    ) -> anyhow::Result<Arc<RetiringIdentityScope>> {
        let intent = row
            .terminal_handoff
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("handoff missing"))?;
        anyhow::ensure!(
            owner.birth_fingerprint.is_some(),
            "handoff publisher birth is unproven"
        );
        let custody = RetiringIdentityScope {
            scope: crate::acp::state::NativeObservationScope::capture(row, storage)?,
            owner,
            source_context,
            key: crate::session::TerminalHandoffKey {
                id: intent.id,
                generation: intent.generation,
            },
            target_generation: intent.target_generation,
            source: intent.source_conversation.clone(),
            context: intent.context.clone(),
        };
        anyhow::ensure!(custody.matches(row), "handoff publisher custody changed");
        Ok(Arc::new(custody))
    }

    pub(super) fn identity_scope(&self) -> Option<Arc<RetiringIdentityScope>> {
        lock_recover(&self.identity_scope).clone()
    }

    pub fn has_handoff_identity_scope(
        &self,
        key: crate::session::TerminalHandoffKey,
        owner: Option<RunnerIdentity>,
        row: &crate::session::Instance,
    ) -> bool {
        lock_recover(&self.identity_scope)
            .as_ref()
            .is_some_and(|scope| {
                scope.key == key && Some(scope.owner) == owner && scope.matches_selection(row)
            })
    }

    pub fn record_handoff_identity_scope(&self, scope: Arc<RetiringIdentityScope>) {
        self.delegate_binding_checkpoint(false);
        if let Some(source_context) = scope.source_context {
            self.record_binding_checkpoint(NativeBindingCheckpoint {
                source_context,
                destination: scope.scope.clone(),
                source: scope.scope.choice.clone().expect("captured handoff source"),
            });
        }
        *lock_recover(&self.identity_scope) = Some(scope);
    }

    pub fn establishment_projection(
        &self,
    ) -> Option<Arc<crate::acp::event_sender::ProjectionState>> {
        lock_recover(&self.projection).clone()
    }

    pub fn retain_establishment_projection(
        &self,
        projection: Arc<crate::acp::event_sender::ProjectionState>,
    ) {
        lock_recover(&self.projection).get_or_insert(projection);
    }

    /// Called only after the exact failed runner has been retired and reaped.
    pub(super) fn release_pre_rpc_projection(&self) -> bool {
        let mut projection = lock_recover(&self.projection);
        if projection
            .as_ref()
            .is_some_and(|projection| !projection.seal_unissued_proxy_failure())
        {
            return false;
        }
        *projection = None;
        true
    }

    pub(super) fn record_client(&self, client: &Arc<AcpClient>, close: bool) {
        use std::sync::atomic::Ordering;
        if let Some(projection) = client.establishment_projection() {
            self.retain_establishment_projection(projection);
        }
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

    pub(super) fn record_construction_drain(&self, task: tokio::task::JoinHandle<()>) {
        let mut slot = lock_recover(&self.drain);
        assert!(slot.is_none(), "one retained constructor publisher");
        *slot = Some(Arc::new(tokio::sync::Mutex::new(Some(task))));
    }

    fn clients_shutdown_complete(&self) -> bool {
        lock_recover(&self.clients).iter().flatten().all(|owned| {
            owned
                .shutdown_done
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }

    pub fn shutdown_pending(&self) -> bool {
        !self.clients_shutdown_complete() || lock_recover(&self.retiring_construction).is_some()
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

    fn observe_settlement(&self, proof: &CancellationToken) {
        if let Some(waiters) = lock_recover(&self.settlement).as_mut() {
            waiters.push(proof.clone());
        } else {
            proof.cancel();
        }
    }

    pub(crate) fn clear(&self) {
        *lock_recover(&self.clients) = [None, None];
        lock_recover(&self.drain).take();
        if let Some(waiters) = lock_recover(&self.settlement).take() {
            for proof in waiters {
                proof.cancel();
            }
        }
        lock_recover(&self.deferred).take();
        lock_recover(&self.retiring_construction).take();
    }
}

#[derive(Clone, Copy)]
pub(super) enum CompletionPublisher {
    JoinDrain,
    CurrentDrain,
}

pub(super) async fn quiesce_retained_drain(lease: &Lease) {
    let abort = lease.retirement().establishment_projection().is_none()
        && !lease
            .retirement()
            .detaching
            .load(std::sync::atomic::Ordering::Acquire);
    settle_retained_drain(lease, abort).await;
}

pub(super) async fn settle_retained_drain(lease: &Lease, abort: bool) {
    let drain = lock_recover(&lease.retirement().drain).clone();
    if let Some(drain) = drain {
        let mut slot = drain.lock().await;
        if let Some(task) = slot.as_mut() {
            if abort {
                task.abort();
            }
            let _ = task.await;
            slot.take();
        }
        drop(slot);
        let mut retained = lock_recover(&lease.retirement().drain);
        if retained
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &drain))
        {
            retained.take();
        }
    }
}

async fn retire_registered_clients_locked(
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    lease: &Lease,
) -> bool {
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
            match owned.client.shutdown().await {
                Ok(()) => owned.shutdown_done.store(true, Ordering::Release),
                Err(error) => warn!(target: "acp.supervisor", session = lease.session_id(), %error,
                    "client shutdown incomplete; retaining its original join debt"),
            }
        }
        if owned.shutdown_done.load(Ordering::Acquire) {
            mark_adapter_route_retired(lease);
        }
        service_adapter_delete_debt(lifecycle, lease).await;
    }
    lease.retirement().clients_shutdown_complete()
}

pub(super) async fn retire_registered_clients(
    lifecycle: &std::sync::Mutex<LifecycleTable>,
    lease: &Lease,
) {
    let _driver = lease.retirement().gate.lock().await;
    retire_registered_clients_locked(lifecycle, lease).await;
}

fn finish_stop_completion<S: BroadcastSink>(
    sink: &S,
    seqs: &Arc<super::SeqMap>,
    lease: &Lease,
) -> bool {
    let Some(debt) = lease.pending_stop_completion() else {
        return true;
    };
    if lease
        .retirement()
        .emit_events
        .load(std::sync::atomic::Ordering::Acquire)
    {
        let id = lease.session_id();
        if !super::publish::complete_stopped_worker_work(sink, seqs, id, None) {
            return false;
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
                crate::acp::event_sender::AcpEventData::from_host(Event::Stopped {
                    reason,
                    initiator: debt.initiator.clone(),
                }),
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
            tear_down_runner_from(
                control,
                lease.session_id(),
                Some(identity),
                killed_before,
                Some(lease),
            )
            .await
        };
        if combined == Settlement::Proven && result != Settlement::Proven {
            combined = result;
        }
    }
    if current_attempted.is_none() && !previous_attempted {
        return tear_down_runner_from(control, lease.session_id(), None, killed_before, None).await;
    }
    combined
}

pub(super) fn retain_worker(lease: &Lease, handle: WorkerHandle, identity: Option<RunnerIdentity>) {
    capture_adapter_route(lease, &handle.client, identity);
    lease.retirement().record_worker(handle);
}

/// Frozen retirement authority, captured before committed removal releases exclusion.
#[derive(Clone)]
pub struct RetirementTarget {
    pub lease: Option<Lease>,
    pub identity: Option<RunnerIdentity>,
    pub scopes: Vec<worker_registry::ScopeOwnership>,
    pub prime: PrimeOwnership,
    pub journalled: bool,
    pub(crate) term_grace: Option<Duration>,
    pub(crate) exact_settlement: Option<ExactRetirementSettlement>,
}
impl RetirementTarget {
    fn from_owned_lease(lease: Lease) -> Self {
        let (identity, prime) = lease.constructed_ownership();
        Self {
            scopes: lease.scopes(),
            lease: Some(lease),
            identity,
            prime,
            journalled: false,
            term_grace: None,
            exact_settlement: None,
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn from_lease_for_test(lease: Lease) -> Self {
        Self {
            journalled: true,
            ..Self::from_owned_lease(lease)
        }
    }

    fn targets_retired_proxy(&self) -> bool {
        self.lease
            .as_ref()
            .zip(self.identity)
            .is_some_and(|(lease, identity)| lease.captured_retired_proxy(identity))
    }

    pub fn claim_journal_ack(&mut self) {
        self.journalled = true;
        if let Some(lease) = &self.lease {
            lease.retirement().delegate_binding_checkpoint(false);
        }
    }

    pub fn prepare_binding_checkpoint(
        &self,
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<Option<NativeBindingCheckpoint>> {
        let Some(lease) = &self.lease else {
            return Ok(None);
        };
        let Some(scope) = lease
            .native_scope()
            .map_err(|_| anyhow::anyhow!("native source unavailable"))?
        else {
            return Ok(None);
        };
        if lease.retirement().establishment_projection().is_some() {
            return Ok(Some(NativeBindingCheckpoint {
                source_context: scope.context,
                source: Arc::clone(
                    scope
                        .choice
                        .as_ref()
                        .ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?,
                ),
                destination: crate::acp::state::NativeObservationScope::capture(row, storage)?,
            }));
        }
        let Some(owner) = self
            .identity
            .filter(|owner| owner.birth_fingerprint.is_some())
        else {
            return Ok(None);
        };
        if scope.choice.as_ref().is_none_or(|source| {
            source.choice.tool != row.tool || source.choice.intent != row.resume_intent
        }) {
            // A newer explicit choice is not an old actor's SDK observation.
            return Ok(None);
        }
        let admitted = &scope.choice.as_ref().expect("checked native source").choice;
        let same_binding =
            |before: &Option<crate::session::ConversationBinding>,
             current: &Option<crate::session::ConversationBinding>| {
                before == current
                    && before
                        .as_ref()
                        .and_then(|binding| binding.execution.as_ref())
                        .map(|execution| execution.exported_default_store)
                        == current
                            .as_ref()
                            .and_then(|binding| binding.execution.as_ref())
                            .map(|execution| execution.exported_default_store)
            };
        if row.resume_binding.is_some()
            && !same_binding(&admitted.resume_binding, &row.resume_binding)
        {
            return Ok(None);
        }
        if row.agent_session_binding.is_some()
            && !same_binding(&admitted.binding, &row.agent_session_binding)
        {
            return Ok(None);
        }
        let context = crate::acp::state::NativeEventContext::capture(row, storage)?;
        if context != scope.context
            || lease
                .constructed_ownership()
                .0
                .is_some_and(|actor| actor != owner)
        {
            return Ok(None);
        }
        let destination = crate::acp::state::NativeObservationScope::capture(row, storage)?;
        let source = destination.choice.clone().expect("captured native source");
        Ok(Some(NativeBindingCheckpoint {
            source_context: context,
            destination,
            source,
        }))
    }

    pub fn record_binding_checkpoint(&self, checkpoint: NativeBindingCheckpoint) {
        if let Some(lease) = &self.lease {
            lease.retirement().record_binding_checkpoint(checkpoint);
        }
    }
}

#[derive(Clone)]
pub(crate) struct ExactRetirementSettlement {
    profile: Arc<str>,
    proof: CancellationToken,
}

impl RetirementTarget {
    fn observe_exact_settlement(&self, lease: &Lease) {
        if let Some(settlement) = &self.exact_settlement {
            lease.retirement().observe_settlement(&settlement.proof);
        }
    }

    /// Observe the exact retirement without starting another teardown.
    pub async fn wait_for_exact_settlement(&self) {
        self.exact_settlement
            .as_ref()
            .expect("exact retirement target")
            .proof
            .cancelled()
            .await;
    }

    pub fn is_unowned(&self) -> bool {
        self.lease.is_none()
            && self.identity.is_none()
            && self.scopes.is_empty()
            && matches!(self.prime, PrimeOwnership::NotPrime)
            && !self.journalled
    }
}

impl<S: BroadcastSink> Supervisor<S> {
    pub fn retired_binding_targets(&self) -> Vec<(String, RetirementTarget)> {
        let leases = {
            let table = lock_recover(&self.lifecycle);
            table
                .owned_leases()
                .into_iter()
                .filter(|lease| {
                    !table.is_owned(lease.session_id())
                        && lease.retirement().binding_checkpoint_delegated()
                })
                .collect::<Vec<_>>()
        };
        leases
            .into_iter()
            .filter_map(|lease| {
                let id = lease.session_id().to_owned();
                self.capture_retirement(&id)
                    .ok()
                    .filter(|target| target.lease.as_ref() == Some(&lease))
                    .map(|target| (id, target))
            })
            .collect()
    }

    pub fn capture_handoff_retirement(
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

    pub async fn complete_unowned_fenced_handoff(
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
        drop(workers);
        if !super::publish::complete_stopped_worker_work(
            &*self.sink,
            &self.next_seqs,
            session_id,
            None,
        ) {
            return Err(SupervisorError::TeardownPending(session_id.to_owned()));
        }
        if !stopped_already_persisted
            && !super::publish_next_persisted(
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                crate::acp::event_sender::AcpEventData::from_host(Event::Stopped {
                    reason: "user_stopped".to_owned(),
                    initiator: None,
                }),
            )
            .1
        {
            return Err(SupervisorError::TeardownPending(session_id.to_owned()));
        }
        Ok(())
    }
    /// A running lease for `session_id`, as a live worker would hold.
    #[cfg(any(test, debug_assertions))]
    pub fn admit_running_for_test(&self, session_id: &str) -> Lease {
        let mut lifecycle = lock_recover(&self.lifecycle);
        let lease = lifecycle
            .admit(session_id, crate::acp::runner_lifecycle::ResumeKind::Spawn)
            .expect("admit a test lease");
        lifecycle
            .install(&lease, None)
            .expect("install a test lease");
        lease
    }

    pub fn capture_retirement(
        &self,
        session_id: &str,
    ) -> Result<RetirementTarget, SupervisorError> {
        self.capture_retirement_inner(session_id, None)
    }

    /// The exact owned lease can be captured while the Stop's registry check is still busy.
    pub fn capture_owned_retirement(&self, expected: &Lease) -> Option<RetirementTarget> {
        let session_id = expected.session_id();
        let lifecycle = lock_recover(&self.lifecycle);
        if lifecycle.current_lease(session_id).as_ref() != Some(expected) {
            return None;
        }
        let mut target = RetirementTarget::from_owned_lease(expected.clone());
        target.identity = target.identity.or_else(|| {
            lifecycle
                .running(session_id)
                .and_then(|(_, identity)| identity)
        });
        Some(target)
    }

    /// Caller holds native lifecycle exclusion through the journal removal and the scope update.
    pub fn prepare_unretired_handoff_rebase<'a>(
        &self,
        row: &'a crate::session::Instance,
        storage: &crate::session::Storage,
    ) -> anyhow::Result<impl FnOnce() -> anyhow::Result<()> + 'a> {
        use crate::acp::establishment::{EstablishmentRefusal, NativeSessionPermission};

        let prepared = (|| -> anyhow::Result<_> {
            let (lease, running) = {
                let lifecycle = lock_recover(&self.lifecycle);
                let Some(lease) = lifecycle.current_lease(&row.id) else {
                    return Ok(None);
                };
                (
                    lease,
                    lifecycle.running(&row.id).and_then(|(_, owner)| owner),
                )
            };
            let Some(source) = lease.native_scope()? else {
                anyhow::ensure!(
                    row.acp_session_id.is_none(),
                    EstablishmentRefusal::Unconfirmed
                );
                return Ok(None);
            };
            let custody = lease
                .retirement()
                .identity_scope()
                .ok_or(EstablishmentRefusal::Unconfirmed)?;
            anyhow::ensure!(
                running == Some(custody.owner)
                    && !lease.cancellation().is_cancelled()
                    && custody.source_context == Some(source.context)
                    && custody.matches(row),
                EstablishmentRefusal::Superseded
            );
            let projection = lease
                .retirement()
                .establishment_projection()
                .ok_or(EstablishmentRefusal::Unconfirmed)?;
            let receipt = projection
                .receipt_snapshot()
                .ok_or(EstablishmentRefusal::Unconfirmed)?;
            let applied = projection
                .applied()
                .ok_or(EstablishmentRefusal::Unconfirmed)?;
            let current = receipt.current_applied_postimage(row, storage, &custody.owner)?;
            anyhow::ensure!(
                current.attempt_id == applied.attempt_id
                    && current.choice == applied.choice
                    && source.choice.as_deref() == Some(&current.choice)
                    && custody.scope.context == current.context,
                EstablishmentRefusal::Superseded
            );
            let registry = worker_registry::try_registry_lock(&row.id)?
                .ok_or(worker_registry::RegistryBusy)?;
            NativeSessionPermission::check_stamp_owner(&receipt, &registry)?;
            Ok(Some((lease, source, custody, registry)))
        })()?;

        Ok(move || {
            let Some((lease, source, custody, _registry)) = prepared else {
                return Ok(());
            };
            let retirement = lease.retirement();
            let mut identity = lock_recover(&retirement.identity_scope);
            let mut binding = lock_recover(&retirement.binding_checkpoint);
            if lease.cancellation().is_cancelled() {
                return Ok(());
            }
            anyhow::ensure!(
                identity
                    .as_ref()
                    .is_some_and(|scope| Arc::ptr_eq(scope, &custody))
                    && binding.as_ref().is_some_and(|checkpoint| {
                        checkpoint.source_context == source.context
                            && checkpoint.destination.context == custody.scope.context
                            && checkpoint.destination.choice == custody.scope.choice
                    })
                    && lease.resolve_establishment_scope(
                        &source,
                        custody.scope.clone(),
                        row.lifecycle_generation,
                    ),
                EstablishmentRefusal::Superseded
            );
            *identity = None;
            *binding = None;
            Ok(())
        })
    }

    pub fn capture_worker_retirement(
        &self,
        session_id: &str,
        profile: &str,
        runner: RunnerIdentity,
        term_grace: Duration,
    ) -> Result<RetirementTarget, SupervisorError> {
        self.capture_retirement_inner(session_id, Some((profile, runner, term_grace)))
    }

    fn capture_retirement_inner(
        &self,
        session_id: &str,
        exact: Option<(&str, RunnerIdentity, Duration)>,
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
        let record =
            worker_registry::load_strict(session_id).map_err(super::launch::registry_error)?;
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
        if let Some((profile, runner, _)) = exact {
            if identity != Some(runner)
                || (lease.is_some() && running_identity != Some(runner))
                || !record.as_ref().is_some_and(|record| {
                    record.session_id == session_id
                        && record.source_profile.as_deref() == Some(profile)
                        && runner.owns_record(record)
                })
            {
                return Err(SupervisorError::Superseded(session_id.into()));
            }
        }
        let exact_settlement = exact.map(|(profile, _, _)| ExactRetirementSettlement {
            profile: Arc::from(profile),
            proof: CancellationToken::new(),
        });
        Ok(RetirementTarget {
            lease,
            identity,
            scopes,
            prime,
            journalled: false,
            term_grace: exact.map(|(_, _, grace)| grace),
            exact_settlement,
        })
    }

    /// Pure producer check. A journalled retirement retains this exact entry
    /// until the controller acknowledges its native metadata checkpoint.
    pub fn binding_producer_is_current(&self, target: &RetirementTarget) -> bool {
        target.lease.as_ref().is_some_and(|lease| {
            let table = lock_recover(&self.lifecycle);
            !table.is_owned(lease.session_id())
                && table.current_lease(lease.session_id()).as_ref() == Some(lease)
        })
    }

    /// Caller retains native exclusion; a journal's existing ACK is not delegated.
    pub fn register_delegated_binding_retirement(
        &self,
        target: &RetirementTarget,
        checkpoint: Option<NativeBindingCheckpoint>,
    ) -> Result<(), SupervisorError> {
        if let Some(lease) = &target.lease {
            let mut lifecycle = lock_recover(&self.lifecycle);
            if lifecycle.current_lease(lease.session_id()).as_ref() != Some(lease)
                || (lifecycle.retirement_ack_required(lease)
                    && !lease.retirement().binding_checkpoint_delegated())
                || (lease.retirement().binding_checkpoint().is_some() && checkpoint.is_none())
                || !lifecycle.require_retirement_ack(lease)
            {
                return Err(SupervisorError::TeardownPending(lease.session_id().into()));
            }
            lease.retirement().delegate_binding_checkpoint(true);
            if let Some(checkpoint) = checkpoint {
                lease.retirement().record_binding_checkpoint(checkpoint);
            }
        }
        Ok(())
    }

    pub fn checkpoint_retired_establishment(
        &self,
        native: &dyn crate::session::SessionStore,
        target: &RetirementTarget,
        checkpoint: &NativeBindingCheckpoint,
    ) -> anyhow::Result<Option<crate::acp::state::NativeObservationScope>> {
        use crate::acp::establishment::{AcpEstablishment, EstablishmentRefusal};
        use crate::acp::event_sender::EstablishmentResolution;
        let Some(lease) = &target.lease else {
            return Ok(None);
        };
        let Some(projection) = lease.retirement().establishment_projection() else {
            return Ok(None);
        };
        anyhow::ensure!(
            self.binding_producer_is_current(target),
            EstablishmentRefusal::Superseded
        );
        let Some(delivery) = projection.seal_retirement() else {
            return Ok(None);
        };
        let original = lease
            .native_scope()
            .map_err(|_| EstablishmentRefusal::Unconfirmed)?
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let same_attempt = checkpoint
            .source
            .authority
            .is_some_and(|key| key.id == delivery.attempt.id)
            && original.choice.as_ref().is_some_and(|choice| {
                choice
                    .authority
                    .is_some_and(|key| key.id == delivery.attempt.id)
            });
        if let Some(receipt) = &delivery.receipt {
            anyhow::ensure!(
                receipt.attempt.same_source(&delivery.attempt)
                    && Some(receipt.owner) == target.identity
                    && receipt.owner.birth_fingerprint.is_some(),
                EstablishmentRefusal::Unconfirmed
            );
        } else {
            anyhow::ensure!(
                delivery.failure.is_some(),
                EstablishmentRefusal::Unconfirmed
            );
        }
        let row = native
            .load()?
            .into_iter()
            .find(|row| row.id == delivery.attempt.session_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            delivery
                .attempt
                .matches_physical_source(&row, native.storage())?
                && checkpoint.destination.context
                    == crate::acp::state::NativeEventContext::capture(&row, native.storage())?,
            EstablishmentRefusal::Superseded
        );
        if !same_attempt {
            // The rejected attempt no longer owns the durable selection. Its exact producer can
            // discharge retirement debt, but cannot adopt or mutate the restored conversation.
            anyhow::ensure!(
                delivery.definitive_failure()
                    && row.matches_restored_acp_establishment(&delivery.attempt)
                    && original.context == checkpoint.source_context
                    && original.choice.as_deref() == Some(checkpoint.source.as_ref())
                    && checkpoint
                        .destination
                        .choice
                        .as_ref()
                        .is_some_and(|choice| choice.matches(&row))
                    && projection.finish_retirement_checkpoint(&delivery),
                EstablishmentRefusal::Superseded
            );
            delivery.resolve(EstablishmentResolution::Retiring);
            return Ok(Some(checkpoint.destination.clone()));
        }
        if let Some(AcpEstablishment::Pending {
            attempt: successor, ..
        }) = &row.acp_establishment
        {
            if successor.id != delivery.attempt.id {
                let prior_applied = delivery
                    .receipt
                    .as_ref()
                    .and_then(|receipt| receipt.postimage(successor.source_context).ok());
                anyhow::ensure!(
                    successor.source_context == checkpoint.source_context
                        && successor
                            .preimage
                            .authority
                            .is_some_and(|key| key.id == delivery.attempt.id)
                        && (&successor.preimage == checkpoint.source.as_ref()
                            || prior_applied
                                .as_ref()
                                .is_some_and(|postimage| postimage.choice == successor.preimage))
                        && successor.destination.matches(&row)
                        && checkpoint
                            .destination
                            .choice
                            .as_ref()
                            .is_some_and(|choice| choice.matches(&row)),
                    EstablishmentRefusal::Superseded
                );
                anyhow::ensure!(
                    projection.finish_retirement_checkpoint(&delivery),
                    EstablishmentRefusal::Superseded
                );
                delivery.resolve(EstablishmentResolution::Superseded);
                return Ok(Some(checkpoint.destination.clone()));
            }
        }
        let (resolution, destination, generation) = projection
            .retirement_checkpoint_under_native_lock(
                native,
                self.sink.as_ref(),
                &checkpoint.destination,
            )?;
        anyhow::ensure!(
            self.binding_producer_is_current(target)
                && lease.resolve_establishment_scope(&original, destination.clone(), generation)
                && projection.finish_retirement_checkpoint(&delivery),
            EstablishmentRefusal::Superseded
        );
        delivery.resolve(match resolution {
            EstablishmentResolution::Applied(_) => EstablishmentResolution::Retiring,
            other => other,
        });
        Ok(Some(destination))
    }

    pub fn acknowledge_retirement(&self, target: &RetirementTarget) -> Result<(), SupervisorError> {
        if let Some(lease) = &target.lease {
            if !lock_recover(&self.lifecycle).acknowledge_retirement(lease) {
                return Err(SupervisorError::TeardownPending(lease.session_id().into()));
            }
        }
        Ok(())
    }

    pub async fn shutdown_captured_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_captured_and_wait_with_initiator(session_id, target, deadline, None)
            .await
    }

    pub async fn shutdown_captured_and_wait_with_initiator(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
        initiator: Option<String>,
    ) -> Result<(), SupervisorError> {
        if let Some(lease) = &target.lease {
            target.observe_exact_settlement(lease);
        }
        self.shutdown_and_wait_with_policy(
            session_id,
            deadline,
            false,
            Some(target),
            StopFence {
                initiator: initiator.as_deref(),
                ..StopFence::default()
            },
        )
        .await
    }

    pub async fn shutdown_captured_and_delete_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_policy(
            session_id,
            deadline,
            true,
            Some(target),
            StopFence::default(),
        )
        .await
    }

    pub async fn shutdown_retained_stop_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        claim: Option<(&worker_registry::StopIntent, &worker_registry::WorkerRecord)>,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            deadline,
            false,
            Some(target),
            StopFence {
                preserve_restart: true,
                claim,
                ..StopFence::default()
            },
            false,
        )
        .await
    }

    /// Stop a worker, keeping its agent-side transcript resumable.
    pub async fn shutdown(&self, session_id: &str) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_with_reason(
            session_id,
            "user_stopped",
            false,
            None,
            StopFence::default(),
        )
        .await
    }

    /// Stop a worker reclaimed for inactivity; with `observed` (the epoch and
    /// its admission count when seen idle), only while that epoch is still
    /// running and has admitted no prompt since.
    pub async fn shutdown_idle(
        &self,
        session_id: &str,
        observed: (&Lease, u64),
        activity_seq: u64,
        stamp: crate::time::Timestamp,
    ) -> Result<IdleRetirement, SupervisorError> {
        self.accept_stop(
            session_id,
            "idle_auto_stop",
            false,
            None,
            StopFence {
                observed: Some(observed.0),
                admissions: Some(observed.1),
                activity_seq: Some(activity_seq),
                preserve_restart: true,
                claim: None,
                dormancy_stamp: Some(stamp),
                ..StopFence::default()
            },
        )
        .await?
        .map(|(lease, _driver)| IdleRetirement { lease })
        .ok_or_else(|| SupervisorError::Superseded(session_id.into()))
    }

    #[cfg(any(test, debug_assertions))]
    pub async fn retire_captured_connection_for_test(
        &self,
        target: &RetirementTarget,
    ) -> anyhow::Result<()> {
        let lease = target.lease.as_ref().expect("captured connection lease");
        {
            let mut workers = self.workers.lock().await;
            let mut lifecycle = lock_recover(&self.lifecycle);
            anyhow::ensure!(
                lifecycle
                    .running(lease.session_id())
                    .is_some_and(|(current, owner)| {
                        current == *lease && owner == target.identity
                    }),
                "captured connection was superseded"
            );
            anyhow::ensure!(
                matches!(
                    lifecycle.begin_connection_retirement(lease),
                    crate::acp::runner_lifecycle::StopDecision::TearDown { .. }
                ),
                "captured connection cannot retire"
            );
            let worker = workers
                .remove(lease.session_id())
                .expect("the captured connection owns its worker");
            assert_eq!(worker.lease, *lease);
            lease.retirement().record_worker(worker);
        }
        self.settle_accepted_stop(lease).await;
        Ok(())
    }

    pub async fn settle_idle_retirement(&self, retirement: IdleRetirement) {
        self.settle_accepted_stop(&retirement.lease).await;
    }

    /// Permanently discard a worker and wait for its matching retirement.
    /// Reversible stops must not delete the adapter-side transcript.
    pub async fn shutdown_and_delete_and_wait(
        &self,
        session_id: &str,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_policy(session_id, deadline, true, None, StopFence::default())
            .await
    }

    /// Wait for an in-flight launch and its teardown, not merely cancellation.
    pub async fn shutdown_and_wait(
        &self,
        session_id: &str,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_policy(session_id, deadline, false, None, StopFence::default())
            .await
    }

    async fn shutdown_and_wait_with_pending_cancellation(
        &self,
        session_id: &str,
        deadline: Duration,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        fence: StopFence<'_>,
        cancel_pending: bool,
    ) -> Result<(), SupervisorError> {
        let deadline = tokio::time::Instant::now() + deadline;
        let constructor = lock_recover(&self.lifecycle).current_lease(session_id);
        let record_before = if expected.is_none() {
            worker_registry::load_strict(session_id).map_err(super::launch::registry_error)?
        } else {
            None
        };
        let identity_before = expected
            .and_then(|target| target.identity)
            .or_else(|| record_before.as_ref().map(RunnerIdentity::from_record));
        let stop = async {
            if !fence.preserve_restart
                && !expected.is_some_and(|target| target.exact_settlement.is_some())
            {
                self.cancel_restart_request(session_id).await;
            }
            self.shutdown_with_reason_and_pending_cancellation(
                session_id,
                fence.stop_reason.unwrap_or("user_stopped"),
                delete_adapter_state,
                expected,
                fence,
                cancel_pending,
            )
            .await
        };
        let (stopped, deadline) = if expected.is_some_and(|target| target.term_grace.is_some()) {
            let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
            let stopped = stop.await;
            (stopped, tokio::time::Instant::now() + wait)
        } else {
            let stopped = tokio::time::timeout_at(deadline, stop)
                .await
                .map_err(|_| SupervisorError::TeardownPending(session_id.into()))?;
            (stopped, deadline)
        };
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
            if let Some(lease) = constructor
                .as_ref()
                .filter(|lease| lease.original_constructor_completed())
            {
                let original = RetirementTarget {
                    lease: Some(lease.clone()),
                    identity: lease.spawned_runner(),
                    scopes: lease.scopes(),
                    prime: lease.prime(),
                    journalled: false,
                    term_grace: None,
                    exact_settlement: None,
                };
                tokio::time::timeout_at(
                    deadline,
                    self.shutdown_with_reason_and_pending_cancellation(
                        session_id,
                        fence.stop_reason.unwrap_or("user_stopped"),
                        delete_adapter_state,
                        Some(expected.unwrap_or(&original)),
                        fence,
                        cancel_pending,
                    ),
                )
                .await
                .map_err(|_| SupervisorError::TeardownPending(session_id.into()))??;
                if !still_owned() {
                    break;
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() && still_owned() {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
        }
        let child_owner = match expected {
            Some(target) => target.lease.as_ref(),
            None => constructor.as_ref(),
        };
        while child_owner.is_some_and(|lease| lease.owned_child_wait_pending()) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
            tokio::time::sleep(TEARDOWN_POLL.min(remaining)).await;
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
        fence: StopFence<'_>,
    ) -> Result<(), SupervisorError> {
        self.shutdown_with_reason_and_pending_cancellation(
            session_id,
            stop_reason,
            delete_adapter_state,
            expected,
            fence,
            true,
        )
        .await
    }

    async fn shutdown_with_reason_and_pending_cancellation(
        &self,
        session_id: &str,
        stop_reason: &str,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        fence: StopFence<'_>,
        cancel_pending: bool,
    ) -> Result<(), SupervisorError> {
        // Serialize captured-stop cancellation with release of a failed proxy
        // birth. A Stop on the constructor before birth still follows the lease.
        let retry_gate = expected
            .filter(|target| target.identity.is_some())
            .and_then(|target| target.lease.as_ref())
            .and_then(|lease| lease.retirement().proxy_retry_gate());
        let captured_gate = match retry_gate {
            Some(gate) => Some(gate.lock().await),
            None => None,
        };
        if expected.is_some_and(RetirementTarget::targets_retired_proxy) {
            return Err(SupervisorError::Superseded(session_id.into()));
        }
        let terminal = fence.terminal.unwrap_or(StopTerminal::Publish);
        let initiator = fence.initiator.map(str::to_owned);
        let keeps_carried = fence.keeps_carried;
        let observed = fence.observed;
        let exact = expected.is_some_and(|target| target.exact_settlement.is_some());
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
        let (carried, orphan) = if terminal == StopTerminal::Publish
            && observed.is_none()
            && !keeps_carried
            && !exact
        {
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
                crate::acp::event_sender::AcpEventData::from_host(Event::Stopped {
                    reason: reason.into(),
                    initiator: initiator.clone(),
                }),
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
        // An exact Worker stop may not cancel another producer's request lane.
        let _stop_request = if observed.is_some() || exact {
            None
        } else if cancel_pending || keeps_carried {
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
        let fence = StopFence {
            terminal: Some(terminal),
            ..fence
        };
        drop(captured_gate);
        if let Some((lease, _driver)) = self
            .accept_stop(
                session_id,
                stop_reason,
                delete_adapter_state,
                expected,
                fence,
            )
            .await?
        {
            self.settle_accepted_stop(&lease).await;
        }
        Ok(())
    }

    async fn settle_accepted_stop(&self, lease: &Lease) {
        let mut driver = StopSettlementOnDrop {
            lifecycle: &self.lifecycle,
            notify: &self.worker_notify,
            lease,
            completed: false,
        };
        for identity in lease.retirement_runners() {
            self.process_control.capture_stop(identity);
        }
        self.retire_deferred_clients(lease).await;
        let settlement = tear_down_lease(&*self.process_control, lease, false).await;
        self.settle_sweeping_if_owed(lease, settlement).await;
        driver.completed = true;
    }

    pub(super) async fn retire_deferred_clients(&self, lease: &Lease) {
        let _driver = lease.retirement().gate.lock().await;
        let identity_drain = self.prepare_deferred_retirement(lease).await;
        if !retire_registered_clients_locked(&self.lifecycle, lease).await {
            return;
        }
        let join_drain = identity_drain
            || lock_recover(&lease.retirement().retiring_construction)
                .as_ref()
                .is_some_and(|construction| construction.drain);
        if join_drain {
            settle_retained_drain(lease, false).await;
        }
        // No await follows removal: cancellation cannot release the original
        // work token before the nested clients and retained publisher finish.
        lock_recover(&lease.retirement().retiring_construction).take();
    }

    async fn prepare_deferred_retirement(&self, lease: &Lease) -> bool {
        use super::DeferredConstruction as Pending;
        let needs_publisher = {
            let pending = lock_recover(&lease.retirement().deferred);
            matches!(
                pending.as_ref(),
                Some(Pending::Registration { .. } | Pending::Installation(_))
            )
        };
        if needs_publisher {
            quiesce_retained_drain(lease).await;
        }
        let mut pending = { lock_recover(&lease.retirement().deferred).take() };
        if pending.is_some() {
            let work = pending.as_mut().and_then(Pending::take_constructor);
            let mut retained = lock_recover(&lease.retirement().retiring_construction);
            match retained.as_mut() {
                Some(construction) => {
                    // One original token covers all setup payloads already
                    // transferred to this exact lease's serialized driver.
                    if construction.work.is_none() {
                        construction.work = work;
                    }
                }
                None => *retained = Some(RetiringConstruction { work, drain: false }),
            }
        }
        let (client, inbound, context_reset) = match pending {
            Some(Pending::Registration {
                mut connection,
                finish,
                ..
            }) => {
                let Some(mut client) = connection.take_retiring_client() else {
                    return false;
                };
                let Some(inbound) = client.take_inbound() else {
                    return false;
                };
                (
                    Arc::new(client),
                    inbound,
                    finish.and_then(|finish| finish.context_reset),
                )
            }
            Some(Pending::Installation(installation)) => {
                let super::ConstructionInstallation {
                    client,
                    inbound,
                    finish,
                    ..
                } = *installation;
                (client, inbound, finish.context_reset)
            }
            Some(Pending::PostInstall(..)) | None => return false,
        };
        capture_adapter_route(lease, &client, lease.spawned_runner());
        lease.retirement().record_client(&client, true);
        self.start_retiring_drain(
            lease.session_id().to_owned(),
            lease.clone(),
            inbound,
            context_reset,
        );
        if let Some(construction) = lock_recover(&lease.retirement().retiring_construction).as_mut()
        {
            construction.drain = true;
        }
        true
    }

    async fn accept_stop(
        &self,
        session_id: &str,
        stop_reason: &str,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        fence: StopFence<'_>,
    ) -> Result<Option<(Lease, Option<crate::acp::runner_lifecycle::StopDriver>)>, SupervisorError>
    {
        let captured = if expected.is_none() {
            self.capture_retirement(session_id).ok()
        } else {
            None
        };
        let expected = expected.or(captured.as_ref());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            match self.try_accept_stop(
                session_id,
                stop_reason,
                delete_adapter_state,
                expected,
                &fence,
            ) {
                Err(SupervisorError::RegistryBusy)
                    if fence.observed.is_none() && tokio::time::Instant::now() < deadline => {}
                result => return result,
            }
            tokio::time::sleep(
                Duration::from_millis(2)
                    .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
            )
            .await;
        }
    }

    fn try_accept_stop(
        &self,
        session_id: &str,
        stop_reason: &str,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        fence: &StopFence<'_>,
    ) -> Result<Option<(Lease, Option<crate::acp::runner_lifecycle::StopDriver>)>, SupervisorError>
    {
        let term_grace = expected.and_then(|target| target.term_grace);
        // Native revision/reload happens before either global map is acquired.
        // Only idle reclamation depends on a persisted dormancy stamp.
        let _native = if let (Some(observed), Some(stamp)) = (fence.observed, fence.dormancy_stamp)
        {
            let scope = observed
                .native_scope()
                .ok()
                .flatten()
                .ok_or_else(|| SupervisorError::Superseded(session_id.into()))?;
            Some(
                scope
                    .fence
                    .try_lock_observation_matching(|row| {
                        row.idle_dormant_since == Some(stamp)
                            && row.queued_prompts.is_empty()
                            && row.ensure_startable().is_ok()
                            && row.is_structured()
                            && row.terminal_handoff.is_none()
                            && !row.is_snoozed()
                            && row.launch_is_finalized()
                    })
                    .map_err(|_| SupervisorError::Superseded(session_id.into()))?
                    .ok_or(SupervisorError::RegistryBusy)?,
            )
        } else {
            None
        };
        let mut workers = self
            .workers
            .try_lock()
            .map_err(|_| SupervisorError::RegistryBusy)?;
        let mut lifecycle = match self.lifecycle.try_lock() {
            Ok(lifecycle) => lifecycle,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(SupervisorError::RegistryBusy),
        };
        if expected.is_some_and(RetirementTarget::targets_retired_proxy) {
            return Err(SupervisorError::Superseded(session_id.into()));
        }
        let registry = worker_registry::try_registry_lock(session_id)
            .map_err(super::launch::registry_error)?
            .ok_or(SupervisorError::RegistryBusy)?;
        if let Some((intent, frozen)) = fence.claim {
            let claimed = registry
                .claim_stop(intent)
                .map_err(super::launch::registry_error)?;
            if claimed.as_ref().is_none_or(|current| {
                RunnerIdentity::from_record(current) != RunnerIdentity::from_record(frozen)
                    || current.started_at != frozen.started_at
                    || current.socket_path != frozen.socket_path
                    || current.source_profile != frozen.source_profile
                    || current.scope != frozen.scope
                    || PrimeOwnership::from_record(current) != PrimeOwnership::from_record(frozen)
            }) {
                return Err(SupervisorError::Superseded(session_id.into()));
            }
        }
        let record = match registry.record() {
            Ok(record) => record,
            Err(error) => {
                warn!(target: "acp.supervisor", session = %session_id, %error,
                    "stop could not read worker record; retirement scope unknown");
                None
            }
        };
        if let Some(observed) = fence.observed {
            let current = lifecycle.running(session_id).map(|(lease, _)| lease);
            let activity_changed = if let Some(seq) = fence.activity_seq {
                super::try_activity_seq(&self.next_seqs, session_id)
                    .ok_or(SupervisorError::RegistryBusy)?
                    != seq
                    || observed
                        .retirement()
                        .pending_publications
                        .load(std::sync::atomic::Ordering::Acquire)
                        != 0
            } else {
                false
            };
            if current.as_ref() != Some(observed)
                || activity_changed
                || fence.admissions != Some(observed.admissions())
                || registry
                    .stop()
                    .map_err(super::launch::registry_error)?
                    .is_some()
            {
                return Err(SupervisorError::Superseded(session_id.into()));
            }
        }
        let mut captured_lease = expected.and_then(|target| target.lease.as_ref());
        if let Some(target) = expected {
            if let Some(exact) = &target.exact_settlement {
                if !target.identity.is_some_and(|identity| {
                    record.as_ref().is_some_and(|record| {
                        record.source_profile.as_deref() == Some(exact.profile.as_ref())
                            && identity.owns_record(record)
                    })
                }) {
                    return Err(SupervisorError::Superseded(session_id.into()));
                }
                if let Some(current) = lifecycle.current_lease(session_id) {
                    if Some(&current) != target.lease.as_ref() {
                        // Only the same runner's concurrent retirement can prove this stop.
                        if current.spawned_runner() == target.identity {
                            target.observe_exact_settlement(&current);
                        }
                        return Err(SupervisorError::TeardownPending(session_id.into()));
                    }
                    if lifecycle.running(session_id).and_then(|(_, runner)| runner)
                        != target.identity
                    {
                        return Err(SupervisorError::TeardownPending(session_id.into()));
                    }
                } else if !target.journalled {
                    captured_lease = None;
                }
            }
            if !lifecycle.prepare_captured_stop(session_id, captured_lease) {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
            if target.journalled
                && target
                    .lease
                    .as_ref()
                    .is_some_and(|lease| !lifecycle.require_retirement_ack(lease))
            {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
        }
        if let Some(handle) = workers.get(session_id) {
            if lifecycle.current_lease(session_id).as_ref() != Some(&handle.lease) {
                return Err(SupervisorError::TeardownPending(session_id.into()));
            }
        }
        if captured_lease.is_some_and(|lease| !lifecycle.is_live(lease)) {
            // The captured producer is already settled and awaits its journal ACK.
            return Ok(None);
        }
        let (lease, identity) = match lifecycle.begin_stop_with_initiator(
            session_id,
            stop_reason,
            fence.initiator,
            delete_adapter_state,
            fence.terminal.unwrap_or(StopTerminal::Publish),
        ) {
            StopDecision::TearDown { lease, identity } => (lease, identity),
            StopDecision::CancelRequested | StopDecision::AlreadyStopping => return Ok(None),
            StopDecision::NotOwned => {
                let target =
                    expected.ok_or_else(|| SupervisorError::UnknownSession(session_id.into()))?;
                let identity = target
                    .identity
                    .filter(|identity| {
                        identity.birth_fingerprint.is_some()
                            && record
                                .as_ref()
                                .is_some_and(|record| identity.owns_record(record))
                    })
                    .ok_or_else(|| SupervisorError::UnknownSession(session_id.into()))?;
                lifecycle.note_generation(session_id, identity.generation);
                let lease = lifecycle
                    .adopt_for_stop(session_id)
                    .ok_or_else(|| SupervisorError::TeardownPending(session_id.into()))?;
                if !lease.record_runner(identity) {
                    return Err(SupervisorError::Superseded(session_id.into()));
                }
                let _ = lifecycle.begin_stop_with_initiator(
                    session_id,
                    stop_reason,
                    fence.initiator,
                    delete_adapter_state,
                    fence.terminal.unwrap_or(StopTerminal::Publish),
                );
                (lease, Some(identity))
            }
        };
        if let Some(target) = expected {
            if Some(&lease) != target.lease.as_ref() {
                target.observe_exact_settlement(&lease);
            }
            if target.exact_settlement.is_some() && !fence.preserve_restart {
                // Only an accepted exact stop can cancel the matching restart lane.
                if let Some((_, cancellation, carried)) =
                    lock_recover(&self.restart_requests).get(session_id)
                {
                    cancellation.cancel();
                    carried.close_and_clear();
                }
            }
            lease.record_prime(target.prime.clone());
            for scope in &target.scopes {
                lease.record_scope(scope.clone());
            }
        }
        if let Some(record) = record
            .as_ref()
            .filter(|record| identity.is_some_and(|identity| identity.owns_record(record)))
        {
            if lease.prime() == PrimeOwnership::Unresolved {
                lease.record_prime(PrimeOwnership::from_record(record));
            }
            lease.record_scope(record.scope.clone());
        }
        if let Some(handle) = workers.get(session_id) {
            capture_adapter_route_from_record(&lease, &handle.client, identity, record.as_ref());
        }
        if let Some(handle) = workers.remove(session_id) {
            lease.retirement().record_worker(handle);
        }
        if !fence.preserve_restart {
            if let Some(record) = record.as_ref().filter(|record| {
                identity.is_some_and(|identity| {
                    identity.birth_fingerprint.is_some() && identity.owns_record(record)
                })
            }) {
                if let Err(error) = registry.clear_restart_for(record) {
                    warn!(target: "acp.supervisor", session = %session_id, %error,
                                    "accepted stop could not cancel its preceding restart marker");
                }
            }
        }
        let driver = identity
            .zip(term_grace)
            .map(|(runner, grace)| lease.drive_stop(runner, grace));
        Ok(Some((lease, driver)))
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
            if let Err(error) = client.shutdown().await {
                warn!(target: "acp.supervisor", session = %id, %error,
                    "detach shutdown incomplete; retaining its original client and publisher");
                continue;
            }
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

    /// Settles a `Stopped` owed with no lease. A live lease settles its own debt.
    pub async fn settle_owed_stop(&self, session_id: &str) -> bool {
        let claim = {
            let _workers = self.workers.lock().await;
            let phase = lock_recover(&self.lifecycle).phase(session_id);
            claim_orphan_stop(&self.orphan_stops, session_id, phase == WorkerPhase::Absent)
        };
        match claim {
            Ok(None) => true,
            Ok(Some(event)) => publish_orphan_stop(
                &self.orphan_stops,
                self.sink.as_ref(),
                &self.next_seqs,
                session_id,
                event,
            ),
            Err(()) => false,
        }
    }

    #[cfg(test)]
    fn finish_orphan_stop(&self, session_id: &str, settled: bool) {
        finish_orphan_entry(&self.orphan_stops, session_id, settled);
    }

    pub async fn retry_pending_teardowns_in(
        self: &Arc<Self>,
        work: &crate::runtime_work::RuntimeWork,
    ) {
        self.retry_teardowns(Some((self, work))).await;
    }

    #[cfg(any(test, debug_assertions))]
    pub async fn retry_pending_teardowns(&self) {
        self.retry_teardowns(None).await;
    }

    async fn retry_teardowns(
        &self,
        owned: Option<(&Arc<Self>, &crate::runtime_work::RuntimeWork)>,
    ) {
        let owed: Vec<_> = lock_recover(&self.orphan_stops).keys().cloned().collect();
        for id in owed {
            self.settle_owed_stop(&id).await;
        }
        let ids = lock_recover(&self.lifecycle).retry_ids_after(TEARDOWN_ORPHAN_GRACE);
        for id in ids {
            let (claim, driver) = {
                let mut lifecycle = lock_recover(&self.lifecycle);
                let Some(claim) = lifecycle.claim_retry(&id, TEARDOWN_ORPHAN_GRACE) else {
                    continue;
                };
                let driver = claim.lease.resume_stop_driver();
                (claim, driver)
            };
            if let Some((supervisor, work)) = owned.filter(|_| driver.is_some()) {
                let supervisor = Arc::clone(supervisor);
                work.spawn("acp.exact_stop_retry", async move {
                    supervisor.retry_teardown(id, claim, driver).await;
                });
            } else {
                self.retry_teardown(id, claim, driver).await;
            }
        }
    }

    async fn retry_teardown(
        &self,
        id: String,
        claim: crate::acp::runner_lifecycle::RetryClaim,
        driver: Option<crate::acp::runner_lifecycle::StopDriver>,
    ) {
        // A constructor can disappear while its original handle is still installed.
        // Recover only the matching lease; a replacement never supplies our resources.
        {
            let mut workers = self.workers.lock().await;
            let current = lock_recover(&self.lifecycle).current_lease(&id);
            if current.as_ref() != Some(&claim.lease) {
                return;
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
        self.retire_deferred_clients(&claim.lease).await;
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
            return;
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
        let killed_before = driver.is_none() && claim.identity.is_some();
        let settlement = tear_down_lease(&*self.process_control, &claim.lease, killed_before).await;
        self.settle_sweeping_if_owed(&claim.lease, settlement).await;
        drop(driver);
    }

    /// Consume a restart marker found outside the reaper; honored only for the
    /// newest generation known for the session.
    pub fn take_late_restart_marker(&self, session_id: &str) -> bool {
        let Ok(Some(registry)) = worker_registry::try_registry_lock(session_id) else {
            return false;
        };
        let Ok(record) = registry.record() else {
            return false;
        };
        let on_disk = record.map_or(0, |record| record.generation);
        let Some(Some(marker)) = registry.claim_restart() else {
            return false;
        };
        drop(registry);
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

    /// Claim exact requested stops and separately settle proven original-owner exits.
    /// Return only restart requests consumed for that retired original.
    pub async fn reap_user_stopped(&self) -> Vec<String> {
        let leases = { lock_recover(&self.lifecycle).owned_leases() };
        let requested = leases
            .into_iter()
            .filter_map(|lease| {
                let id = lease.session_id().to_owned();
                let registry = worker_registry::try_registry_lock(&id).ok()??;
                let intent = registry.stop().ok()??;
                let record = registry.claim_stop(&intent).ok()??;
                let restart = worker_registry::peek_restart_marker(&id) == Some(record.generation);
                Some((id, lease, intent, record, restart))
            })
            .collect::<Vec<_>>();
        let mut restart_pending = Vec::new();
        for (id, lease, intent, record, restart) in requested {
            let target = match self.capture_retirement(&id) {
                Ok(target)
                    if target.lease.as_ref() == Some(&lease)
                        && target.identity == Some(RunnerIdentity::from_record(&record)) =>
                {
                    target
                }
                _ => continue,
            };
            if let Err(error) = self
                .shutdown_with_reason_and_pending_cancellation(
                    &id,
                    if restart {
                        "restart_pending"
                    } else {
                        "user_stopped"
                    },
                    false,
                    Some(&target),
                    StopFence {
                        preserve_restart: true,
                        claim: Some((&intent, &record)),
                        ..StopFence::default()
                    },
                    false,
                )
                .await
            {
                warn!(target: "acp.supervisor", %id, %error, "requested worker stop remains unsettled");
                continue;
            }
            if !self.is_owned(&id).await
                && !self
                    .process_control
                    .is_alive(RunnerIdentity::from_record(&record))
            {
                if let Ok(Some(registry)) = worker_registry::try_registry_lock(&id) {
                    if registry
                        .claim_restart_for_owner(RunnerIdentity::from_record(&record))
                        .unwrap_or(false)
                    {
                        restart_pending.push(id);
                    }
                }
            }
        }
        for candidate in self.reap_candidates().await {
            let id = candidate.id.clone();
            if self.reap_candidate(candidate).await == Some(true) {
                restart_pending.push(id);
            }
        }
        restart_pending
    }

    async fn reap_candidates(&self) -> Vec<ReapCandidate> {
        let candidates = {
            let workers = self.workers.lock().await;
            let table = lock_recover(&self.lifecycle);
            table
                .owned_leases()
                .into_iter()
                .filter_map(|lease| {
                    let id = lease.session_id();
                    if workers.get(id).is_some_and(is_test_worker) {
                        return None;
                    }
                    let identity = table.running(id).and_then(|(_, owner)| owner).or_else(|| {
                        (table.construction_is_pending(&lease)
                            && !lease.is_borrowed_attach()
                            && (lease.retirement().has_deferred()
                                || lease.retirement().deferred_is_claimed()))
                        .then(|| lease.spawned_runner())
                        .flatten()
                    });
                    Some(ReapCandidate {
                        id: id.to_owned(),
                        container: workers.get(id).and_then(|handle| handle.container.clone()),
                        lease,
                        identity,
                    })
                })
                .collect::<Vec<_>>()
        };
        candidates
            .into_iter()
            .filter(|candidate| {
                candidate.identity.is_some_and(|owner| {
                    owner.birth_fingerprint.is_some() && !self.process_control.is_alive(owner)
                })
            })
            .filter(|candidate| registry_disowns(&candidate.id, candidate.identity))
            .collect()
    }

    /// Tear down one candidate; `None` when a newer epoch replaced it since the snapshot.
    async fn reap_candidate(&self, candidate: ReapCandidate) -> Option<bool> {
        let ReapCandidate {
            id,
            lease,
            identity,
            container,
        } = candidate;
        let owner = identity.filter(|owner| owner.birth_fingerprint.is_some())?;
        let gone = match container {
            Some(name)
                if !worker_registry::stop_requested(&id)
                    && worker_registry::peek_restart_marker(&id) != Some(owner.generation) =>
            {
                probe_sandbox_container(name).await == ContainerState::Gone
            }
            _ => false,
        };
        {
            let mut workers = self.workers.lock().await;
            let mut lifecycle = lock_recover(&self.lifecycle);
            if lifecycle.current_lease(&id).as_ref() != Some(&lease)
                || workers.get(&id).is_some_and(|handle| handle.lease != lease)
                || self.process_control.is_alive(owner)
            {
                return None;
            }
            let registry = worker_registry::try_registry_lock(&id).ok()??;
            let record = registry.record().ok()?;
            if record
                .as_ref()
                .is_some_and(|record| !owner.disowns_record(record))
            {
                return None;
            }
            if !matches!(
                lifecycle.begin_connection_retirement(&lease),
                StopDecision::TearDown { .. }
            ) {
                return None;
            }
            if let Some(handle) = workers.remove(&id) {
                capture_adapter_route_from_record(
                    &lease,
                    &handle.client,
                    identity,
                    record.as_ref(),
                );
                lease.retirement().record_worker(handle);
            }
        }
        info!(target: "acp.supervisor", session = %id,
            "original owned process ended; settling only its retained custody");
        if gone
            && !worker_registry::stop_requested(&id)
            && worker_registry::peek_restart_marker(&id) != Some(owner.generation)
        {
            super::publish_next_persisted(
                &*self.sink,
                &self.next_seqs,
                &id,
                crate::acp::event_sender::AcpEventData::from_host(container_gone_error()),
            );
        }
        self.retire_deferred_clients(&lease).await;
        let settlement = tear_down_lease(&*self.process_control, &lease, false).await;
        self.settle_sweeping_if_owed(&lease, settlement).await;
        let restart = if !self.is_owned(&id).await {
            worker_registry::try_registry_lock(&id)
                .ok()
                .flatten()
                .and_then(|registry| registry.claim_restart_for_owner(owner).ok())
                .unwrap_or(false)
        } else {
            false
        };
        Some(restart)
    }

    /// Retire only the captured Worker, preserving pending Session requests.
    pub async fn retire_captured_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
        keeps_carried: bool,
    ) -> Result<(), SupervisorError> {
        if let Some(lease) = &target.lease {
            target.observe_exact_settlement(lease);
        }
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            deadline,
            false,
            Some(target),
            StopFence {
                preserve_restart: true,
                keeps_carried,
                ..StopFence::default()
            },
            false,
        )
        .await
    }

    /// Stop a worker being permanently discarded, releasing agent-side state
    /// via `session/delete`. Reversible stops must not use this.
    pub async fn shutdown_and_delete(&self, session_id: &str) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_with_reason(session_id, "user_stopped", true, None, StopFence::default())
            .await
    }

    /// Internal restart teardown preserves the claim that protects the stop/start sequence.
    pub async fn shutdown_and_wait_for_restart(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
        restart: &RestartRequestGuard,
        terminal: StopTerminal,
        preserve_legacy_quota: bool,
    ) -> Result<(), SupervisorError> {
        if restart.session_id() != session_id {
            return Err(SupervisorError::RestartInProgress(session_id.to_string()));
        }
        if restart.is_cancelled() {
            return Err(SupervisorError::spawn_cancelled(session_id));
        }
        let carried_initial = {
            let workers = self.workers.lock().await;
            let lifecycle = lock_recover(&self.lifecycle);
            workers
                .get(session_id)
                .filter(|handle| {
                    target.lease.as_ref() == Some(&handle.lease)
                        && lifecycle.current_lease(session_id).as_ref() == Some(&handle.lease)
                        && lifecycle.phase(session_id) == WorkerPhase::Running
                        && target.identity.is_some()
                        && target.identity == handle.client.connected_runner()
                        && !restart.is_cancelled()
                })
                .and_then(|handle| handle.client.take_initial_prompt_for_restart())
                .is_some_and(|input| restart.carried().try_extend(vec![input]).is_ok())
        };
        let terminal = if carried_initial {
            StopTerminal::Handoff
        } else {
            terminal
        };
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            deadline,
            false,
            Some(target),
            StopFence {
                preserve_restart: true,
                keeps_carried: true,
                terminal: Some(terminal),
                stop_reason: preserve_legacy_quota
                    .then_some(crate::acp::event_store::LEGACY_QUOTA_RESTART_STOP),
                ..StopFence::default()
            },
            false,
        )
        .await
    }

    async fn shutdown_and_wait_with_policy(
        &self,
        session_id: &str,
        deadline: Duration,
        delete_adapter_state: bool,
        expected: Option<&RetirementTarget>,
        fence: StopFence<'_>,
    ) -> Result<(), SupervisorError> {
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            deadline,
            delete_adapter_state,
            expected,
            fence,
            true,
        )
        .await
    }

    /// Stop the observed epoch of a worker whose turn ended on a usage limit;
    /// its closing `Stopped` is `rate_limited`, so the park stands.
    pub async fn shutdown_rate_limited(
        &self,
        session_id: &str,
        observed: (&Lease, u64),
        park_seq: u64,
    ) -> Result<(), SupervisorError> {
        self.shutdown_with_reason(
            session_id,
            "rate_limited",
            false,
            None,
            StopFence {
                observed: Some(observed.0),
                admissions: Some(observed.1),
                activity_seq: Some(park_seq),
                ..StopFence::default()
            },
        )
        .await
    }

    /// [`Self::shutdown_and_wait`] for a session parked on a usage limit: the
    /// closing `Stopped` is `rate_limited`, so the park stands.
    pub async fn shutdown_captured_parked_and_wait(
        &self,
        session_id: &str,
        target: &RetirementTarget,
        deadline: Duration,
    ) -> Result<(), SupervisorError> {
        self.cancel_restart_request(session_id).await;
        self.shutdown_and_wait_with_pending_cancellation(
            session_id,
            deadline,
            false,
            Some(target),
            StopFence {
                stop_reason: Some("rate_limited"),
                ..StopFence::default()
            },
            true,
        )
        .await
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
        #[cfg(any(test, debug_assertions))]
        WorkerKind::Stdio => true,
    }
}

struct ReapCandidate {
    id: String,
    lease: Lease,
    identity: Option<RunnerIdentity>,
    container: Option<String>,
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
    let record = worker_registry::load_strict(lease.session_id())
        .ok()
        .flatten();
    capture_adapter_route_from_record(lease, client, Some(identity), record.as_ref());
}

pub(super) fn capture_adapter_route_from_record(
    lease: &Lease,
    client: &Arc<AcpClient>,
    identity: Option<RunnerIdentity>,
    record: Option<&worker_registry::WorkerRecord>,
) {
    if lease.adapter_route().is_some() {
        return;
    }
    let Some(identity) = identity.filter(|identity| identity.birth_fingerprint.is_some()) else {
        return;
    };
    let Some(record) = record.filter(|record| identity.owns_record(record)) else {
        return;
    };
    let Some(acp_id) = record.stored_acp_session_id.clone() else {
        return;
    };
    lease.record_adapter_route(crate::acp::runner_lifecycle::AdapterRetirementRoute {
        client: client.clone(),
        identity,
        acp_id,
        adapter: record.agent_key.clone(),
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
    tear_down_runner_from(control, session_id, identity, false, None).await
}

/// `killed_before` skips straight to SIGKILL for a process that already ignored a full escalation.
async fn tear_down_runner_from(
    control: &dyn ProcessControl,
    session_id: &str,
    identity: Option<RunnerIdentity>,
    killed_before: bool,
    lease: Option<&Lease>,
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
        let exact = lease.and_then(|lease| {
            lease
                .stop_term_timing(identity)
                .map(|timing| (lease, timing))
        });
        let remaining = match exact {
            Some((_, (grace, Some(sent_at)))) => grace.saturating_sub(sent_at.elapsed()),
            exact => {
                // Sent even to a dead leader: its group's descendants still need the signal.
                let sent = control.terminate_group(identity);
                exact.map_or(TEARDOWN_TERM_GRACE, |(lease, (grace, _))| {
                    if sent {
                        lease.note_stop_term_sent(identity);
                    }
                    grace
                })
            }
        };
        wait_for_exit(control, identity, remaining).await;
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
    let start = tokio::time::Instant::now();
    while control.is_alive(identity) {
        let remaining = grace.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(TEARDOWN_POLL.min(remaining)).await;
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
    pub(super) seqs: &'a Arc<super::SeqMap>,
}

/// Scope retirement precedes Proven; a failed stop preserves cleanup debt and authority.
pub(super) async fn settle_sweeping_if_owed<S: BroadcastSink>(
    control: &Arc<dyn ProcessControl>,
    lifecycle: &Arc<std::sync::Mutex<LifecycleTable>>,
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
    let driver = lease.retirement().gate.lock().await;
    if !lock_recover(lifecycle).is_live(lease) {
        return;
    }
    lease.owe_stop_completion(None);
    if !retire_registered_clients_locked(lifecycle, lease).await {
        settle_lease(
            lifecycle,
            notify,
            lease,
            Settlement::Unproven(lease.retirement_runners().next()),
        );
        return;
    }
    let _driver = if matches!(publisher, CompletionPublisher::JoinDrain) {
        // An EOF drain can be finishing retirement through the same gate.
        drop(driver);
        quiesce_retained_drain(lease).await;
        lease.retirement().gate.lock().await
    } else {
        driver
    };
    // The retirement driver retains this lease; global admission guards never wait on its writer.
    let workers_gate = workers.lock().await;
    if !lock_recover(lifecycle).is_live(lease) {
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
    drop(workers_gate);
    if !finish_stop_completion(sink, seqs, lease) {
        settle_lease(
            lifecycle,
            notify,
            lease,
            Settlement::Unproven(lease.spawned_runner()),
        );
        return;
    }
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
    if matches!(&settlement, Settlement::Proven) {
        if let Some(projection) = lease.retirement().establishment_projection() {
            projection.seal_retirement();
        }
    }
    if lease
        .retirement()
        .establishment_projection()
        .is_some_and(|projection| projection.retirement_checkpoint_pending())
    {
        if !table.retirement_ack_required(lease) {
            lease.retirement().delegate_binding_checkpoint(true);
        }
        table.require_retirement_ack(lease);
    }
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

/// Claim under `workers`. Admission remains fenced by the debt until publication completes.
pub(super) fn claim_orphan_stop(
    orphans: &OrphanStops,
    session_id: &str,
    may_publish: bool,
) -> Result<Option<Event>, ()> {
    match lock_recover(orphans).get_mut(session_id) {
        None => Ok(None),
        Some(owed) if may_publish && !owed.in_flight => {
            owed.in_flight = true;
            Ok(Some(Event::Stopped {
                reason: owed.reason.into(),
                initiator: owed.initiator.clone(),
            }))
        }
        Some(_) => Err(()),
    }
}

pub(super) fn publish_orphan_stop<S: BroadcastSink + ?Sized>(
    orphans: &OrphanStops,
    sink: &S,
    seqs: &Arc<super::SeqMap>,
    session_id: &str,
    event: Event,
) -> bool {
    let settled = super::publish_next_persisted(
        sink,
        seqs,
        session_id,
        crate::acp::event_sender::AcpEventData::from_host(event),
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
    use super::super::{AcpWorkerState, ResumeKind};
    use super::*;
    use crate::acp::acp_client::{AcpError, SpawnConfig};
    use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
    use crate::acp::runner_lifecycle::WorkerPhase;
    use crate::acp::state::{AcpSessionId, BackgroundTaskStatus};
    use std::sync::Arc;

    struct CompletionAppendFailure {
        inner: Arc<super::super::ChannelSink>,
        fail_stopped: bool,
        failed: std::sync::atomic::AtomicBool,
    }

    impl BroadcastSink for CompletionAppendFailure {
        fn publish(&self, id: &str, seq: u64, data: &crate::acp::event_sender::AcpEventData) {
            self.inner.publish(id, seq, data);
        }

        fn publish_persisted(
            &self,
            id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
        ) -> bool {
            let rejects = if self.fail_stopped {
                matches!(data.event.as_ref(), Event::Stopped { .. })
            } else {
                matches!(data.event.as_ref(), Event::BackgroundAgentCompleted { .. })
            };
            if rejects && !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return false;
            }
            self.inner.publish_persisted(id, seq, data)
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
            sup.publish_next(id, crate::acp::state::test_support::prompt("original turn"));
            sup.publish_next(
                id,
                Event::CancelRequested {
                    escalates_at: crate::time::Timestamp::now(),
                },
            );
            sup.publish_next(
                id,
                Event::BackgroundTaskStarted {
                    task_id: "original-task".into(),
                    tool_call_id: None,
                    description: Some("work".into()),
                    workflow: None,
                    started_at: None,
                },
            );
            sup.publish_next(
                id,
                Event::BackgroundAgentLaunched {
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
            let prefix = store.replay_from(id, 0).expect("durable replay");
            assert_eq!(prefix.iter().filter(|stored|
                    matches!(stored.event.as_ref(), Event::BackgroundTaskFinished { task_id, .. } if task_id == "original-task")).count(), 1);
            assert_eq!(prefix.iter().filter(|stored|
                    matches!(stored.event.as_ref(), Event::BackgroundAgentCompleted { agent_id, .. } if agent_id == "original-agent")).count(),
                    usize::from(fail_stopped));
            assert_eq!(
                prefix
                    .iter()
                    .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                    .count(),
                0
            );
            let pending = replay_control_state(&store, id);
            assert_eq!(
                pending
                    .background_agents
                    .iter()
                    .find(|agent| agent.agent_id == "original-agent")
                    .unwrap()
                    .status,
                if fail_stopped {
                    BackgroundAgentStatus::Detached
                } else {
                    BackgroundAgentStatus::Running
                }
            );
            // A host intent is not a Native admission. This SQL-only fixture
            // checks the unfinished journal suffix, not fabricated main ownership.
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
            assert_original_work_terminal(&replay_control_state(&store, id));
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
        for stored in store.replay_from(id, 0).expect("durable replay") {
            state
                .apply_scoped_event(stored.seq, stored.event.as_ref(), &stored.metadata)
                .unwrap();
        }
        state
    }

    fn assert_original_work_terminal(state: &crate::acp::state::AcpState) {
        assert_eq!(
            state
                .background_tasks
                .iter()
                .map(|task| (task.task_id.as_str(), task.status))
                .collect::<Vec<_>>(),
            [("original-task", BackgroundTaskStatus::Stopped)]
        );
        assert_eq!(
            state
                .background_agents
                .iter()
                .map(|agent| (agent.agent_id.as_str(), agent.status))
                .collect::<Vec<_>>(),
            [("original-agent", BackgroundAgentStatus::Detached)]
        );
    }

    fn assert_stop_terminals(
        store: &crate::acp::event_store::EventStore,
        id: &str,
        task: &str,
        agent: &str,
        reason: &str,
    ) -> [u64; 3] {
        let mut terminals = [None; 3];
        for stored in store.replay_from(id, 0).expect("durable replay") {
            let index = match stored.event.as_ref() {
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
                    terminals[index].replace(stored.seq).is_none(),
                    "duplicate terminal event"
                );
            }
        }
        let terminals = terminals.map(|seq| seq.expect("owed terminal event persisted"));
        assert!(terminals[0] < terminals[2] && terminals[1] < terminals[2]);
        terminals
    }

    fn exact_stop_record(id: &str, pid: u32, socket: std::path::PathBuf) -> RunnerIdentity {
        let mut record = worker_record(id, pid, socket).with_generation(1);
        record.source_profile = Some("default".into());
        record.runner_identity = Some(attested_test_birth(pid, 1));
        worker_registry::save(&record).unwrap();
        RunnerIdentity::from_record(&record)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_retires_captured_identity_after_lease_release() {
        let (_home, temp) = isolate_home();
        let id = "released-lease";
        let pid = 8904;
        let control = Arc::new(FakeProcessControl::default());
        control.alive(pid);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let socket = temp.path().join("old.sock");
        let runner = exact_stop_record(id, pid, socket.clone());
        sup.test_install_runner(id, runner_config(socket), Some(runner))
            .await;
        let target = sup
            .capture_worker_retirement(id, "default", runner, Duration::ZERO)
            .unwrap();
        sup.test_remove_worker(id).await;
        assert!(control.is_alive(runner));

        sup.shutdown_captured_and_wait(id, &target, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(control.signals(), [(pid, "TERM")]);
        assert!(worker_registry::load_strict(id).unwrap().is_none());
        assert!(
            futures_util::poll!(Box::pin(target.wait_for_exact_settlement())).is_ready(),
            "the adopted runner proved the captured retirement"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_rejects_record_rebound_to_another_profile() {
        let (_home, temp) = isolate_home();
        let id = "rebound-profile";
        let pid = 8906;
        let control = Arc::new(FakeProcessControl::default());
        control.alive(pid);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let runner = exact_stop_record(id, pid, temp.path().join("old.sock"));
        let target = sup
            .capture_worker_retirement(id, "default", runner, Duration::ZERO)
            .unwrap();
        let mut record = worker_registry::load_strict(id).unwrap().unwrap();
        record.source_profile = Some("replacement".into());
        worker_registry::save(&record).unwrap();

        assert!(matches!(
            sup.shutdown_captured_and_wait(id, &target, Duration::ZERO)
                .await,
            Err(SupervisorError::Superseded(_))
        ));
        assert!(control.signals().is_empty());
        assert_eq!(
            worker_registry::load_strict(id)
                .unwrap()
                .unwrap()
                .source_profile
                .as_deref(),
            Some("replacement")
        );
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn acp_stop_worker_reaper_keeps_term_timing_without_blocking_maintenance() {
        let (_home, temp) = isolate_home();
        for failed in [false, true] {
            let id = "driver-lost";
            let pid = 8905;
            let control = Arc::new(FakeProcessControl::default());
            control.immortal(pid);
            if failed {
                control.fail_next_term(pid);
            }
            let sup =
                Arc::new(Supervisor::new(VecSink::new()).with_process_control(control.clone()));
            let runner = exact_stop_record(id, pid, temp.path().join("old.sock"));
            let target = sup
                .capture_worker_retirement(id, "default", runner, Duration::from_secs(20))
                .unwrap();
            let mut stop = Box::pin(sup.shutdown_captured_and_wait(id, &target, Duration::ZERO));
            assert!(futures_util::poll!(&mut stop).is_pending());
            control.terminated().await;
            drop(stop);

            let work = crate::runtime_work::RuntimeWork::default();
            work.shutdown.cancel();
            lock_recover(&sup.lifecycle).age_stopping(id, TEARDOWN_ORPHAN_GRACE);
            tokio::time::advance(Duration::from_secs(16)).await;
            let tick = tokio::time::Instant::now();
            sup.retry_pending_teardowns_in(&work).await;
            lock_recover(&sup.lifecycle).age_stopping(id, TEARDOWN_ORPHAN_GRACE);
            sup.retry_pending_teardowns_in(&work).await;
            assert_eq!(tokio::time::Instant::now(), tick);

            let mut expected = vec![(pid, "TERM")];
            if failed {
                control.terminated().await;
                expected.push((pid, "TERM"));
            }
            let deadline = *control.signal_times().last().unwrap() + Duration::from_secs(20);
            work.drain().await;
            expected.push((pid, "KILL"));
            assert_eq!(control.signals(), expected);
            let kill = *control.signal_times().last().unwrap();
            assert!(kill >= deadline, "KILL preceded the TERM deadline");
            assert!(
                kill <= deadline + Duration::from_secs(1),
                "KILL restarted the grace"
            );
            assert!(futures_util::poll!(Box::pin(target.wait_for_exact_settlement())).is_pending());
            control.exit(pid);
            sup.retry_pending_teardowns_in(&work).await;
            work.drain().await;
            assert!(futures_util::poll!(Box::pin(target.wait_for_exact_settlement())).is_ready());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_preserves_term_grace_with_reaper() {
        let (_home, temp) = isolate_home();
        for (index, secs) in [0, 5, 20].into_iter().enumerate() {
            let id = format!("grace-{index}");
            let pid = 8900 + index as u32;
            let control = Arc::new(FakeProcessControl::default());
            control.immortal(pid);
            let runner = exact_stop_record(&id, pid, temp.path().join(&id));
            let sup =
                Arc::new(Supervisor::new(VecSink::new()).with_process_control(control.clone()));
            let target = sup
                .capture_worker_retirement(&id, "default", runner, Duration::from_secs(secs))
                .unwrap();
            let stop = tokio::spawn({
                let (sup, id) = (sup.clone(), id.clone());
                async move {
                    sup.shutdown_captured_and_wait(&id, &target, Duration::ZERO)
                        .await
                }
            });
            control.terminated().await;
            if secs == 0 {
                assert_eq!(control.signals(), [(pid, "TERM"), (pid, "KILL")]);
            } else {
                tokio::time::pause();
                lock_recover(&sup.lifecycle).age_stopping(&id, TEARDOWN_ORPHAN_GRACE);
                sup.retry_pending_teardowns().await;
                tokio::time::advance(Duration::from_secs(secs - 1)).await;
                assert_eq!(control.signals(), [(pid, "TERM")]);
                tokio::time::advance(Duration::from_secs(2)).await;
                tokio::time::resume();
            }
            assert!(stop.await.unwrap().is_err());
            assert_eq!(control.signals(), [(pid, "TERM"), (pid, "KILL")]);
            control.exit(pid);
            sup.retry_pending_teardowns().await;
        }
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
        p.sup
            .publish_next(id, crate::acp::state::test_support::prompt("original turn"));
        p.sup.publish_next(
            id,
            Event::CancelRequested {
                escalates_at: crate::time::Timestamp::now(),
            },
        );
        p.sup.publish_next(
            id,
            Event::BackgroundAgentLaunched {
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
        let original_task =
            crate::acp::event_sender::AcpEventData::from_history(Event::BackgroundTaskStarted {
                task_id: "original-task".into(),
                tool_call_id: None,
                description: Some("work".into()),
                workflow: None,
                started_at: None,
            });
        // Only the join is parked, not publication.
        super::super::with_publication_seq(&p.sup.next_seqs, id, |seq| {
            p.sup.sink.inner.publish(id, seq, &original_task);
        });
        assert_eq!(
            p.store.unresolved_background_task_ids(id),
            ["original-task"]
        );
        let sink = Arc::clone(&p.sup.sink);
        let drain = tokio::spawn(async move {
            // Non-cooperative work keeps abort+join pending, so cancelling the
            // shutdown must retain this exact JoinHandle for the retry.
            assert!(sink.park(original_task.event.as_ref()));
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
        assert_eq!(
            before
                .background_tasks
                .iter()
                .map(|task| task.task_id.as_str())
                .collect::<Vec<_>>(),
            ["original-task"]
        );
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
        assert_eq!(
            p.store.unresolved_background_task_ids(id),
            ["original-task"]
        );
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
        assert_original_work_terminal(&replay_control_state(&p.store, id));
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
            crate::acp::state::test_support::prompt("replacement turn"),
        );
        super::super::with_publication_seq(&p.sup.next_seqs, id, |seq| {
            p.sup.sink.inner.publish(
                id,
                seq,
                &crate::acp::event_sender::AcpEventData::from_history(
                    Event::BackgroundTaskStarted {
                        task_id: "replacement-task".into(),
                        tool_call_id: None,
                        description: Some("new work".into()),
                        workflow: None,
                        started_at: None,
                    },
                ),
            );
        });
        let record_path = worker_registry::record_path(id).unwrap();
        let replacement_record = std::fs::read(&record_path).unwrap();
        p.sup
            .settle_sweeping_if_owed(&lease, Settlement::Proven)
            .await;
        p.sup.retry_pending_teardowns().await;
        let current = replay_control_state(&p.store, id);
        assert_eq!(
            current
                .background_tasks
                .iter()
                .map(|task| (task.task_id.as_str(), task.status))
                .collect::<Vec<_>>(),
            [
                ("original-task", BackgroundTaskStatus::Stopped),
                ("replacement-task", BackgroundTaskStatus::Running),
            ]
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
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let sup = Supervisor::new(sink);
        sup.hydrate_seqs(store.all_session_seqs().unwrap());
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

        let replayed = store
            .replay_from("s-real-teardown", 0)
            .expect("durable replay");
        assert_eq!(replayed.len(), 3, "launch, detach completion, stopped");
        assert_eq!(replayed[1].seq, 2);
        assert!(matches!(replayed[1].event.as_ref(),
                Event::BackgroundAgentCompleted { agent_id, status: BackgroundAgentStatus::Detached, .. }
                    if agent_id == "bg-real"));
        assert_eq!(replayed[2].seq, 3);
        assert!(matches!(replayed[2].event.as_ref(), Event::Stopped { .. }));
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
                &crate::acp::event_sender::EventMetadata::history(),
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
                &crate::acp::event_sender::EventMetadata::history(),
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
                        provenance: None,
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
                &crate::acp::event_sender::EventMetadata::history(),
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
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let (dead_pid, birth) = {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .spawn()
                .expect("spawn helper");
            let id = child.id();
            let birth = crate::process::process_birth_identity(id)
                .unwrap()
                .expect("capture the original helper before reaping it");
            let _ = child.wait();
            (id, birth)
        };
        let mut record = worker_record(
            session,
            dead_pid,
            worker_registry::socket_path_for(session).unwrap(),
        )
        .with_generation(1);
        record.runner_identity = Some(birth);
        record.scope = worker_registry::ScopeOwnership::Unscoped;
        worker_registry::save(&record).unwrap();
        let sup = Supervisor::new(sink);
        sup.hydrate_seqs(store.all_session_seqs().unwrap());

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
        for stored in store.replay_from(session, 0).unwrap() {
            state
                .apply_scoped_event(stored.seq, stored.event.as_ref(), &stored.metadata)
                .unwrap();
        }
        assert_eq!(
            state.background_agents[0].status,
            BackgroundAgentStatus::Detached,
            "the child's cancel must not overwrite its agent's detach"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unreadable_stop_intent_fences_admission_without_signalling_owned_runner() {
        let (_home, _tmp) = isolate_home();
        let id = "corrupt-stop-no-authority";
        let identity = attested_test_identity(8871, 17);
        let control = Arc::new(FakeProcessControl::default());
        control.alive(identity.pid);
        save_attested_test_record(id, identity.pid, identity.generation);
        let record_path = worker_registry::record_path(id).unwrap();
        let record = std::fs::read(&record_path).unwrap();
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let lease = sup
            .test_install_runner(
                id,
                runner_config(worker_registry::socket_path_for(id).unwrap()),
                Some(identity),
            )
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        let intent_path = worker_registry::workers_dir()
            .unwrap()
            .join(format!("{id}.stop"));
        let corrupt = b"{\"pid\":";
        std::fs::write(&intent_path, corrupt).unwrap();
        assert!(worker_registry::stop_intent(id).is_err());
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Running);

        sup.reap_user_stopped().await;

        assert!(
            control.signals().is_empty(),
            "an unreadable admission fence is not an owned stop request"
        );
        assert!(control.is_alive(identity));
        assert!(control.releases().is_empty());
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Running);
        assert_eq!(sup.current_lease(id), Some(lease));
        assert_eq!(std::fs::read(&record_path).unwrap(), record);
        assert_eq!(std::fs::read(&intent_path).unwrap(), corrupt);
        assert!(
            sup.begin_resume(
                id,
                ResumeKind::Spawn,
                worker_registry::ResumeAuthority::Automatic,
            )
            .await
            .is_err(),
            "corruption must still fence automatic admission"
        );
        assert!(control.signals().is_empty());
        assert_eq!(std::fs::read(intent_path).unwrap(), corrupt);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn accepted_idle_retirement_preserves_an_already_published_restart_marker() {
        let (_home, _tmp) = isolate_home();
        let id = "idle-preserves-restart";
        let identity = attested_test_identity(8872, 18);
        let control = Arc::new(FakeProcessControl::default());
        control.alive(identity.pid);
        save_attested_test_record(id, identity.pid, identity.generation);
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone()).with_process_control(control.clone());
        let lease = sup
            .test_install_runner(
                id,
                runner_config(worker_registry::socket_path_for(id).unwrap()),
                Some(identity),
            )
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        let mut row = crate::session::Instance::new(id, "/tmp/idle-preserves-restart");
        row.id = id.to_owned();
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        let stamp = crate::time::Timestamp::now();
        row.idle_dormant_since = Some(stamp);
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                *rows = vec![row.clone()];
                Ok(())
            })
            .unwrap();
        sup.test_bind_native_scope(&lease, &row);
        worker_registry::mark_restart_pending(id, identity.generation).unwrap();
        assert_eq!(
            worker_registry::peek_restart_marker(id),
            Some(identity.generation)
        );

        let (_, activity_seq) = sup.idle_observation(id).unwrap();
        let retirement = sup
            .shutdown_idle(id, (&lease, lease.admissions()), activity_seq, stamp)
            .await
            .unwrap();
        sup.settle_idle_retirement(retirement).await;

        assert!(
            !control.is_alive(identity),
            "the owned idle stop actually settled"
        );
        assert_eq!(control.signals(), [(identity.pid, "TERM")]);
        assert_eq!(stopped_reasons(&sink, id), ["idle_auto_stop"]);
        assert_eq!(
            worker_registry::peek_restart_marker(id),
            Some(identity.generation),
            "idle retirement must not cancel an accepted restart request"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stale_stop_claim_cannot_retire_a_new_token_or_replacement_owner() {
        for replace_owner in [false, true] {
            let (_home, tmp) = isolate_home();
            let id = "stop-claim-replaced";
            let original = attested_test_identity(8873, 18);
            let control = Arc::new(FakeProcessControl::default());
            control.alive(original.pid);
            save_attested_test_record(id, original.pid, original.generation);
            let original_record = worker_registry::load_strict(id).unwrap().unwrap();
            let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
            let lease = sup
                .test_install_runner(
                    id,
                    runner_config(tmp.path().join("old.sock")),
                    Some(original),
                )
                .await;
            let observed = worker_registry::request_stop(&original_record).unwrap();
            let claimed = {
                let registry = worker_registry::try_registry_lock(id).unwrap().unwrap();
                registry.claim_stop(&observed).unwrap().unwrap()
            };
            let target = sup.capture_retirement(id).unwrap();
            let mut replacement = claimed.clone();
            if replace_owner {
                replacement.pid = 8874;
                replacement.generation = 19;
                replacement.runner_identity = Some(attested_test_birth(8874, 19));
                control.alive(replacement.pid);
                // Inject an adversarial successor snapshot, not an authorized
                // ordinary publication through the original Stop fence.
                worker_registry::with_registry_lock(id, || {
                    crate::session::atomic_write(
                        &worker_registry::record_path(id)?,
                        &serde_json::to_vec_pretty(&replacement)?,
                    )
                })
                .unwrap();
            }
            let latest = worker_registry::request_stop(&replacement).unwrap();
            assert_ne!(observed, latest);
            worker_registry::mark_restart_pending(id, replacement.generation).unwrap();
            let bytes = std::fs::read(worker_registry::record_path(id).unwrap()).unwrap();
            sup.shutdown_retained_stop_and_wait(
                id,
                &target,
                Some((&observed, &claimed)),
                Duration::from_secs(1),
            )
            .await
            .expect_err("the captured Stop cannot consume the changed token or owner");
            assert!(control.signals().is_empty());
            assert!(control.releases().is_empty());
            assert_eq!(sup.running_lease(id), Some(lease));
            assert_eq!(worker_registry::stop_intent(id).unwrap(), Some(latest));
            assert_eq!(
                std::fs::read(worker_registry::record_path(id).unwrap()).unwrap(),
                bytes
            );
            assert_eq!(
                worker_registry::peek_restart_marker(id),
                Some(replacement.generation)
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_published_after_accepted_clear_survives_retirement_and_retry() {
        let (_home, tmp) = isolate_home();
        let id = "marker-linearization";
        let identity = attested_test_identity(8875, 18);
        let unit = "aoe-session-marker_2dlinearization-18-old.scope";
        let control = Arc::new(FakeProcessControl::default());
        control.alive(identity.pid);
        control.fail_scope(unit);
        save_attested_test_record(id, identity.pid, identity.generation);
        let mut record = worker_registry::load_strict(id).unwrap().unwrap();
        record.scope = worker_registry::ScopeOwnership::Owned { unit: unit.into() };
        worker_registry::save(&record).unwrap();
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let lease = sup
            .test_install_runner(
                id,
                runner_config(tmp.path().join("marker.sock")),
                Some(identity),
            )
            .await;
        lease.record_scope(record.scope.clone());
        worker_registry::mark_restart_pending(id, identity.generation).unwrap();
        control.probe_forget(move |retired| {
            assert_eq!(retired, identity);
            assert_eq!(
                worker_registry::peek_restart_marker(id),
                None,
                "the earlier request was cancelled only by the accepted decision"
            );
            worker_registry::mark_restart_pending(id, identity.generation).unwrap();
        });
        sup.shutdown(id).await.unwrap();
        assert_eq!(
            worker_registry::peek_restart_marker(id),
            Some(identity.generation)
        );
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Stopping);
        control.exit_scope(unit);
        sup.retry_pending_teardowns().await;
        assert_eq!(sup.worker_state(id).await, AcpWorkerState::Absent);
        assert_eq!(
            worker_registry::peek_restart_marker(id),
            Some(identity.generation)
        );
        assert!(worker_registry::take_restart_marker(
            id,
            identity.generation
        ));
        assert!(!worker_registry::take_restart_marker(
            id,
            identity.generation
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stop_refusals_and_incomplete_construction_never_clear_restart_requests() {
        for phase in [
            "cancel_requested",
            "already_stopping",
            "unattested",
            "superseded",
        ] {
            let (_home, tmp) = isolate_home();
            let id = "marker-refused";
            let identity = attested_test_identity(8876, 18);
            save_attested_test_record(id, identity.pid, identity.generation);
            let control = Arc::new(FakeProcessControl::default());
            let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
            let mut captured = None;
            match phase {
                "cancel_requested" => {
                    sup.test_hold_starting(id);
                }
                "already_stopping" => {
                    sup.test_hold_stopping(id).unwrap();
                }
                "unattested" => {
                    save_record(id, identity.pid, identity.generation);
                    sup.test_install_runner(
                        id,
                        runner_config(tmp.path().join("legacy.sock")),
                        Some(RunnerIdentity::unattested(
                            identity.pid,
                            identity.generation,
                        )),
                    )
                    .await;
                }
                "superseded" => {
                    sup.test_install_runner(
                        id,
                        runner_config(tmp.path().join("original.sock")),
                        Some(identity),
                    )
                    .await;
                    captured = Some(sup.capture_retirement(id).unwrap());
                    sup.test_respawn_worker(id).await;
                }
                _ => unreachable!(),
            }
            worker_registry::mark_restart_pending(id, identity.generation).unwrap();
            if let Some(target) = captured {
                let current = lock_recover(&sup.lifecycle).current_lease(id);
                let bytes = std::fs::read(worker_registry::record_path(id).unwrap()).unwrap();
                sup.shutdown_captured_and_wait(id, &target, Duration::from_secs(1))
                    .await
                    .expect_err("the captured producer no longer owns this lifecycle");
                assert_eq!(lock_recover(&sup.lifecycle).current_lease(id), current);
                assert_eq!(
                    std::fs::read(worker_registry::record_path(id).unwrap()).unwrap(),
                    bytes
                );
                assert!(control.signals().is_empty());
                assert!(control.releases().is_empty());
            } else {
                let _ = sup.shutdown(id).await;
            }
            assert_eq!(
                worker_registry::peek_restart_marker(id),
                Some(identity.generation),
                "{phase}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reaper_honors_only_a_restart_marker_for_the_stopped_generation() {
        let _home = isolate_home();
        // (session, runner identity generation, marker generation, want reason)
        let cases = [
            ("s-reap", 0, None, "user_stopped"),
            ("s-restart", 7, Some(7), "restart_pending"),
            ("s-stale", 7, Some(6), "user_stopped"),
        ];
        for (id, generation, marker, reason) in cases {
            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            let socket = worker_registry::socket_path_for(id).unwrap();
            let identity = attested_test_identity(999_999_999, generation);
            request_attested_test_stop(id, identity);
            sup.test_install_runner(id, runner_config(socket), Some(identity))
                .await;
            if let Some(marker) = marker {
                worker_registry::mark_restart_pending(id, marker).unwrap();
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
                marker.filter(|marker| *marker != generation),
                "{id}: only this original owner's matching request is consumed"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reaper_cannot_consume_a_replacement_owners_restart_after_retiring_its_original() {
        for generation in [18, 19] {
            let (_home, tmp) = isolate_home();
            let id = "reaper-late-owner";
            let original = attested_test_identity(8878, 18);
            let replacement = attested_test_identity(8879, generation);
            let control = Arc::new(FakeProcessControl::default());
            control.alive(original.pid).alive(replacement.pid);
            request_attested_test_stop(id, original);
            let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
            sup.test_install_runner(
                id,
                runner_config(tmp.path().join("original.sock")),
                Some(original),
            )
            .await;
            control.probe_forget(move |retired| {
                assert_eq!(retired, original);
                let mut record = worker_record(
                    id,
                    replacement.pid,
                    worker_registry::socket_path_for(id).unwrap(),
                )
                .with_generation(replacement.generation);
                record.runner_identity =
                    Some(attested_test_birth(replacement.pid, replacement.generation));
                record.scope = worker_registry::ScopeOwnership::Unscoped;
                worker_registry::with_registry_lock(id, || {
                    crate::session::atomic_write(
                        &worker_registry::record_path(id)?,
                        &serde_json::to_vec_pretty(&record)?,
                    )
                })
                .unwrap();
                worker_registry::mark_restart_pending(id, replacement.generation).unwrap();
            });
            assert!(sup.reap_user_stopped().await.is_empty());
            assert_eq!(control.signals(), [(original.pid, "TERM")]);
            assert!(control.is_alive(replacement));
            assert_eq!(
                worker_registry::peek_restart_marker(id),
                Some(replacement.generation)
            );
            assert_eq!(
                RunnerIdentity::from_record(&worker_registry::load_strict(id).unwrap().unwrap()),
                replacement
            );
        }
    }

    /// A claimed stop owns the final background-work sweep even when the
    /// original drain has not detached yet.
    #[tokio::test]
    #[serial_test::serial]
    async fn reaping_a_requested_worker_finishes_its_open_background_work() {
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
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let sup = Supervisor::new(sink);
        sup.hydrate_seqs(store.all_session_seqs().unwrap());
        let socket = worker_registry::socket_path_for(id).unwrap();
        let identity = attested_test_identity(999_999_999, 0);
        request_attested_test_stop(id, identity);
        sup.test_install_runner(id, runner_config(socket), Some(identity))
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
        fn publish(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
        ) {
            let parked = self.park(data.event.as_ref());
            self.inner.publish(session_id, seq, data);
            if parked {
                let _ = self.done.send(());
            }
        }
        fn publish_persisted(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
        ) -> bool {
            let parked = self.park(data.event.as_ref());
            let persisted = self.inner.publish_persisted(session_id, seq, data);
            if parked {
                let _ = self.done.send(());
            }
            persisted
        }
        fn publish_replay_from_worker(
            &self,
            session_id: &str,
            seq: u64,
            data: &crate::acp::event_sender::AcpEventData,
            generation: u64,
            native_subject: Option<crate::acp::state::NativeEventSubject>,
            replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
        ) -> (u64, bool) {
            let parked = self.park(data.event.as_ref());
            let persisted = self.inner.publish_replay_from_worker(
                session_id,
                seq,
                data,
                generation,
                native_subject,
                replay,
            );
            if parked {
                let _ = self.done.send(());
            }
            persisted
        }
        fn establishment_store(&self) -> Option<Arc<crate::acp::event_store::EventStore>> {
            self.inner.establishment_store()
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn idle_observation_declines_a_gated_activity_publication_without_retiring_its_lease() {
        let (_home, _tmp) = isolate_home();
        let mut p = parked(|event| matches!(event, Event::BackgroundTaskStarted { .. }));
        let id = "idle-busy-activity";
        let identity = attested_test_identity(8873, 18);
        let control = Arc::new(FakeProcessControl::default());
        control.alive(identity.pid);
        Arc::get_mut(&mut p.sup)
            .expect("the parked fixture has one supervisor owner")
            .process_control = control.clone();
        save_attested_test_record(id, identity.pid, identity.generation);
        let lease = p
            .sup
            .test_install_runner(
                id,
                runner_config(worker_registry::socket_path_for(id).unwrap()),
                Some(identity),
            )
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        let mut row = crate::session::Instance::new(id, "/tmp/idle-busy-activity");
        row.id = id.to_owned();
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.status = crate::session::Status::Idle;
        let stamp = crate::time::Timestamp::now();
        row.idle_dormant_since = Some(stamp);
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                *rows = vec![row.clone()];
                Ok(())
            })
            .unwrap();
        p.sup.test_bind_native_scope(&lease, &row);
        worker_registry::mark_restart_pending(id, identity.generation).unwrap();
        let (observed, activity) = p.sup.idle_observation(id).unwrap();
        let admissions = lease.admissions();
        let producer = {
            let sup = Arc::clone(&p.sup);
            std::thread::spawn(move || {
                super::super::with_publication_seq(&sup.next_seqs, id, |seq| {
                    sup.sink.publish_persisted(
                        id,
                        seq,
                        &crate::acp::event_sender::AcpEventData::from_history(
                            Event::BackgroundTaskStarted {
                                task_id: "actual-gated-activity".into(),
                                tool_call_id: None,
                                description: Some("activity".into()),
                                workflow: None,
                                started_at: None,
                            },
                        ),
                    )
                })
            })
        };
        p.entered().await;
        let lifecycle_available = p.sup.lifecycle.try_lock().is_ok();
        let while_publishing = p.sup.idle_observation(id);
        let refused = p
            .sup
            .shutdown_idle(id, (&observed, admissions), activity, stamp)
            .await;
        p.release_and_wait().await;
        assert!(
            producer.join().unwrap(),
            "the gated event was actually persisted"
        );
        assert!(
            lifecycle_available,
            "this producer holds only its activity cell"
        );
        assert!(
            while_publishing.is_none(),
            "busy activity must not look idle"
        );
        assert!(matches!(refused, Err(SupervisorError::RegistryBusy)));
        assert_eq!(p.sup.current_lease(id).as_ref(), Some(&lease));
        assert_eq!(
            lock_recover(&p.sup.lifecycle).phase(id),
            crate::acp::runner_lifecycle::WorkerPhase::Running
        );
        assert_eq!(
            worker_registry::peek_restart_marker(id),
            Some(identity.generation)
        );
        let (fresh, published) = p.sup.idle_observation(id).unwrap();
        assert_eq!(fresh, lease);
        assert_eq!(published, activity + 1);
        assert_eq!(
            p.store
                .replay_from(id, 0)
                .expect("durable replay")
                .last()
                .unwrap()
                .seq,
            published
        );
        assert!(matches!(
            p.sup
                .shutdown_idle(id, (&observed, admissions), activity, stamp)
                .await,
            Err(SupervisorError::Superseded(_))
        ));
        assert_eq!(p.sup.current_lease(id).as_ref(), Some(&lease));
        assert_eq!(
            worker_registry::peek_restart_marker(id),
            Some(identity.generation)
        );
        assert!(
            control.signals().is_empty(),
            "neither refused stop may signal the runner"
        );
    }

    /// Publication holds its owner through persistence, before the reaper's final sweep.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_start_in_flight_in_the_drain_cannot_outlive_the_reap_sweep() {
        let _home = isolate_home();
        let mut p = parked(|event| matches!(event, Event::BackgroundTaskStarted { .. }));
        let id = "s-reap-inflight-start";
        let identity = attested_test_identity(999_999_999, 0);
        request_attested_test_stop(id, identity);
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = p
            .sup
            .test_install_handle(id, client, WorkerKind::Attached, Some(identity))
            .await;
        let (inbound_tx, inbound_rx) =
            tokio::sync::mpsc::channel::<crate::acp::event_sender::SdkEvent>(16);
        let drain = p
            .sup
            .start_drain_task(id.into(), lease.clone(), inbound_rx, None);
        {
            let mut workers = p.sup.workers.lock().await;
            let handle = workers.get_mut(id).expect("installed worker");
            handle.drain_task.abort();
            handle.drain_task = drain;
        }
        inbound_tx
            .send(crate::acp::event_sender::SdkEvent::Data(
                crate::acp::event_sender::AcpEventData::from_history(
                    Event::BackgroundTaskStarted {
                        task_id: "inflight".into(),
                        tool_call_id: None,
                        description: Some("sleep".into()),
                        workflow: None,
                        started_at: None,
                    },
                ),
            ))
            .await
            .unwrap();
        p.entered().await;
        assert!(
            p.sup
                .workers
                .try_lock()
                .expect("store IO releases the workers mutex")
                .contains_key(id),
            "the installed worker remains in actual publication custody"
        );
        assert_eq!(
            {
                let Ok(lifecycle) = p.sup.lifecycle.try_lock() else {
                    panic!("store IO releases the lifecycle mutex");
                };
                lifecycle.current_lease(id)
            }
            .as_ref(),
            Some(&lease),
            "publication retains the same lifecycle owner without retaining its global mutex"
        );
        let (observed, activity) = p
            .sup
            .idle_observation(id)
            .expect("the try-only observer need not retain another publication's mutex");
        assert_eq!(observed, lease);
        assert_eq!(
            Some(activity),
            super::super::try_activity_seq(&p.sup.next_seqs, id)
        );
        let reaping = Arc::clone(&p.sup);
        let reaper = reaping.reap_user_stopped();
        tokio::pin!(reaper);
        assert!(
            futures_util::poll!(reaper.as_mut()).is_pending(),
            "the real reaper cannot finish while its original publication is owed"
        );
        assert!(
            lock_recover(&p.sup.lifecycle)
                .admit(id, ResumeKind::Spawn)
                .is_err(),
            "a replacement remains fenced before the final publication sweep"
        );
        p.release_and_wait().await;
        tokio::time::timeout(Duration::from_secs(5), reaper)
            .await
            .unwrap();

        assert!(
            p.store.unresolved_background_task_ids(id).is_empty(),
            "the final sweep must finish the already-persisted start"
        );
        assert!(
            p.store
                .replay_from(id, 0)
                .expect("durable replay")
                .iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })),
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
                &crate::acp::event_sender::EventMetadata::history(),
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
        p.sup.hydrate_seqs(p.store.all_session_seqs().unwrap());
        let socket = worker_registry::socket_path_for(id).unwrap();
        let identity = attested_test_identity(999_999_999, 0);
        request_attested_test_stop(id, identity);
        p.sup
            .test_install_runner(id, runner_config(socket), Some(identity))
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
        p.sup.hydrate_seqs(p.store.all_session_seqs().unwrap());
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
        p.sup.hydrate_seqs(p.store.all_session_seqs().unwrap());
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
        p.sup.hydrate_seqs(p.store.all_session_seqs().unwrap());
        let (client, _client_tx) =
            crate::acp::acp_client::AcpClient::fake_for_test(AcpSessionId(id.into()));
        let lease = p
            .sup
            .test_install_handle(id, client, WorkerKind::Attached, None)
            .await;
        let (inbound_tx, inbound_rx) =
            tokio::sync::mpsc::channel::<crate::acp::event_sender::SdkEvent>(16);
        // No registry record, so the closed worker is dropped without a respawn.
        let drain = p.sup.start_drain_task(id.into(), lease, inbound_rx, None);
        drop(inbound_tx);
        let teardown = tokio::spawn(async move { drain.await.unwrap() });
        assert_replacement_fenced_through_sweep(&mut p, id, teardown).await;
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
        p.sup.hydrate_seqs(p.store.all_session_seqs().unwrap());
        let socket = worker_registry::socket_path_for(id).unwrap();
        let lease = p
            .sup
            .test_install_runner(id, runner_config(socket), Some(original))
            .await;
        lease.record_scope(worker_registry::ScopeOwnership::Unscoped);
        request_attested_test_stop(id, original);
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
            p.store.replay_from(id, 0).expect("durable replay").len(),
            1,
            "the parked finish has not extended the durable prefix"
        );
        let stopping_supervisor = Arc::clone(&p.sup);
        let shutdown = stopping_supervisor.shutdown_and_wait(id, Duration::from_secs(5));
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
        let completed = p.store.replay_from(id, 0).expect("durable replay");
        assert_eq!(completed.len(), 3);
        assert!(matches!(completed[1].event.as_ref(),
                Event::BackgroundTaskFinished { task_id, .. } if task_id == "open"));
        assert!(matches!(completed[2].event.as_ref(),
                Event::Stopped { reason, .. } if reason == "user_stopped"));
        assert_eq!(p.sup.worker_state(id).await, AcpWorkerState::Absent);
        p.sup.retry_pending_teardowns().await;
        assert_eq!(
            p.store.replay_from(id, 0).expect("durable replay").len(),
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
        worker_registry::mark_restart_pending("s-x", newest - 1).unwrap();
        assert!(!sup.take_late_restart_marker("s-x"));
        worker_registry::mark_restart_pending("s-x", newest).unwrap();
        assert!(sup.take_late_restart_marker("s-x"));
        assert!(
            !sup.take_late_restart_marker("s-x"),
            "a marker authorizes one respawn"
        );
        worker_registry::mark_restart_pending("s-x", 0).unwrap();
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
        worker_registry::mark_restart_pending("s-att", 5).unwrap();
        assert!(
            sup.take_late_restart_marker("s-att"),
            "a marker for the reattached runner's own generation is honored"
        );
        worker_registry::mark_restart_pending("s-legacy", 0).unwrap();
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
        let control = Arc::new(FakeProcessControl::default());
        let original = attested_test_identity(8871, 7);
        control.alive(original.pid);
        let sup = Supervisor::new(sink.clone()).with_process_control(control.clone());
        let socket = worker_registry::socket_path_for("s-reap2").unwrap();
        sup.test_install_runner("s-reap2", runner_config(socket.clone()), Some(original))
            .await;
        control.exit(original.pid);
        let candidates = sup.reap_candidates().await;
        assert_eq!(
            candidates.len(),
            1,
            "the captured original owner is proven dead"
        );

        sup.test_remove_worker("s-reap2").await;
        let successor = attested_test_identity(8872, 8);
        control.alive(successor.pid);
        let replacement = sup
            .test_install_runner("s-reap2", runner_config(socket), Some(successor))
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
        assert!(control.is_alive(successor));
        assert!(control.signals().is_empty());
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
        let _input = old
            .stdin
            .take()
            .expect("retain the live runner's input gate");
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
        let identity = RunnerIdentity::from_record(&record);
        let control = Arc::new(ObservedProcessControl::default());
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        let (client, _events) =
            AcpClient::fake_for_test(crate::acp::state::AcpSessionId(session_id.into()));
        assert!(client.original_request_context().is_none());
        assert!(!client.connection_ready());
        let lease = sup
            .test_install_handle(session_id, client, WorkerKind::Stdio, Some(identity))
            .await;
        assert_eq!(lease.spawned_runner(), Some(identity));
        assert!(lease.retirement().establishment_projection().is_none());
        assert_eq!(
            crate::process::process_birth_identity(old_pid)
                .unwrap()
                .map(|birth| crate::process::process_birth_fingerprint(&birth)),
            identity.birth_fingerprint,
            "the exact registered original is alive before Stop"
        );
        assert!(control.is_alive(identity));
        assert!(control.signals().is_empty());

        let pending = sup
            .shutdown_and_wait(session_id, Duration::from_millis(300))
            .await;
        assert!(
            matches!(&pending, Err(SupervisorError::TeardownPending(id)) if id == session_id),
            "300ms cannot acknowledge a live original that ignores the two-second TERM grace"
        );
        assert!(control.is_alive(identity));
        assert_eq!(control.signals(), vec![(identity, "TERM")]);
        assert!(identity.owns_record(
            &worker_registry::load_strict(session_id)
                .unwrap()
                .expect("pending physical retirement retains the captured registry owner")
        ));
        assert_eq!(
            sup.capture_retirement(session_id).unwrap().lease.as_ref(),
            Some(&lease),
            "maintenance must retain the same original, not recapture an absent route"
        );
        // The request deadline parks the accepted stop; the normal maintenance
        // driver resumes that exact custody and escalates its already sent TERM.
        let status = tokio::time::timeout(TEARDOWN_TERM_GRACE + TEARDOWN_KILL_GRACE, async {
            sup.retry_pending_teardowns().await;
            assert!(!control.is_alive(identity));
            old.wait()
                .await
                .expect("reap original runner after physical retirement")
        })
        .await
        .expect("the captured maintenance pass must complete physical retirement and reap");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert_eq!(
            control.signals(),
            vec![(identity, "TERM"), (identity, "KILL")]
        );
        assert_eq!(sup.worker_state(session_id).await, AcpWorkerState::Absent);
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
                    StopFence::default(),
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
        sup.shutdown_with_reason("s-escalate", "purged", true, None, StopFence::default())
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
                sup.begin_resume(
                    "s-late",
                    ResumeKind::Spawn,
                    crate::process::worker_registry::ResumeAuthority::Automatic
                )
                .await
                .unwrap()
                .is_some(),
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
        assert!(sup
            .begin_resume(
                "s-imm",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic
            )
            .await
            .unwrap()
            .is_some());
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
                Ok(Some(_))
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

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn an_unreadable_record_retains_ownership_past_the_retry_cap() {
        let _home = isolate_home();
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(5757);
        let sup = Supervisor::new(VecSink::new()).with_process_control(control.clone());
        save_attested_test_record("s-stuck", 5757, 4);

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
        let replacement = HeldAttachRunner::new(id, tmp.path(), 18, None).await;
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
            tx.try_send(crate::acp::event_sender::SdkEvent::Data(
                crate::acp::event_sender::AcpEventData::from_history(Event::AgentMessageChunk {
                    text: (*id).into(),
                    message_id: None,
                }),
            ))
            .unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv())
                .await
                .expect("a worker still waiting for shutdown must publish")
                .unwrap();
            assert_eq!(frame.session_id, *id);
            assert!(matches!(
                store.replay_from(id, 0).unwrap().as_slice(),
                [stored] if stored.seq == 1 && matches!(stored.event.as_ref(), Event::AgentMessageChunk { text, .. } if text == *id)
            ));
        }
        drop(closing);
        tokio::time::timeout(Duration::from_secs(5), detach)
            .await
            .unwrap();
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
            let lease = sup.current_lease(id).expect("worker installed");
            let carried = crate::acp::acp_client::CarriedPrompts::for_test(&["a"]);
            lease.set_carried_prompts(carried.clone());
            if debt_first {
                lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
            }
            sup.shutdown(id).await.unwrap();
            sup.retry_pending_teardowns().await;
            let stopped: Vec<_> = store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::Stopped { reason, .. } => Some(reason.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(stopped, ["user_stopped"], "debt_first: {debt_first}");
            assert!(carried.take().is_empty());
        }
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
                term_grace: None,
                exact_settlement: None,
            };
            let result = sup
                .shutdown_captured_and_wait(id, &target, std::time::Duration::from_secs(5))
                .await;
            let stopped = store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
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
                    .unwrap()
                    .into_iter()
                    .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                    .count()
            };
            assert_eq!(stopped(), 1, "with_lease: {with_lease}");
            assert!(carried.is_empty());
            sup.retry_pending_teardowns().await;
            assert_eq!(stopped(), 1, "with_lease: {with_lease}");
        }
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
            Ok(Some(reservation)) => reservation,
            other => panic!("expected an admission, got {:?}", other.map(|_| ())),
        }
    }

    fn stopped_count(store: &crate::acp::event_store::EventStore, id: &str) -> usize {
        store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
            .count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn orphan_stop_publication_releases_workers_but_fences_admission() {
        let _home = isolate_home();
        for path in ["explicit", "retry", "admission"] {
            let id = "orphan-stop-publication";
            let mut p = parked(|event| matches!(event, Event::Stopped { .. }));
            lock_recover(&p.sup.orphan_stops).insert(id.into(), OrphanStop::owed("user_stopped"));
            let publisher = {
                let sup = p.sup.clone();
                tokio::spawn(async move {
                    match path {
                        "explicit" => assert!(sup.settle_owed_stop(id).await),
                        "retry" => sup.retry_pending_teardowns().await,
                        _ => {
                            admit_replacement(&sup, id).await;
                        }
                    }
                })
            };
            p.entered().await;
            let workers_available = p.sup.workers.try_lock().is_ok();
            let refused = if workers_available {
                matches!(
                    p.sup
                        .begin_resume(
                            id,
                            ResumeKind::Spawn,
                            crate::process::worker_registry::ResumeAuthority::Automatic,
                        )
                        .await,
                    Err(SupervisorError::TeardownPending(_))
                )
            } else {
                false
            };
            p.release_and_wait().await;
            publisher.await.unwrap();

            assert!(workers_available, "{path}: writer needs the worker gate");
            assert!(refused, "{path}: replacement crossed the pending Stop");
            assert_eq!(stopped_count(&p.store, id), 1, "{path}");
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
            sup.publish_next(id, crate::acp::state::test_support::prompt("first turn"));
            sup.retry_pending_teardowns().await;
            let kinds: Vec<_> = store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .map(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                .collect();
            assert_eq!(kinds.first(), Some(&true), "{kinds:?}");
            assert_eq!(stopped_count(&store, id), 1, "claim_held: {claim_held}");
            assert!(lock_recover(&sup.orphan_stops).is_empty());
        }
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
        let events = store.replay_from(id, 0).unwrap();
        assert!(
            events.iter().any(|stored| matches!(
                stored.event.as_ref(),
                Event::Stopped { reason, initiator }
                    if reason == "user_stopped" && initiator.as_deref() == Some("cos-reaper")
            )),
            "expected Stopped with initiator=cos-reaper, got: {events:?}"
        );
    }
}
