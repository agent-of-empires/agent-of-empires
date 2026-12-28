//! Where supervisor events go: the durable event store and the live broadcast.

use std::sync::Arc;

use tokio::sync::{broadcast, mpsc, Notify};

use crate::acp::acp_client::FIVE_HOUR_WINDOW_SECS;
use crate::acp::approvals::Nonce;
use crate::acp::event_store::{
    AttachmentBlob, CheckpointWrite, EventStore, ResetProvenance, UnresolvedBackgroundAgentLaunch,
};
use crate::acp::state::{BackgroundTaskLaunch, Event, RateLimitInfo, SubagentRecord};

/// Destination for published events; test sinks override only what they observe.
pub trait BroadcastSink: Send + Sync + 'static {
    fn publish(&self, session_id: &str, seq: u64, event: &Event);
    /// Like `publish`, but reports whether the event reached the durable store.
    fn publish_persisted(&self, session_id: &str, seq: u64, event: &Event) -> bool {
        self.publish(session_id, seq, event);
        true
    }
    /// Queue an event for the durable store without waiting for it. Callers
    /// holding a session's seq lock wait on the receipt after releasing it.
    fn queue_persisted(&self, session_id: &str, seq: u64, event: &Event) -> Persisted {
        Persisted(Receipt::Ready(
            self.publish_persisted(session_id, seq, event),
        ))
    }
    /// Like `queue_persisted`, storing a prompt's attachments under `seq` first.
    /// The event is not published if an attachment fails to store.
    fn queue_prompt(
        &self,
        session_id: &str,
        seq: u64,
        attachments: &[AttachmentBlob],
        event: &Event,
    ) -> Persisted {
        if attachments
            .iter()
            .all(|blob| self.record_attachment(session_id, seq, blob))
        {
            self.queue_persisted(session_id, seq, event)
        } else {
            Persisted(Receipt::Ready(false))
        }
    }
    /// Publish an event pumped from a worker, tagged with that worker's generation.
    fn publish_from_worker(&self, session_id: &str, seq: u64, event: &Event, _generation: u64) {
        self.publish(session_id, seq, event);
    }
    /// Like `publish_from_worker`, reporting whether the event reached the durable store.
    fn queue_from_worker(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        _generation: u64,
    ) -> Persisted {
        self.queue_persisted(session_id, seq, event)
    }
    fn drain_write_queue(&self) -> DrainWriteQueue<'_> {
        DrainWriteQueue(None)
    }
    /// Drop all stored events for a session (import retry).
    fn clear_session_events(&self, _session_id: &str) {}
    /// A launch of the session begins on `account`, so whatever it records replaces its last
    /// start error and a limit it hits is that account's.
    fn launch_started(&self, _session_id: &str, _account: Option<&str>) {}
    /// Delete a removed session's events after every earlier write; with `retired_life`, refuse
    /// later publications from that counter life. `checked` reports a failed delete.
    fn delete_session_events(
        &self,
        _session_id: &str,
        _retired_life: Option<u64>,
        _checked: bool,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// [`Self::queue_persisted`] from counter `life`, which a purge can retire.
    fn queue_persisted_in_life(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        _life: u64,
    ) -> Persisted {
        self.queue_persisted(session_id, seq, event)
    }
    /// Nonces of approvals requested on disk but never resolved.
    fn unresolved_approval_nonces(&self, _session_id: &str) -> Vec<Nonce> {
        Vec::new()
    }
    /// Nonces of elicitations requested on disk but never resolved.
    fn unresolved_elicitation_nonces(&self, _session_id: &str) -> Vec<Nonce> {
        Vec::new()
    }
    /// Agent ids of `BackgroundAgentLaunched` events on disk with no matching
    /// `BackgroundAgentCompleted`: sub-agents a dead worker's tailer will
    /// never report on again.
    fn unresolved_background_agent_ids(&self, _session_id: &str) -> Vec<String> {
        Vec::new()
    }
    /// Task ids of `BackgroundTaskStarted` events on disk with no matching
    /// `BackgroundTaskFinished`: tasks a dead worker will never report on.
    fn unresolved_background_task_ids(&self, _session_id: &str) -> Vec<String> {
        Vec::new()
    }
    /// Run ids of `WorkflowRunStarted` events on disk with no matching
    /// `WorkflowRunFinished`.
    fn unresolved_workflow_run_ids(&self, _session_id: &str) -> Vec<String> {
        Vec::new()
    }
    fn unresolved_background_task_launches(&self, _session_id: &str) -> Vec<BackgroundTaskLaunch> {
        Vec::new()
    }
    /// Subagents whose latest snapshot on disk is still working.
    fn open_subagents(&self, _session_id: &str) -> Vec<SubagentRecord> {
        Vec::new()
    }
    /// Every subagent the log holds, read before each launch.
    fn logged_subagent_ids(&self, _session_id: &str) -> std::collections::HashSet<String> {
        Default::default()
    }
    /// The same rows, carrying `output_file` so `Supervisor::attach` can
    /// resume tailing a sub-agent that survived a daemon restart.
    fn unresolved_background_agent_launches(
        &self,
        _session_id: &str,
    ) -> Vec<UnresolvedBackgroundAgentLaunch> {
        Vec::new()
    }
    /// Persist a prompt attachment keyed to its `UserPromptSent` seq.
    fn record_attachment(&self, _session_id: &str, _seq: u64, _blob: &AttachmentBlob) -> bool {
        true
    }
    fn delete_attachments_for_seq(&self, _session_id: &str, _seq: u64) {}
}

/// Whether a queued publication reached the durable store.
#[must_use = "wait for the store, or say why the outcome is not needed"]
pub struct Persisted(Receipt);

enum Receipt {
    Ready(bool),
    Pending(std::sync::mpsc::Receiver<bool>),
}

impl Persisted {
    /// A publication whose outcome arrives later on `wait`, for test sinks.
    #[cfg(test)]
    pub(crate) fn pending(wait: std::sync::mpsc::Receiver<bool>) -> Self {
        Self(Receipt::Pending(wait))
    }

    pub fn wait(self) -> bool {
        match self.0 {
            Receipt::Ready(stored) => stored,
            Receipt::Pending(wait) => blocking_io(|| wait.recv()).unwrap_or(false),
        }
    }
}

/// Publications queued for the writer thread. A worker's drain blocks only
/// when this many are waiting, so a slow save does not stall its socket.
const WRITE_QUEUE_CAPACITY: usize = 4096;

/// The production sink: persist to the event store, fold the control cache,
/// then broadcast, in seq order on one writer thread.
pub struct ChannelSink {
    persister: Arc<Persister>,
    jobs: Option<mpsc::Sender<Job>>,
    writer: Option<std::thread::JoinHandle<()>>,
    #[cfg(any(test, debug_assertions))]
    topic_deletes: std::sync::atomic::AtomicUsize,
}

struct Persister {
    writer_progress: Notify,
    tx: broadcast::Sender<crate::acp::protocol::AcpBroadcastFrame>,
    event_store: Arc<EventStore>,
    /// Live control-state projection read by prompt dispatch.
    control_cache: Arc<crate::acp::control_cache::ControlStateCache>,
    /// The highest counter life each purged session retired. Also the fence: a publication from a
    /// counter life holds it from its check through its store, and a topic delete from the delete
    /// through retiring the life, so the two never interleave, on the writer or inline.
    retired_lives: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// The account each session's latest launch runs on, stamped on the `RateLimit`s it records.
    launch_accounts: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Agent session id events the store refused, so they never reach the row.
    lost_identity_writes: std::sync::atomic::AtomicU64,
    /// Runs transcript rung builds off the writer thread; none outside a runtime.
    runtime: Option<tokio::runtime::Handle>,
}

struct Publication {
    session_id: String,
    seq: u64,
    event: Event,
    attachments: Vec<AttachmentBlob>,
    worker_generation: Option<u64>,
    persisted: Option<std::sync::mpsc::SyncSender<bool>>,
    /// The counter life the seq came from, when a purge must be able to refuse it.
    life: Option<u64>,
}

enum Job {
    Publish(Box<Publication>),
    Flush(std::sync::mpsc::SyncSender<()>),
    DeleteTopic {
        session_id: String,
        retired_life: Option<u64>,
        checked: bool,
        done: std::sync::mpsc::SyncSender<anyhow::Result<()>>,
    },
    #[cfg(any(test, debug_assertions))]
    Test(Box<dyn FnOnce() + Send>),
}

#[derive(Clone, Copy)]
pub struct DrainWriteQueue<'a>(Option<(&'a mpsc::Sender<Job>, &'a Notify)>);

pub(super) enum DrainWriteError {
    Full,
    Unavailable,
}

impl<'a> DrainWriteQueue<'a> {
    /// Take the notification before checking capacity, without reserving any slots.
    pub(super) fn capacity_changed(self) -> impl std::future::Future<Output = ()> + Send + 'a {
        let queued = self.0.map(|(jobs, progress)| (jobs, progress.notified()));
        async move {
            if let Some((jobs, notified)) = queued {
                tokio::select! {
                    _ = notified => (),
                    _ = jobs.closed() => (),
                }
            }
        }
    }

    pub(super) fn try_reserve(self, count: usize) -> Result<DrainWrites<'a>, DrainWriteError> {
        let Some((jobs, _)) = self.0 else {
            return Ok(DrainWrites(None));
        };
        if count > jobs.max_capacity() {
            return Err(DrainWriteError::Unavailable);
        }
        jobs.try_reserve_many(count)
            .map(|permits| DrainWrites(Some(permits)))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(()) => DrainWriteError::Full,
                mpsc::error::TrySendError::Closed(()) => DrainWriteError::Unavailable,
            })
    }
}

/// Bounded writer capacity acquired without waiting under the publication fences.
pub(super) struct DrainWrites<'a>(Option<mpsc::PermitIterator<'a, Job>>);

impl DrainWrites<'_> {
    pub(super) fn enqueue(
        &mut self,
        sink: &impl BroadcastSink,
        session_id: &str,
        seq: u64,
        event: &Event,
        worker_generation: Option<u64>,
        receipt: bool,
    ) -> Option<Persisted> {
        let Some(permits) = &mut self.0 else {
            return match (worker_generation, receipt) {
                (Some(generation), true) => {
                    Some(sink.queue_from_worker(session_id, seq, event, generation))
                }
                (Some(generation), false) => {
                    sink.publish_from_worker(session_id, seq, event, generation);
                    None
                }
                (None, _) => Some(sink.queue_persisted(session_id, seq, event)),
            };
        };
        let (done, wait) = if receipt {
            let (done, wait) = std::sync::mpsc::sync_channel(1);
            (Some(done), Some(wait))
        } else {
            (None, None)
        };
        permits
            .next()
            .expect("drain reserved a slot per publication")
            .send(Job::Publish(Box::new(Publication {
                session_id: session_id.to_string(),
                seq,
                event: event.clone(),
                attachments: Vec::new(),
                worker_generation,
                persisted: done,
                life: None,
            })));
        wait.map(|wait| Persisted(Receipt::Pending(wait)))
    }
}

impl ChannelSink {
    pub fn new(
        tx: broadcast::Sender<crate::acp::protocol::AcpBroadcastFrame>,
        event_store: Arc<EventStore>,
        control_cache: Arc<crate::acp::control_cache::ControlStateCache>,
    ) -> Self {
        let persister = Arc::new(Persister {
            writer_progress: Notify::new(),
            tx,
            event_store,
            control_cache,
            retired_lives: Default::default(),
            launch_accounts: Default::default(),
            lost_identity_writes: Default::default(),
            runtime: tokio::runtime::Handle::try_current().ok(),
        });
        let (jobs, mut queue) = mpsc::channel(WRITE_QUEUE_CAPACITY);
        let worker = Arc::clone(&persister);
        let writer = std::thread::Builder::new()
            .name("acp-event-writer".into())
            .spawn(move || {
                while let Some(job) = queue.blocking_recv() {
                    worker.writer_progress.notify_waiters();
                    // The job moves into the guarded call, so keep what names its gap.
                    let publication = match &job {
                        Job::Publish(p) => Some((p.session_id.clone(), p.seq)),
                        _ => None,
                    };
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(job)))
                        .is_err()
                    {
                        let (session_id, seq) = publication.unzip();
                        tracing::error!(target: "acp.event_store", session_id, seq, "event writer job panicked; publication may be incomplete, continuing queued jobs");
                    }
                }
            })
            .map_err(|e| {
                tracing::warn!(target: "acp.event_store", "event writer thread failed to start; writing inline: {e}")
            })
            .ok();
        Self {
            persister,
            jobs: writer.is_some().then_some(jobs),
            writer,
            #[cfg(any(test, debug_assertions))]
            topic_deletes: Default::default(),
        }
    }

    /// Queue `job` behind earlier publications; run it inline if the writer is gone.
    fn submit(&self, job: Job) {
        use tokio::sync::mpsc::error::{SendError, TrySendError};
        let Some(jobs) = &self.jobs else {
            return self.persister.run(job);
        };
        let job = match jobs.try_send(job) {
            Ok(()) => return,
            Err(TrySendError::Closed(job)) => job,
            Err(TrySendError::Full(job)) => {
                tracing::warn!(target: "acp.event_store", "event write queue full; waiting for the writer");
                let send = || jobs.blocking_send(job);
                let result = match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor())
                {
                    Ok(tokio::runtime::RuntimeFlavor::CurrentThread) => {
                        std::thread::scope(|scope| scope.spawn(send).join().unwrap())
                    }
                    _ => blocking_io(send),
                };
                match result {
                    Ok(()) => return,
                    Err(SendError(job)) => job,
                }
            }
        };
        self.persister.run(job);
    }

    /// Wait until every earlier publication is stored and broadcast.
    pub(super) fn flush(&self) {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Flush(done));
        let _ = blocking_io(|| wait.recv());
    }

    fn store(&self) -> &EventStore {
        &self.persister.event_store
    }

    /// Reads that must see this sink's earlier publications.
    fn flushed_store(&self) -> &EventStore {
        self.flush();
        self.store()
    }
}

impl super::Supervisor<ChannelSink> {
    /// Probe turn state after this sink's queued publications reach the store.
    pub fn has_in_flight_turn(&self, session_id: &str) -> bool {
        self.sink.flushed_store().has_in_flight_turn(session_id)
    }

    /// Wait until every queued worker event is in the store, before a probe that
    /// decides whether to stop or replace a worker.
    pub fn flush_events(&self) {
        self.sink.flush();
    }

    pub fn lost_identity_writes(&self) -> u64 {
        self.sink
            .persister
            .lost_identity_writes
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Jobs waiting behind the writer's current one.
    #[cfg(any(test, debug_assertions))]
    pub fn test_queued_writes(&self) -> usize {
        let jobs = self.sink.jobs.as_ref().unwrap();
        jobs.max_capacity() - jobs.capacity()
    }

    /// Queue a worker event without waiting for the writer.
    #[cfg(any(test, debug_assertions))]
    pub fn test_publish_from_worker(&self, session_id: &str, seq: u64, event: &Event) {
        self.sink.publish_from_worker(session_id, seq, event, 0);
    }

    /// Queue a gate or fault for deterministic writer tests.
    #[cfg(any(test, debug_assertions))]
    pub fn test_run_on_writer(&self, run: impl FnOnce() + Send + 'static) {
        self.sink.submit(Job::Test(Box::new(run)));
    }

    /// Fill the write queue behind a held writer, so the next submit waits for a slot.
    #[cfg(test)]
    pub(crate) fn test_fill_write_queue(&self) {
        for _ in 0..self.sink.jobs.as_ref().unwrap().capacity() {
            self.test_run_on_writer(|| {});
        }
    }

    /// Topic deletes queued so far, so a test can tell a purge is waiting on the writer.
    #[cfg(any(test, debug_assertions))]
    pub fn test_topic_deletes(&self) -> usize {
        self.sink
            .topic_deletes
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for ChannelSink {
    /// Let the writer store what is queued before the sink goes away.
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn lock_retired(
    retired: &std::sync::Mutex<std::collections::HashMap<String, u64>>,
) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, u64>> {
    #[cfg(test)]
    if matches!(retired.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
        FENCE_CONTENDED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    retired.lock().unwrap_or_else(|e| e.into_inner())
}

/// Times a caller found the fence held, so a test can tell an inline delete is waiting on it.
#[cfg(test)]
static FENCE_CONTENDED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl BroadcastSink for ChannelSink {
    fn drain_write_queue(&self) -> DrainWriteQueue<'_> {
        DrainWriteQueue(
            self.jobs
                .as_ref()
                .map(|jobs| (jobs, &self.persister.writer_progress)),
        )
    }

    fn publish(&self, session_id: &str, seq: u64, event: &Event) {
        let _ = self.publish_persisted(session_id, seq, event);
    }

    /// Queued, not awaited: the drain reading the worker's socket must not
    /// wait on SQLite.
    fn publish_from_worker(&self, session_id: &str, seq: u64, event: &Event, generation: u64) {
        self.submit(Job::Publish(Box::new(Publication {
            session_id: session_id.to_string(),
            seq,
            event: event.clone(),
            attachments: Vec::new(),
            worker_generation: Some(generation),
            persisted: None,
            life: None,
        })));
    }

    fn queue_from_worker(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        generation: u64,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Publish(Box::new(Publication {
            session_id: session_id.to_string(),
            seq,
            event: event.clone(),
            attachments: Vec::new(),
            worker_generation: Some(generation),
            persisted: Some(done),
            life: None,
        })));
        Persisted(Receipt::Pending(wait))
    }

    fn clear_session_events(&self, session_id: &str) {
        self.flushed_store().delete_session(session_id);
        self.persister.control_cache.forget(session_id);
    }

    /// Flushes first, so a queued error from the previous launch cannot land after this.
    fn launch_started(&self, session_id: &str, account: Option<&str>) {
        self.flush();
        self.persister
            .control_cache
            .supersede_start_error(session_id);
        let mut accounts = super::lock_recover(&self.persister.launch_accounts);
        match account {
            Some(account) => accounts.insert(session_id.to_owned(), account.to_owned()),
            None => accounts.remove(session_id),
        };
    }

    fn delete_session_events(
        &self,
        session_id: &str,
        retired_life: Option<u64>,
        checked: bool,
    ) -> anyhow::Result<()> {
        #[cfg(any(test, debug_assertions))]
        self.topic_deletes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::DeleteTopic {
            session_id: session_id.to_string(),
            retired_life,
            checked,
            done,
        });
        blocking_io(|| wait.recv()).unwrap_or_else(|_| Err(anyhow::anyhow!("event writer stopped")))
    }

    fn queue_persisted_in_life(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        life: u64,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Publish(Box::new(Publication {
            session_id: session_id.to_string(),
            seq,
            event: event.clone(),
            attachments: Vec::new(),
            worker_generation: None,
            persisted: Some(done),
            life: Some(life),
        })));
        Persisted(Receipt::Pending(wait))
    }

    fn publish_persisted(&self, session_id: &str, seq: u64, event: &Event) -> bool {
        self.queue_persisted(session_id, seq, event).wait()
    }

    fn queue_persisted(&self, session_id: &str, seq: u64, event: &Event) -> Persisted {
        self.queue_prompt(session_id, seq, &[], event)
    }

    fn queue_prompt(
        &self,
        session_id: &str,
        seq: u64,
        attachments: &[AttachmentBlob],
        event: &Event,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Publish(Box::new(Publication {
            session_id: session_id.to_string(),
            seq,
            event: event.clone(),
            attachments: attachments.to_vec(),
            worker_generation: None,
            persisted: Some(done),
            life: None,
        })));
        Persisted(Receipt::Pending(wait))
    }

    fn unresolved_approval_nonces(&self, session_id: &str) -> Vec<Nonce> {
        self.flushed_store().unresolved_approval_nonces(session_id)
    }

    fn unresolved_elicitation_nonces(&self, session_id: &str) -> Vec<Nonce> {
        self.flushed_store()
            .unresolved_elicitation_nonces(session_id)
    }

    fn unresolved_background_agent_ids(&self, session_id: &str) -> Vec<String> {
        self.flushed_store()
            .unresolved_background_agent_ids(session_id)
    }

    fn unresolved_background_task_ids(&self, session_id: &str) -> Vec<String> {
        self.flushed_store()
            .unresolved_background_task_ids(session_id)
    }

    fn unresolved_workflow_run_ids(&self, session_id: &str) -> Vec<String> {
        self.flushed_store().unresolved_workflow_run_ids(session_id)
    }

    fn unresolved_background_task_launches(&self, session_id: &str) -> Vec<BackgroundTaskLaunch> {
        self.flushed_store()
            .unresolved_background_task_launches(session_id)
    }

    fn open_subagents(&self, session_id: &str) -> Vec<SubagentRecord> {
        self.flushed_store().open_subagents(session_id)
    }

    fn logged_subagent_ids(&self, session_id: &str) -> std::collections::HashSet<String> {
        self.flushed_store().logged_subagent_ids(session_id)
    }

    fn unresolved_background_agent_launches(
        &self,
        session_id: &str,
    ) -> Vec<UnresolvedBackgroundAgentLaunch> {
        self.flushed_store()
            .unresolved_background_agent_launches(session_id)
    }

    fn record_attachment(&self, session_id: &str, seq: u64, blob: &AttachmentBlob) -> bool {
        blocking_io(|| self.store().record_attachment(session_id, seq, blob))
    }

    fn delete_attachments_for_seq(&self, session_id: &str, seq: u64) {
        blocking_io(|| self.store().delete_attachments_for_seq(session_id, seq))
    }
}

/// Run blocking work via `block_in_place` on a multi-thread runtime, inline elsewhere.
pub(super) fn blocking_io<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// A reset a fresh rejection inherits from the previous one.
struct InheritedReset {
    /// The window the rejection carries: its own, or the source's for a window-less one.
    window: String,
    resets_at: crate::time::Timestamp,
    /// The window the reset was actually reported for. A reset reported for no window stays
    /// generic however many rejections it is copied through.
    source_window: String,
}

/// Window and reset time a fresh rejection of quota window `kind` inherits from the previous
/// one, while the reset is still ahead of `now`. A report naming no window (`rate_limit`) may
/// take any quota window's reset and keeps that window; a report of another limit, such as
/// `billing_error`, never takes a quota window's. An unnamed reset a five-hour window could not
/// have reached from when it was observed (`previous.1.observed_at_ms`) is not that window's.
fn inheritable_rate_limit_reset(
    previous: Option<(RateLimitInfo, ResetProvenance)>,
    kind: &str,
    now: crate::time::Timestamp,
) -> Option<InheritedReset> {
    let (previous, provenance) = previous?;
    let source_window = provenance.source_window.unwrap_or(previous.kind);
    let compatible = source_window == kind
        || (source_window != "billing_error"
            && kind != "billing_error"
            && (source_window == "rate_limit" || kind == "rate_limit"));
    if !compatible {
        return None;
    }
    let resets_at = previous.resets_at.filter(|resets_at| *resets_at > now)?;
    let unreachable = kind == "five_hour"
        && source_window == "rate_limit"
        && resets_at.as_millis() - provenance.observed_at_ms > FIVE_HOUR_WINDOW_SECS * 1000;
    if unreachable {
        return None;
    }
    let window = if kind == "rate_limit" {
        source_window.clone()
    } else {
        kind.to_string()
    };
    Some(InheritedReset {
        window,
        resets_at,
        source_window,
    })
}

impl Persister {
    fn run(&self, job: Job) {
        match job {
            Job::Publish(publication) => {
                let Publication {
                    session_id,
                    seq,
                    event,
                    attachments,
                    worker_generation,
                    persisted,
                    life,
                } = *publication;
                let fence = life.map(|life| (life, lock_retired(&self.retired_lives)));
                if fence.as_ref().is_some_and(|(life, retired)| {
                    retired
                        .get(&session_id)
                        .is_some_and(|&retired| *life <= retired)
                }) {
                    tracing::debug!(target: "acp.event_store", session = %session_id, seq, "refused a publication from a purged session's counter");
                    if let Some(persisted) = persisted {
                        let _ = persisted.send(false);
                    }
                    return;
                }
                #[cfg(any(test, debug_assertions))]
                crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                    "{session_id}#accepted"
                ));
                let stored = attachments
                    .iter()
                    .all(|blob| self.event_store.record_attachment(&session_id, seq, blob))
                    && self.publish_tagged(&session_id, seq, &event, worker_generation);
                drop(fence);
                if let Some(persisted) = persisted {
                    let _ = persisted.send(stored);
                }
                // After the receipt, so no publisher waits on it. On this
                // thread, so it lands before later events for the session.
                if let Some(due) = self.control_cache.take_due_checkpoint(&session_id) {
                    let written = due.gate.write(|| {
                        blocking_io(|| {
                            self.event_store.write_checkpoint(
                                &session_id,
                                due.last_seq,
                                due.sidebar_status,
                                &due.state_json,
                            )
                        })
                    });
                    // The next event's checkpoint is newer, so the store
                    // takes it. A failing store waits for the next due one.
                    if written == Some(CheckpointWrite::Refused) {
                        self.control_cache.rearm_checkpoint(&session_id, &due);
                    }
                }
                if stored {
                    self.submit_transcript_rung(&session_id, seq);
                }
            }
            Job::Flush(done) => {
                let _ = done.send(());
            }
            Job::DeleteTopic {
                session_id,
                retired_life,
                checked,
                done,
            } => {
                let mut retired = lock_retired(&self.retired_lives);
                let deleted = if checked {
                    self.event_store.delete_session_checked(&session_id)
                } else {
                    self.event_store.delete_session(&session_id);
                    Ok(())
                };
                self.control_cache.forget(&session_id);
                super::lock_recover(&self.launch_accounts).remove(&session_id);
                // Retired even when the delete failed: the counter is already forgotten.
                if let Some(life) = retired_life {
                    let entry = retired.entry(session_id).or_default();
                    *entry = (*entry).max(life);
                }
                drop(retired);
                let _ = done.send(deleted);
            }
            #[cfg(any(test, debug_assertions))]
            Job::Test(run) => run(),
        }
    }

    /// Start a transcript rung build every interval, without waiting on it:
    /// this thread writes every session's events.
    fn submit_transcript_rung(&self, session_id: &str, seq: u64) {
        use crate::acp::control_cache::CHECKPOINT_INTERVAL;
        let Some(runtime) = &self.runtime else {
            return;
        };
        if !seq.is_multiple_of(CHECKPOINT_INTERVAL) || !self.event_store.keeps_full_history() {
            return;
        }
        let cache = Arc::clone(&self.control_cache);
        let store = Arc::clone(&self.event_store);
        let session_id = session_id.to_string();
        drop(runtime.spawn_blocking(move || {
            if let Err(e) = cache.ensure_transcript_rung(&store, &session_id) {
                tracing::warn!(target: "acp.event_store", session = %session_id, "build a transcript rung: {e:#}");
            }
        }));
    }

    fn publish_tagged(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        worker_generation: Option<u64>,
    ) -> bool {
        let mut provenance = None;
        let inherited = match event {
            Event::RateLimit { info } if info.resets_at.is_none() => inheritable_rate_limit_reset(
                self.event_store.latest_rate_limit_event(session_id).map(
                    |(previous, recorded_at_ms)| {
                        let found = self
                            .event_store
                            .latest_rate_limit_provenance(session_id)
                            .unwrap_or(ResetProvenance {
                                observed_at_ms: recorded_at_ms,
                                source_window: None,
                            });
                        provenance = Some(found.clone());
                        (previous, found)
                    },
                ),
                &info.kind,
                crate::time::Timestamp::now(),
            )
            .map(|inherited| {
                let event = Event::RateLimit {
                    info: RateLimitInfo {
                        resets_at: Some(inherited.resets_at),
                        kind: inherited.window,
                        ..info.clone()
                    },
                };
                (event, inherited.source_window)
            }),
            _ => None,
        };
        let event = inherited.as_ref().map_or(event, |(event, _)| event);
        let diagnosed = event;
        let failure;
        let account = matches!(event, Event::RateLimit { .. })
            .then(|| {
                super::lock_recover(&self.launch_accounts)
                    .get(session_id)
                    .cloned()
            })
            .flatten();
        let (event, persisted, recorded_at) = match blocking_io(|| {
            let inherited = match (&inherited, &provenance) {
                (Some((_, source_window)), Some(provenance)) => {
                    Some((provenance.observed_at_ms, source_window.as_str()))
                }
                _ => None,
            };
            if inherited.is_some() || account.is_some() {
                self.event_store.record_rate_limit(
                    session_id,
                    seq,
                    event,
                    inherited,
                    account.as_deref(),
                )
            } else {
                self.event_store.record_stamped(session_id, seq, event)
            }
        }) {
            Ok(at) => (event, true, Some(at)),
            // Its publisher writes it again later, so no Client needs the error.
            Err(e) if matches!(event, Event::PromptHandoffFailed { .. }) => {
                tracing::warn!(target: "acp.event_store", session = %session_id, seq, "failed handoff not stored: {e}");
                return false;
            }
            Err(e) => {
                tracing::warn!(
                    target: "acp.event_store",
                    session = %session_id,
                    seq,
                    "event store write failed; substituting AgentStartupError so the gap is visible: {e}"
                );
                if matches!(
                    event,
                    Event::AcpSessionAssigned { .. }
                        | Event::SessionContextReset { .. }
                        | Event::SessionCleared
                ) {
                    self.lost_identity_writes
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                failure =
                    Event::startup_error(format!("event store write failed at seq {seq}: {e}"));
                (&failure, false, None)
            }
        };

        // Fold before broadcasting, in the same seq order the log is written in.
        let sidebar_status = if persisted {
            self.control_cache.apply_if_cached(session_id, seq, event)
        } else {
            self.control_cache.invalidate_fold(session_id);
            None
        };
        // A lost write must not replace the diagnosis plugins read with a bare write error.
        let start_error = match diagnosed {
            Event::IncompatibleAgent { .. } | Event::AgentStartupError { .. } => diagnosed,
            _ => event,
        };
        self.control_cache
            .record_start_error(session_id, start_error);
        let _ = self.tx.send(crate::acp::protocol::AcpBroadcastFrame {
            session_id: session_id.to_string(),
            seq,
            event: Arc::new(event.clone()),
            worker_generation,
            sidebar_status,
            recorded_at,
        });
        persisted
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::channel_sink;
    use super::*;

    /// A live frame carries the time the log stored, so a live fold and a replay agree.
    #[test]
    fn a_live_frame_carries_the_time_the_log_stored() {
        use crate::acp::state::test_support::prompt;
        let (sink, store, mut rx, _tmp) = channel_sink();
        assert!(sink.publish_persisted("s-1", 1, &prompt("go")));
        let frame = rx.try_recv().unwrap();
        let page = store.replay_page("s-1", 0, None);
        assert_eq!(frame.recorded_at, page.recorded_at.get(&1).copied());
        assert!(frame.recorded_at.is_some());
    }

    #[test]
    fn a_failed_handoff_the_store_refuses_shows_clients_no_error() {
        use crate::acp::state::test_support::{handoff_failed, prompt};
        let (sink, store, mut rx, _tmp) = channel_sink();
        store.test_set_writes_failing(true);
        assert!(!sink.publish_persisted("s-1", 1, &handoff_failed(1)));
        assert!(rx.try_recv().is_err());
        assert!(!sink.publish_persisted("s-1", 2, &prompt("go")));
        let frame = rx.try_recv().unwrap();
        assert!(matches!(*frame.event, Event::AgentStartupError { .. }));
    }

    #[tokio::test]
    async fn drain_stores_worker_events_when_the_writer_could_not_start() {
        let (mut sink, store, _rx, _tmp) = channel_sink();
        Arc::get_mut(&mut sink).unwrap().jobs = None;
        let Ok(mut writes) = sink.drain_write_queue().try_reserve(1) else {
            panic!("missing writer must still allow inline writes");
        };
        let event = Event::AcpSessionAssigned {
            acp_session_id: "native-id".into(),
        };
        let persisted = writes.enqueue(sink.as_ref(), "s-1", 1, &event, Some(7), true);
        assert!(persisted.unwrap().wait());
        assert!(matches!(
            store.replay_from("s-1", 0).as_slice(),
            [(1, Event::AcpSessionAssigned { acp_session_id })] if acp_session_id == "native-id"
        ));
    }

    /// The writer starts a transcript rung build at each interval and moves on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_writer_builds_a_transcript_rung_each_interval() {
        use crate::acp::control_cache::{ControlStateCache, CHECKPOINT_INTERVAL};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Arc::new(EventStore::open(&tmp.path().join("acp.db"), 0).unwrap());
        let (tx, _rx) = broadcast::channel(16);
        let sink = ChannelSink::new(tx, store.clone(), Arc::new(ControlStateCache::new()));
        for seq in 1..=CHECKPOINT_INTERVAL {
            sink.publish("s-1", seq, &crate::acp::state::test_support::chunk("x"));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while store
            .load_transcript_checkpoint("s-1", CHECKPOINT_INTERVAL)
            .unwrap()
            .is_none()
        {
            assert!(std::time::Instant::now() < deadline, "no rung was built");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn a_warm_fold_checkpoints_when_its_turn_ends() {
        use crate::acp::state::test_support::{prompt, stopped};
        let (sink, store, _rx, _tmp) = channel_sink();
        sink.persister
            .control_cache
            .get_or_hydrate("s-1", |_| Default::default());
        assert!(sink.publish_persisted("s-1", 1, &prompt("go")));
        assert!(store.load_checkpoint("s-1").is_none());
        assert!(sink.publish_persisted("s-1", 2, &stopped("end_turn")));
        sink.flush();
        assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 2);
    }

    #[test]
    fn a_failed_checkpoint_write_waits_for_the_next_due_checkpoint() {
        use crate::acp::state::test_support::{prompt, stopped};
        let (sink, store, _rx, _tmp) = channel_sink();
        sink.persister
            .control_cache
            .get_or_hydrate("s-1", |_| Default::default());
        let rename = |from: &str, to: &str| {
            store
                .hold_writer()
                .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .unwrap()
        };
        rename("acp_control_checkpoint", "parked_checkpoint");
        assert!(sink.publish_persisted("s-1", 1, &stopped("end_turn")));
        sink.flush();
        rename("parked_checkpoint", "acp_control_checkpoint");
        assert!(store.load_checkpoint("s-1").is_none());
        // A failing store is not retried on every event.
        assert!(sink.publish_persisted("s-1", 2, &prompt("go")));
        sink.flush();
        assert!(store.load_checkpoint("s-1").is_none());
        assert!(sink.publish_persisted("s-1", 3, &stopped("end_turn")));
        sink.flush();
        assert_eq!(store.load_checkpoint("s-1").map(|c| c.last_seq), Some(3));
    }

    #[test]
    fn a_bare_startup_error_keeps_the_richer_report_until_the_next_launch_records_one() {
        use crate::acp::state::StartupErrorDetail;
        let (sink, _store, _rx, _tmp) = channel_sink();
        let detail = StartupErrorDetail::IncompatibleAgentVersion {
            package_name: "adapter".into(),
            installed: "1.0.0".into(),
            required: "2.0.0".into(),
            install_command: "npm i -g adapter".into(),
            auto_install: false,
        };
        let rich = crate::acp::control_cache::StartError {
            kind: "incompatible_agent_version".into(),
            message: detail.user_message(),
            hint: Some("npm i -g adapter".into()),
        };
        sink.publish_persisted("s-1", 1, &Event::IncompatibleAgent { detail });
        sink.publish_persisted("s-1", 2, &Event::startup_error("launch failed"));
        let start_error = || sink.persister.control_cache.start_error("s-1");
        assert_eq!(start_error(), Some(rich.clone()));

        // A Retry that rolls back before recording anything still reports the diagnosis.
        sink.launch_started("s-1", None);
        assert_eq!(start_error(), Some(rich));
        sink.publish_persisted("s-1", 3, &Event::startup_error("node missing"));
        assert_eq!(
            start_error().map(|e| (e.kind, e.message)),
            Some(("startup_failed".into(), "node missing".into()))
        );

        // A launch that starts retires it, so a later failure doesn't report it.
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "a".into(),
        };
        sink.publish_persisted("s-1", 4, &assigned);
        assert_eq!(start_error(), None);
    }

    /// A limit is recorded with the account of the launch that hit it; a launch on no known
    /// account records none.
    #[test]
    fn a_rate_limit_carries_the_account_of_its_launch() {
        let (sink, store, _rx, _tmp) = channel_sink();
        let limit = Event::RateLimit {
            info: RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(crate::time::Timestamp::now()),
                kind: "five_hour".into(),
            },
        };
        let account = |seq| {
            sink.publish_persisted("s-1", seq, &limit);
            store.rate_limit_park("s-1").and_then(|park| park.account)
        };
        sink.launch_started("s-1", Some("/home/u/.claude-a"));
        assert_eq!(account(1).as_deref(), Some("/home/u/.claude-a"));
        sink.launch_started("s-1", None);
        assert_eq!(account(2), None);
    }

    /// With no writer thread, a purge that runs while a publication from the purged life is between
    /// its check and its store waits for the store, then deletes it.
    #[test]
    #[serial_test::serial]
    fn an_inline_purge_waits_for_an_accepted_publication() {
        use crate::acp::startup_claim::retry_test_gate::BlockingGate;
        use std::sync::atomic::Ordering::SeqCst;
        use std::time::{Duration, Instant};
        let (sink, store, _rx, _tmp) = channel_sink();
        let mut sink = Arc::into_inner(sink).expect("the only handle");
        drop(sink.jobs.take());
        let sink = Arc::new(sink);
        let id = "inline-purge";
        let (gate, entered) = BlockingGate::arm(&format!("{id}#accepted"));
        let publisher = {
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || {
                sink.queue_persisted_in_life(id, 1, &Event::ThinkingStarted, 7)
                    .wait()
            })
        };
        entered
            .blocking_recv()
            .expect("the publication parks after its check");
        let contended = FENCE_CONTENDED.load(SeqCst);
        let purge = {
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || sink.delete_session_events(id, Some(7), false))
        };
        // Either the purge is waiting on the fence, or it finished ahead of the store.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !purge.is_finished() && FENCE_CONTENDED.load(SeqCst) == contended {
            assert!(
                Instant::now() < deadline,
                "the purge neither waits nor finishes"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        gate.release();
        publisher.join().expect("publisher");
        purge.join().expect("purge").expect("deleted");
        assert_eq!(store.highest_seq(id), 0, "the purged topic stays empty");
    }

    /// A failed writer job must not discard the publications queued behind it.
    #[test]
    fn writer_panic_preserves_later_queued_publications() {
        use std::time::Duration;

        let (sink, store, mut rx, _tmp) = channel_sink();
        let (entered, ready) = std::sync::mpsc::sync_channel(1);
        let (release, wait) = std::sync::mpsc::sync_channel(1);
        sink.submit(Job::Test(Box::new(move || {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            panic!("injected writer failure");
        })));
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        for seq in 1..=2 {
            sink.publish_from_worker("writer-panic", seq, &Event::ThinkingStarted, 7);
        }
        // This barrier is also queued before the panic, so a later inline
        // fallback cannot hide the loss of buffered publications.
        let (done, flushed) = std::sync::mpsc::sync_channel(1);
        sink.submit(Job::Flush(done));
        release.send(()).unwrap();
        flushed
            .recv_timeout(Duration::from_secs(5))
            .expect("writer must continue after a panic");
        let seqs: Vec<_> = store
            .replay_from("writer-panic", 0)
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(seqs, [1, 2]);
        for seq in 1..=2 {
            let frame = rx.try_recv().unwrap();
            assert_eq!(frame.seq, seq);
            assert_eq!(frame.worker_generation, Some(7));
        }
        assert!(sink.publish_persisted("writer-panic", 3, &Event::ThinkingStarted));
        assert_eq!(store.highest_seq("writer-panic"), 3);
    }

    /// Stalls a save on the writer connection until the returned sender fires.
    fn stall_writer(sink: &ChannelSink) -> std::sync::mpsc::SyncSender<()> {
        use std::time::Duration;

        let (entered, ready) = std::sync::mpsc::sync_channel(1);
        let (release, wait) = std::sync::mpsc::sync_channel(1);
        let store = Arc::clone(&sink.persister.event_store);
        sink.submit(Job::Test(Box::new(move || {
            let _writer = store.hold_writer();
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        })));
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        release
    }

    /// A sync publisher must wait for a stalled save outside the session's seq
    /// lock, or the worker drain blocks on that lock and stops reading (#5251).
    #[test]
    fn a_stalled_sync_publish_leaves_the_seq_lock_to_the_drain() {
        use std::time::{Duration, Instant};

        type Publisher = fn(&super::super::Supervisor<ChannelSink>) -> bool;
        let cases: [(&str, Publisher); 2] = [
            ("event", |sup| {
                sup.publish_next("stalled", &Event::ThinkingStarted);
                true
            }),
            ("prompt with an attachment", |sup| {
                let blob = AttachmentBlob {
                    id: "a-1".into(),
                    kind: crate::daemon::PromptAttachmentKind::Image,
                    mime_type: "image/png".into(),
                    name: None,
                    data: vec![1, 2, 3],
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let published = runtime.block_on(sup.publish_user_prompt_with_attachments(
                    "stalled",
                    crate::acp::supervisor::UserPrompt {
                        text: "look".into(),
                        attachments: &[blob],
                        ..Default::default()
                    },
                ));
                published.seq == Some(1)
            }),
        ];
        for (name, publish) in cases {
            let (sink, store, _rx, _tmp) = channel_sink();
            let sup = Arc::new(super::super::Supervisor::new(Arc::clone(&sink)));
            let release = stall_writer(&sink);
            let publisher = {
                let sup = Arc::clone(&sup);
                std::thread::spawn(move || publish(&sup))
            };
            let counter = super::super::session_seq(&sup.next_seqs, "stalled");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !counter.next.try_lock().is_ok_and(|seq| *seq == 1) {
                assert!(
                    Instant::now() < deadline,
                    "{name}: the seq lock stayed held while the publisher waited for the writer"
                );
                std::thread::yield_now();
            }
            // What the drain does for each worker frame.
            let drained = super::super::publish_with_next_seq(&sup.next_seqs, "stalled", |seq| {
                sink.publish_from_worker("stalled", seq, &Event::ThinkingEnded, 1);
                seq
            });
            assert_eq!(drained, 2, "{name}");
            assert!(
                !publisher.is_finished(),
                "{name}: the save is still stalled"
            );
            release.send(()).unwrap();
            assert!(publisher.join().unwrap(), "{name}: publish was not stored");
            sink.flush();
            let stored: Vec<_> = store
                .replay_from("stalled", 0)
                .into_iter()
                .map(|(seq, _)| seq)
                .collect();
            assert_eq!(stored, [1, 2], "{name}");
        }
    }

    #[test]
    fn dropping_the_sink_stores_queued_publications() {
        use std::time::{Duration, Instant};

        let (sink, store, _rx, _tmp) = channel_sink();
        let release = stall_writer(&sink);
        sink.publish_from_worker("shutdown", 1, &Event::ThinkingStarted, 1);
        let alive = Arc::downgrade(&sink);
        let (dropped, done) = std::sync::mpsc::sync_channel(1);
        let dropper = std::thread::spawn(move || {
            drop(sink);
            dropped.send(()).unwrap();
        });
        // The last strong reference is gone, so the destructor is running.
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive.strong_count() > 0 {
            assert!(Instant::now() < deadline, "the sink was never dropped");
            std::thread::yield_now();
        }
        // Drop may only return once the writer has run what was queued.
        if done.recv_timeout(Duration::from_millis(200)).is_ok() {
            assert_eq!(
                store.highest_seq("shutdown"),
                1,
                "drop returned before the queued save"
            );
        }
        release.send(()).unwrap();
        dropper.join().unwrap();
        assert_eq!(store.highest_seq("shutdown"), 1);
    }

    #[test]
    fn inheritable_reset_takes_only_a_future_previous_reset() {
        let now = crate::time::Timestamp::from_unix_secs(1_800_000_000).expect("now");
        let future = now + crate::time::Duration::hours(2);
        let info = |resets_at| RateLimitInfo {
            status: "usage limit reached".into(),
            resets_at,
            kind: "rate_limit".into(),
        };
        let generic = |at| Some(("rate_limit".to_string(), at));
        let from = |previous: Option<RateLimitInfo>,
                    observed_at_ms: i64,
                    source_window: Option<&str>,
                    kind: &str,
                    now: crate::time::Timestamp| {
            super::inheritable_rate_limit_reset(
                previous.map(|p| {
                    (
                        p,
                        ResetProvenance {
                            observed_at_ms,
                            source_window: source_window.map(str::to_string),
                        },
                    )
                }),
                kind,
                now,
            )
        };
        // Observed just now, unless a case says otherwise.
        let inheritable_rate_limit_reset =
            |previous: Option<RateLimitInfo>, kind: &str, now: crate::time::Timestamp| {
                from(previous, now.as_millis(), None, kind, now).map(|i| (i.window, i.resets_at))
            };
        assert_eq!(
            inheritable_rate_limit_reset(Some(info(Some(future))), "rate_limit", now),
            generic(future)
        );
        assert_eq!(
            inheritable_rate_limit_reset(
                Some(info(Some(now - crate::time::Duration::minutes(1)))),
                "rate_limit",
                now
            ),
            None
        );
        assert_eq!(
            inheritable_rate_limit_reset(Some(info(None)), "rate_limit", now),
            None
        );
        assert_eq!(inheritable_rate_limit_reset(None, "rate_limit", now), None);
        // An unnamed capture's reset is compatible with a later report naming its window; a
        // billing error is compatible with neither.
        let unnamed = RateLimitInfo {
            kind: "rate_limit".into(),
            ..info(Some(future))
        };
        assert_eq!(
            inheritable_rate_limit_reset(Some(unnamed.clone()), "seven_day", now),
            Some(("seven_day".to_string(), future))
        );
        // ...unless a five-hour window cannot reach it: that reset is some longer window's.
        let multi_day = now + crate::time::Duration::days(3);
        let long_unnamed = RateLimitInfo {
            kind: "rate_limit".into(),
            ..info(Some(multi_day))
        };
        assert_eq!(
            inheritable_rate_limit_reset(Some(long_unnamed.clone()), "five_hour", now),
            None
        );
        assert_eq!(
            inheritable_rate_limit_reset(Some(unnamed.clone()), "five_hour", now),
            Some(("five_hour".to_string(), future))
        );
        // The reach is measured from when the reset was observed, so a later look, now
        // within five hours of it, does not make it a five-hour window's.
        let observed_long_ago = (now - crate::time::Duration::days(3)).as_millis();
        let later = multi_day - crate::time::Duration::hours(1);
        assert!(from(
            Some(long_unnamed.clone()),
            observed_long_ago,
            None,
            "five_hour",
            later
        )
        .is_none());
        assert_eq!(
            from(
                Some(long_unnamed.clone()),
                observed_long_ago,
                None,
                "seven_day",
                later
            )
            .map(|i| (i.window, i.resets_at)),
            Some(("seven_day".to_string(), multi_day))
        );
        // The source window is the one the reset was reported for, however often it was copied:
        // a named rejection that took an unnamed reset is still carrying a generic one, and a
        // later rejection copying from it must not take it for that window's own.
        let copied = RateLimitInfo {
            kind: "seven_day".into(),
            ..info(Some(multi_day))
        };
        let source = |previous, source_window: Option<&str>, kind| {
            from(
                Some(previous),
                observed_long_ago,
                source_window,
                kind,
                later,
            )
            .map(|i| (i.window, i.source_window))
        };
        assert_eq!(
            source(long_unnamed.clone(), None, "seven_day"),
            Some(("seven_day".to_string(), "rate_limit".to_string()))
        );
        assert_eq!(
            source(copied.clone(), Some("rate_limit"), "rate_limit"),
            Some(("rate_limit".to_string(), "rate_limit".to_string())),
            "a window-less rejection keeps the source window, not the label it was copied under"
        );
        assert_eq!(
            source(copied.clone(), Some("rate_limit"), "five_hour"),
            None,
            "the five-hour reach is judged on the generic source"
        );
        assert_eq!(
            source(copied, None, "rate_limit"),
            Some(("seven_day".to_string(), "seven_day".to_string())),
            "a reset reported for the weekly window is the weekly window's"
        );
        // The bound is inclusive: five hours exactly is reachable, one second more is not.
        for (secs, expected) in [(5 * 3600, true), (5 * 3600 + 1, false)] {
            let edge = now + crate::time::Duration::seconds(secs);
            let edge_unnamed = RateLimitInfo {
                kind: "rate_limit".into(),
                ..info(Some(edge))
            };
            assert_eq!(
                inheritable_rate_limit_reset(Some(edge_unnamed), "five_hour", now).is_some(),
                expected,
                "reset {secs}s out"
            );
        }
        // An unnamed report keeps the window the reset belonged to.
        let long_weekly = RateLimitInfo {
            kind: "seven_day".into(),
            ..info(Some(multi_day))
        };
        assert_eq!(
            inheritable_rate_limit_reset(Some(long_weekly), "rate_limit", now),
            Some(("seven_day".to_string(), multi_day))
        );
        assert_eq!(
            inheritable_rate_limit_reset(Some(unnamed), "billing_error", now),
            None
        );
        let billing = RateLimitInfo {
            kind: "billing_error".into(),
            ..info(Some(future))
        };
        assert_eq!(
            inheritable_rate_limit_reset(Some(billing), "rate_limit", now),
            None
        );
        // Only a quota window's own report, or one naming no window, takes its reset.
        let weekly = RateLimitInfo {
            kind: "seven_day".into(),
            ..info(Some(future))
        };
        for (kind, want) in [
            ("seven_day", Some(("seven_day".to_string(), future))),
            ("rate_limit", Some(("seven_day".to_string(), future))),
            ("five_hour", None),
            ("billing_error", None),
        ] {
            assert_eq!(
                inheritable_rate_limit_reset(Some(weekly.clone()), kind, now),
                want,
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn channel_sink_inherits_a_missing_rate_limit_reset() {
        let (sink, event_store, _rx, _tmp) = channel_sink();
        let resets_at = crate::time::Timestamp::now() + crate::time::Duration::hours(3);
        let info = |resets_at| RateLimitInfo {
            status: "usage limit reached".into(),
            resets_at,
            kind: "rate_limit".into(),
        };
        sink.publish(
            "s-rl",
            1,
            &Event::RateLimit {
                info: info(Some(resets_at)),
            },
        );
        sink.publish("s-rl", 2, &Event::RateLimit { info: info(None) });

        let stored = event_store.replay_from("s-rl", 1);
        let Some((_, Event::RateLimit { info: stored_info })) = stored.last() else {
            panic!("expected a stored RateLimit at seq 2, got {stored:?}");
        };
        assert_eq!(stored_info.resets_at, Some(resets_at));
    }
}
