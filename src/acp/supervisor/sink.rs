//! Where supervisor events go: the durable event store and the live broadcast.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::broadcast;

use crate::acp::acp_client::FIVE_HOUR_WINDOW_SECS;
use crate::acp::approvals::Nonce;
use crate::acp::event_sender::{AcpEventData, EventMetadata, EventScope};
use crate::acp::event_store::{
    AttachmentBlob, CheckpointWrite, EventStore, RecordDisposition, ResetProvenance,
    UnresolvedBackgroundAgentLaunch,
};
use crate::acp::state::{BackgroundTaskLaunch, Event, RateLimitInfo, SubagentRecord};

/// Destination for published events; test sinks override only what they observe.
pub trait BroadcastSink: Send + Sync + 'static {
    fn publish(&self, session_id: &str, seq: u64, data: &AcpEventData);
    /// A sink without an actual durable store cannot certify persistence.
    fn publish_persisted(&self, session_id: &str, seq: u64, data: &AcpEventData) -> bool {
        self.publish(session_id, seq, data);
        false
    }
    /// Queue owned host DATA; allocation and persistence share the writer order.
    fn queue_persisted(
        &self,
        session_id: &str,
        next_seqs: Arc<super::SeqMap>,
        data: AcpEventData,
        expected_seq: Option<u64>,
    ) -> Persisted {
        let seq = super::with_session_sequence(&next_seqs, session_id, |_slot, current| {
            if expected_seq.is_some_and(|expected| expected != *current) {
                return None;
            }
            *current = current.saturating_add(1);
            Some(*current)
        });
        Persisted(Receipt::Ready(
            seq.map(|seq| (seq, self.publish_persisted(session_id, seq, &data))),
        ))
    }

    /// Keep a summary on the history whose producer order it acquired.
    fn queue_summary_in_life(
        &self,
        session_id: &str,
        counter: Arc<super::SeqCounter>,
        event: Event,
    ) -> Persisted {
        Persisted(Receipt::Ready(counter.allocate_if_live().map(|seq| {
            (
                seq,
                self.publish_persisted(session_id, seq, &AcpEventData::from_host(event)),
            )
        })))
    }

    /// Store the prompt and its attachments in the same publication order.
    fn queue_prompt(
        &self,
        session_id: &str,
        next_seqs: Arc<super::SeqMap>,
        attachments: &[AttachmentBlob],
        data: AcpEventData,
    ) -> Persisted {
        let seq = super::with_publication_seq(&next_seqs, session_id, |seq| seq);
        let stored = attachments
            .iter()
            .all(|blob| self.record_attachment(session_id, seq, blob))
            && self.publish_persisted(session_id, seq, &data);
        Persisted(Receipt::Ready(Some((seq, stored))))
    }

    /// Queue a single nonwaiting authority check and append. Queue saturation
    /// backpressures the submitting session without blocking its runtime thread.
    /// `Some` returns the attempt for inline execution when no writer is available.
    fn publish_from_worker(
        &self,
        publication: WorkerPublication,
    ) -> impl Future<Output = Option<WorkerPublication>> + Send
    where
        Self: Sized,
    {
        std::future::ready(Some(publication))
    }

    /// Called only inside ordered completion, returning the actual durable seq and outcome.
    /// A duplicate retains its committed seq; no journal means no replay certification.
    fn publish_replay_from_worker(
        &self,
        session_id: &str,
        seq: u64,
        data: &AcpEventData,
        _generation: u64,
        _native_subject: Option<crate::acp::state::NativeEventSubject>,
        replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
    ) -> (u64, bool) {
        if let Some((_, replay)) = replay {
            replay.reject();
            self.publish(session_id, seq, data);
            (seq, false)
        } else {
            (seq, self.publish_persisted(session_id, seq, data))
        }
    }

    fn establishment_store(&self) -> Option<Arc<EventStore>> {
        None
    }
    /// A launch of the session begins on `account`, so whatever it records replaces its last
    /// start error and a limit it hits is that account's.
    fn launch_started(&self, _session_id: &str, _account: Option<&str>) {}
    /// Delete a removed session's events after every earlier write; with `retired_life`, refuse
    /// later publications from that counter life. `checked` reports a failed delete, and
    /// `fresh_conversation` resets the usage baseline because no conversation continues.
    fn delete_session_events(
        &self,
        _session_id: &str,
        _retired_life: Option<u64>,
        _checked: bool,
        _fresh_conversation: bool,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// [`Self::queue_persisted`] from counter `life`, which a purge can retire.
    fn queue_persisted_in_life(
        &self,
        session_id: &str,
        seq: u64,
        event: Event,
        _counter: Arc<super::SeqCounter>,
    ) -> Persisted {
        Persisted(Receipt::Ready(Some((
            seq,
            self.publish_persisted(session_id, seq, &AcpEventData::from_host(event)),
        ))))
    }
    /// A Retry failure is history. The caller holding the exact row and
    /// receipt commits the status and start-error cache, not the listener.
    fn queue_retry_startup(
        &self,
        session_id: &str,
        seq: u64,
        event: Event,
        counter: Arc<super::SeqCounter>,
        claim: crate::acp::startup_claim::StartupErrorClaim,
    ) -> Persisted {
        let stored = claim.id == session_id
            && claim.delivery_owner().is_some_and(|_owner| {
                !counter.retired.load(std::sync::atomic::Ordering::Acquire)
                    && counter.last.load(std::sync::atomic::Ordering::Acquire) == seq
            });
        let stored =
            stored && self.publish_persisted(session_id, seq, &AcpEventData::from_history(event));
        Persisted(Receipt::Ready(Some((seq, stored))))
    }
    /// Erase durable session projections without resetting the publication counter.
    fn clear_session_events(
        &self,
        _session_id: &str,
        _next_seqs: Arc<super::SeqMap>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("a durable event store is required to clear session events")
    }
    fn unsuccessful_main(
        &self,
        _session_id: &str,
    ) -> anyhow::Result<crate::acp::event_store::ControlKnowledge<bool>> {
        Ok(crate::acp::event_store::ControlKnowledge::Indeterminate)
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
    fn unresolved_background_task_launches(
        &self,
        _session_id: &str,
    ) -> anyhow::Result<Vec<BackgroundTaskLaunch>> {
        anyhow::bail!("a durable event store is required to restore resource tracking")
    }
    /// Subagents whose latest snapshot on disk is still working.
    fn open_subagents(&self, _session_id: &str) -> Vec<SubagentRecord> {
        Vec::new()
    }
    fn logged_subagent_ids(&self, _session_id: &str) -> std::collections::HashSet<String> {
        Default::default()
    }
    /// The same rows, carrying `output_file` so `Supervisor::attach` can
    /// resume tailing a sub-agent that survived a daemon restart.
    fn unresolved_background_agent_launches(
        &self,
        _session_id: &str,
    ) -> anyhow::Result<Vec<UnresolvedBackgroundAgentLaunch>> {
        anyhow::bail!("a durable event store is required to restore resource tracking")
    }
    /// Persist a prompt attachment keyed to its `UserPromptSent` seq.
    fn record_attachment(&self, _session_id: &str, _seq: u64, _blob: &AttachmentBlob) -> bool {
        false
    }
    fn delete_attachments_for_seq(&self, _session_id: &str, _seq: u64) {}
}

/// The actual allocated seq and durable result; `None` is a refused conditional publication.
#[must_use = "wait for the store, or say why the outcome is not needed"]
pub struct Persisted(Receipt);

enum Receipt {
    Ready(Option<(u64, bool)>),
    Pending(std::sync::mpsc::Receiver<Option<(u64, bool)>>),
}

impl Persisted {
    pub fn wait(self) -> Option<(u64, bool)> {
        match self.0 {
            Receipt::Ready(stored) => stored,
            Receipt::Pending(wait) => blocking_io(|| wait.recv()).ok().flatten(),
        }
    }
}

/// One writer attempt. It may inspect authority and append, but never wait
/// for authority: any contention goes back to the submitting session.
pub struct WorkerPublication {
    completion: Box<dyn FnOnce() + Send>,
    #[cfg(any(test, debug_assertions))]
    submission: Option<TestSdkSubmission>,
}

impl WorkerPublication {
    pub(super) fn new(completion: impl FnOnce() + Send + 'static) -> Self {
        Self {
            completion: Box::new(completion),
            #[cfg(any(test, debug_assertions))]
            submission: None,
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) fn with_test_submission(mut self, submission: Option<TestSdkSubmission>) -> Self {
        self.submission = submission;
        self
    }

    pub(super) fn run(self) {
        (self.completion)();
    }
}

pub(super) async fn write_worker<S, T>(
    sink: &S,
    attempt: impl FnOnce() -> T + Send + 'static,
    #[cfg(any(test, debug_assertions))] submission: Option<TestSdkSubmission>,
) -> Result<T, tokio::sync::oneshot::error::RecvError>
where
    S: BroadcastSink,
    T: Send + 'static,
{
    let (done, completion) = tokio::sync::oneshot::channel();
    let publication = WorkerPublication::new(move || {
        _ = done.send(attempt());
    });
    #[cfg(any(test, debug_assertions))]
    let publication = publication.with_test_submission(submission);
    if let Some(publication) = sink.publish_from_worker(publication).await {
        blocking_io(|| publication.run());
    }
    completion.await
}

/// A multi-event write cannot fall back inline: another publisher could overtake it.
pub(super) async fn write_ordered_worker<S, T>(
    sink: &S,
    attempt: impl FnOnce() -> T + Send + 'static,
) -> Option<T>
where
    S: BroadcastSink,
    T: Send + 'static,
{
    let (done, completion) = tokio::sync::oneshot::channel();
    let publication = WorkerPublication::new(move || {
        drop(done.send(attempt()));
    });
    if sink.publish_from_worker(publication).await.is_some() {
        return None;
    }
    completion.await.ok()
}

#[cfg(any(test, debug_assertions))]
#[derive(PartialEq, Eq)]
pub(super) struct TestSdkSubmission {
    session_id: String,
    correlation: crate::acp::establishment::NativeOperationCorrelation,
    origin: crate::acp::state::NativeEventOrigin,
}

#[cfg(any(test, debug_assertions))]
impl TestSdkSubmission {
    pub(super) fn from_data(session_id: &str, data: &AcpEventData) -> Option<Self> {
        if data.metadata.scope != crate::acp::event_sender::EventScope::OperationCurrent
            || !matches!(data.event.as_ref(), crate::acp::state::Event::Stopped { reason, .. } if reason == "prompt_complete")
        {
            return None;
        }
        Some(Self {
            session_id: session_id.to_owned(),
            correlation: data.metadata.operation.as_ref()?.correlation,
            origin: data.metadata.native_origin?,
        })
    }
}

#[cfg(any(test, debug_assertions))]
struct TestSubmissionProbe {
    expected: TestSdkSubmission,
    submitted: tokio::sync::oneshot::Sender<()>,
}

/// Bound the shared writer queue. Each drain separately bounds socket read-ahead
/// while awaiting its ordered completion.
const WRITE_QUEUE_CAPACITY: usize = 4096;

/// The production sink: persist to the event store, fold the control cache,
/// then broadcast, in seq order on one writer thread.
pub struct ChannelSink {
    persister: Arc<Persister>,
    jobs: Option<tokio::sync::mpsc::Sender<Job>>,
    writer: Option<std::thread::JoinHandle<()>>,
    #[cfg(any(test, debug_assertions))]
    topic_deletes: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, debug_assertions))]
    flushes: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, debug_assertions))]
    submission_probe: std::sync::Mutex<Option<TestSubmissionProbe>>,
}

struct Persister {
    tx: broadcast::Sender<crate::acp::protocol::AcpBroadcastFrame>,
    event_store: Arc<EventStore>,
    /// The highest counter life each purged session retired. Also the fence: a publication from a
    /// counter life holds it from its check through its store, and a topic delete from the delete
    /// through retiring the life, so the two never interleave, on the writer or inline.
    retired_lives: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// The account each session's latest launch runs on, stamped on the `RateLimit`s it records.
    launch_accounts: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Latest ACP cumulative usage per session, kept apart from the shared live
    /// cache so a plugin's per-turn rows are never read as ACP totals.
    acp_usage:
        std::sync::Mutex<std::collections::HashMap<String, crate::process::usage::AgentUsage>>,
    /// Usage fields reported in the current turn, cleared after its Stopped so a
    /// later stop without a fresh report does not count a zero-cost turn.
    turn_usage:
        std::sync::Mutex<std::collections::HashMap<String, crate::process::usage::ReportedUsage>>,
    /// Runs transcript rung builds off the writer thread; none outside a runtime.
    runtime: Option<tokio::runtime::Handle>,
}

struct Publication {
    session_id: String,
    next_seqs: Arc<super::SeqMap>,
    expected_seq: Option<u64>,
    data: AcpEventData,
    attachments: Vec<AttachmentBlob>,
    persisted: std::sync::mpsc::SyncSender<Option<(u64, bool)>>,
}

struct ClearJournal {
    session_id: String,
    next_seqs: Arc<super::SeqMap>,
    expected: Arc<super::SeqCounter>,
    done: std::sync::mpsc::SyncSender<anyhow::Result<()>>,
}

enum Job {
    Publish(Box<Publication>),
    Summary {
        session_id: String,
        counter: Arc<super::SeqCounter>,
        data: Box<AcpEventData>,
        done: std::sync::mpsc::SyncSender<Option<(u64, bool)>>,
    },
    Worker(WorkerPublication),
    Clear(ClearJournal),
    Flush(std::sync::mpsc::SyncSender<()>),
    DeleteTopic {
        session_id: String,
        retired_life: Option<u64>,
        checked: bool,
        fresh_conversation: bool,
        done: std::sync::mpsc::SyncSender<anyhow::Result<()>>,
    },
    Startup {
        session_id: String,
        seq: u64,
        event: Box<AcpEventData>,
        counter: Arc<super::SeqCounter>,
        claim: Option<crate::acp::startup_claim::StartupErrorClaim>,
        done: std::sync::mpsc::SyncSender<Option<(u64, bool)>>,
    },
    #[cfg(any(test, debug_assertions))]
    Test(Box<dyn FnOnce() + Send>),
}

impl ChannelSink {
    pub fn new(
        tx: broadcast::Sender<crate::acp::protocol::AcpBroadcastFrame>,
        event_store: Arc<EventStore>,
    ) -> Self {
        let persister = Arc::new(Persister {
            tx,
            event_store,
            retired_lives: Default::default(),
            launch_accounts: Default::default(),
            acp_usage: Default::default(),
            turn_usage: Default::default(),
            runtime: tokio::runtime::Handle::try_current().ok(),
        });
        let (jobs, mut queue) = tokio::sync::mpsc::channel(WRITE_QUEUE_CAPACITY);
        let worker = Arc::clone(&persister);
        let writer = std::thread::Builder::new()
            .name("acp-event-writer".into())
            .spawn(move || {
                while let Some(job) = queue.blocking_recv() {
                    // The job moves into the guarded call, so keep what names its gap.
                    let publication = match &job {
                        Job::Publish(p) => Some(p.session_id.clone()),
                        Job::Summary { session_id, .. } => Some(session_id.clone()),
                        _ => None,
                    };
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(job)))
                        .is_err()
                    {
                        tracing::error!(target: "acp.event_store", session_id = publication, "event writer job panicked; publication may be incomplete, continuing queued jobs");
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
            #[cfg(any(test, debug_assertions))]
            flushes: Default::default(),
            #[cfg(any(test, debug_assertions))]
            submission_probe: Default::default(),
        }
    }

    #[cfg(any(test, debug_assertions))]
    fn notify_submission(&self, submission: Option<TestSdkSubmission>) {
        let Some(submission) = submission else {
            return;
        };
        let notify = {
            let mut probe = self.submission_probe.lock().unwrap();
            if probe
                .as_ref()
                .is_some_and(|probe| probe.expected == submission)
            {
                probe.take().map(|probe| probe.submitted)
            } else {
                None
            }
        };
        if let Some(notify) = notify {
            _ = notify.send(());
        }
    }

    /// Queue `job` behind earlier publications; run it inline if the writer is gone.
    fn submit(&self, job: Job) {
        use tokio::sync::mpsc::error::TrySendError;
        if self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.thread().id() == std::thread::current().id())
        {
            return self.persister.run(job);
        }
        let Some(jobs) = &self.jobs else {
            return self.persister.run(job);
        };
        let job = match jobs.try_send(job) {
            Ok(()) => return,
            Err(TrySendError::Closed(job)) => job,
            Err(TrySendError::Full(job)) => {
                tracing::warn!(target: "acp.event_store", "event write queue full; waiting for the writer");
                let send = || jobs.blocking_send(job).err().map(|error| error.0);
                let unsent = match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor())
                {
                    Ok(tokio::runtime::RuntimeFlavor::CurrentThread) => {
                        // This synchronous host API also runs in current-thread tests.
                        std::thread::scope(|scope| scope.spawn(send).join().unwrap())
                    }
                    _ => blocking_io(send),
                };
                match unsent {
                    Some(job) => job,
                    None => return,
                }
            }
        };
        self.persister.run(job);
    }

    /// Wait until every earlier publication is stored and broadcast.
    pub(super) fn flush(&self) {
        #[cfg(any(test, debug_assertions))]
        self.flushes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Flush(done));
        if blocking_io(|| wait.recv()).is_err() {
            tracing::warn!(target: "acp.event_store", "event writer closed before flushing");
        }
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
    /// Probe after both the writer barrier and this session's earlier SDK work.
    pub async fn has_in_flight_turn(
        &self,
        session_id: &str,
    ) -> anyhow::Result<crate::acp::event_store::ControlKnowledge<bool>> {
        self.flush_session_events(session_id).await?;
        let sink = Arc::clone(&self.sink);
        let id = session_id.to_owned();
        tokio::task::spawn_blocking(move || sink.store().has_in_flight_turn(&id)).await?
    }

    /// A gated SDK item may be between writer attempts. Wait only for this
    /// session's captured completion, not for authority waits on other drains.
    pub async fn flush_session_events(&self, id: &str) -> Result<(), tokio::task::JoinError> {
        let lease = super::lock_recover(&self.lifecycle).current_lease(id);
        let pending = async {
            if let Some(lease) = lease {
                lease.retirement().wait_for_pending_publication().await;
            }
            Ok(())
        };
        let sink = Arc::clone(&self.sink);
        let flush = async { tokio::task::spawn_blocking(move || sink.flush()).await };
        // Register with this drain before handing the barrier to the writer.
        tokio::try_join!(biased; pending, flush)?;
        Ok(())
    }

    pub fn session_publication_pending(&self, id: &str) -> bool {
        super::try_lock_recover(&self.lifecycle).is_none_or(|lifecycle| {
            lifecycle
                .current_lease(id)
                .is_some_and(|lease| lease.retirement().publication_pending())
        })
    }

    /// Wait until every earlier writer job has completed. This does not wait
    /// for SDK items that are still acquiring authority to publish.
    pub fn flush_events(&self) {
        self.sink.flush();
    }

    /// Queue a gate or fault for deterministic writer tests.
    #[cfg(any(test, debug_assertions))]
    pub fn test_run_on_writer(&self, run: impl FnOnce() + Send + 'static) {
        self.sink.submit(Job::Test(Box::new(run)));
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_observe_stopped_submission(
        &self,
        session_id: &str,
        correlation: crate::acp::establishment::NativeOperationCorrelation,
        origin: crate::acp::state::NativeEventOrigin,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (submitted, received) = tokio::sync::oneshot::channel();
        let mut probe = self.sink.submission_probe.lock().unwrap();
        assert!(probe.is_none(), "one submission probe per sink");
        *probe = Some(TestSubmissionProbe {
            expected: TestSdkSubmission {
                session_id: session_id.to_owned(),
                correlation,
                origin,
            },
            submitted,
        });
        received
    }

    /// Flushes requested so far, so a test can tell a reader is waiting on the writer.
    #[cfg(any(test, debug_assertions))]
    pub fn test_flushes(&self) -> usize {
        self.sink.flushes.load(std::sync::atomic::Ordering::SeqCst)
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
            if writer.thread().id() != std::thread::current().id() && writer.join().is_err() {
                tracing::warn!(target: "acp.event_store", "event writer panicked before shutting down");
            }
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
    fn publish(&self, session_id: &str, seq: u64, data: &AcpEventData) {
        _ = self.publish_persisted(session_id, seq, data);
    }

    async fn publish_from_worker(
        &self,
        publication: WorkerPublication,
    ) -> Option<WorkerPublication> {
        #[cfg(any(test, debug_assertions))]
        let (publication, submission) = {
            let mut publication = publication;
            let submission = publication.submission.take();
            (publication, submission)
        };
        if self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.thread().id() == std::thread::current().id())
        {
            return Some(publication);
        }
        let Some(jobs) = &self.jobs else {
            return Some(publication);
        };
        match jobs.reserve().await {
            Ok(permit) => {
                permit.send(Job::Worker(publication));
                #[cfg(any(test, debug_assertions))]
                self.notify_submission(submission);
                None
            }
            Err(_) => Some(publication),
        }
    }

    fn publish_replay_from_worker(
        &self,
        session_id: &str,
        seq: u64,
        data: &AcpEventData,
        generation: u64,
        native_subject: Option<crate::acp::state::NativeEventSubject>,
        replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
    ) -> (u64, bool) {
        self.persister.publish_tagged(
            session_id,
            seq,
            data,
            Some(generation),
            native_subject,
            replay,
        )
    }

    fn establishment_store(&self) -> Option<Arc<EventStore>> {
        Some(Arc::clone(&self.persister.event_store))
    }

    /// Flushes first, so a queued error from the previous launch cannot land after this.
    fn launch_started(&self, session_id: &str, account: Option<&str>) {
        self.flush();
        self.persister
            .event_store
            .control_cache()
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
        fresh_conversation: bool,
    ) -> anyhow::Result<()> {
        #[cfg(any(test, debug_assertions))]
        self.topic_deletes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::DeleteTopic {
            session_id: session_id.to_string(),
            retired_life,
            checked,
            fresh_conversation,
            done,
        });
        blocking_io(|| wait.recv()).unwrap_or_else(|_| Err(anyhow::anyhow!("event writer stopped")))
    }

    fn queue_summary_in_life(
        &self,
        session_id: &str,
        counter: Arc<super::SeqCounter>,
        event: Event,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Summary {
            session_id: session_id.to_owned(),
            counter,
            data: Box::new(AcpEventData::from_host(event)),
            done,
        });
        Persisted(Receipt::Pending(wait))
    }

    fn queue_persisted_in_life(
        &self,
        session_id: &str,
        seq: u64,
        event: Event,
        counter: Arc<super::SeqCounter>,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Startup {
            session_id: session_id.to_owned(),
            seq,
            event: Box::new(AcpEventData::from_host(event)),
            counter,
            claim: None,
            done,
        });
        Persisted(Receipt::Pending(wait))
    }

    fn queue_retry_startup(
        &self,
        session_id: &str,
        seq: u64,
        event: Event,
        counter: Arc<super::SeqCounter>,
        claim: crate::acp::startup_claim::StartupErrorClaim,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Startup {
            session_id: session_id.to_owned(),
            seq,
            event: Box::new(AcpEventData::from_history(event)),
            counter,
            claim: Some(claim),
            done,
        });
        Persisted(Receipt::Pending(wait))
    }

    fn clear_session_events(
        &self,
        session_id: &str,
        next_seqs: Arc<super::SeqMap>,
    ) -> anyhow::Result<()> {
        let expected = super::sequence_slot(&next_seqs, session_id);
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Clear(ClearJournal {
            session_id: session_id.to_owned(),
            next_seqs,
            expected,
            done,
        }));
        blocking_io(|| wait.recv())
            .map_err(|_| anyhow::anyhow!("event writer ended before clearing the journal"))?
    }

    fn unsuccessful_main(
        &self,
        session_id: &str,
    ) -> anyhow::Result<crate::acp::event_store::ControlKnowledge<bool>> {
        self.flushed_store()
            .has_unsuccessful_main_outcome(session_id)
    }

    fn publish_persisted(&self, session_id: &str, seq: u64, data: &AcpEventData) -> bool {
        self.persister
            .publish_tagged(session_id, seq, data, None, None, None)
            .1
    }

    fn queue_persisted(
        &self,
        session_id: &str,
        next_seqs: Arc<super::SeqMap>,
        data: AcpEventData,
        expected_seq: Option<u64>,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Publish(Box::new(Publication {
            session_id: session_id.to_owned(),
            next_seqs,
            expected_seq,
            data,
            attachments: Vec::new(),
            persisted: done,
        })));
        Persisted(Receipt::Pending(wait))
    }

    fn queue_prompt(
        &self,
        session_id: &str,
        next_seqs: Arc<super::SeqMap>,
        attachments: &[AttachmentBlob],
        data: AcpEventData,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Publish(Box::new(Publication {
            session_id: session_id.to_owned(),
            next_seqs,
            expected_seq: None,
            data,
            attachments: attachments.to_vec(),
            persisted: done,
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

    fn unresolved_background_task_launches(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<BackgroundTaskLaunch>> {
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
    ) -> anyhow::Result<Vec<UnresolvedBackgroundAgentLaunch>> {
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
    observed_at_ms: i64,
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
        observed_at_ms: provenance.observed_at_ms,
        source_window,
    })
}

/// Usage follows current events and the original qualified completion an
/// adopted turn publishes after reattach, but never a replayed history event.
fn observes_usage(metadata: &EventMetadata, event: &Event, replaying: bool) -> bool {
    matches!(
        metadata.scope,
        EventScope::SessionCurrent | EventScope::OperationCurrent
    ) || (!replaying
        && metadata.scope == EventScope::HistoryOnly
        && metadata.native_origin.is_some()
        && metadata
            .operation
            .as_ref()
            .is_some_and(|operation| operation.outcome.is_some())
        && matches!(event, Event::Stopped { .. }))
}

impl Persister {
    fn bind_pending_publication(&self, session_id: &str, seq: u64, data: &AcpEventData) {
        let Some(publication) = &data.pending_request else {
            return;
        };
        if !Arc::ptr_eq(publication.event(), &data.event) || publication.metadata() != data.metadata
        {
            return;
        }
        publication.mark_published(seq);
        if publication.is_original() {
            self.event_store
                .control_cache()
                .bind_original_responders(session_id, publication.responders());
        }
    }

    fn run(&self, job: Job) {
        match job {
            Job::Publish(publication) => {
                let Publication {
                    session_id,
                    next_seqs,
                    expected_seq,
                    data,
                    attachments,
                    persisted,
                } = *publication;
                let candidate =
                    super::with_session_sequence(&next_seqs, &session_id, |slot, current| {
                        if expected_seq.is_some_and(|expected| expected != *current) {
                            return None;
                        }
                        *current = current.saturating_add(1);
                        Some((Arc::clone(slot), *current))
                    });
                let outcome = candidate.map(|(slot, seq)| {
                    let outcome = if attachments
                        .iter()
                        .all(|blob| self.event_store.record_attachment(&session_id, seq, blob))
                    {
                        self.publish_tagged(&session_id, seq, &data, None, None, None)
                    } else {
                        (seq, false)
                    };
                    if outcome.1 && outcome.0 < seq {
                        slot.rollback(seq);
                    }
                    outcome
                });
                _ = persisted.send(outcome);
            }
            Job::Summary {
                session_id,
                counter,
                data,
                done,
            } => {
                // Allocate in writer order. Release the sequence lock before
                // fencing the store against an inline purge or journal clear.
                let outcome = counter.allocate_if_live().and_then(|seq| {
                    let retired = lock_retired(&self.retired_lives);
                    if counter.retired.load(std::sync::atomic::Ordering::Acquire)
                        || retired
                            .get(&session_id)
                            .is_some_and(|&last| counter.life <= last)
                    {
                        return None;
                    }
                    let result = self.publish_tagged(&session_id, seq, &data, None, None, None);
                    drop(retired);
                    if result.1 && result.0 < seq {
                        counter.rollback(seq);
                    }
                    Some(result)
                });
                _ = done.send(outcome);
            }
            Job::Worker(publication) => publication.run(),
            Job::Clear(clear) => {
                let ClearJournal {
                    session_id,
                    next_seqs,
                    expected,
                    done,
                } = clear;
                let result = (|| -> anyhow::Result<()> {
                    let _fence = lock_retired(&self.retired_lives);
                    let current = super::lock_recover(&next_seqs).get(&session_id).cloned();
                    anyhow::ensure!(
                        current
                            .as_ref()
                            .is_some_and(|slot| Arc::ptr_eq(slot, &expected))
                            && !expected.retired.load(std::sync::atomic::Ordering::Acquire),
                        "journal publication namespace changed before clear"
                    );
                    // The journal restarts its sequence, so usage rows need a new
                    // generation key before the sequence is released. The same
                    // native conversation can replay on return to structured view,
                    // so keep its cumulative baseline. If the generation cannot
                    // advance, fail the clear instead of reusing old turn keys.
                    self.event_store
                        .advance_usage_journal_preserving_baseline(&session_id)
                        .map_err(|error| {
                            anyhow::anyhow!("start a usage journal generation: {error}")
                        })?;
                    // The writer orders clear with every append. No sequence/global lock
                    // survives the durable delete or a writer barrier.
                    self.event_store.delete_session_checked(&session_id)?;
                    self.event_store.control_cache().forget(&session_id);
                    super::lock_recover(&self.launch_accounts).remove(&session_id);
                    self.acp_usage
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&session_id);
                    self.turn_usage
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&session_id);
                    crate::process::usage::forget_cached_usage(&session_id);
                    let _sequence = super::lock_recover(&expected.next);
                    let mut sequences = super::lock_recover(&next_seqs);
                    anyhow::ensure!(
                        sequences
                            .get(&session_id)
                            .is_some_and(|slot| Arc::ptr_eq(slot, &expected)),
                        "journal publication namespace changed during clear"
                    );
                    expected
                        .retired
                        .store(true, std::sync::atomic::Ordering::Release);
                    sequences.remove(&session_id);
                    Ok(())
                })();
                _ = done.send(result);
            }
            Job::Flush(done) => {
                _ = done.send(());
            }
            Job::Startup {
                session_id,
                seq,
                event,
                counter,
                claim,
                done,
            } => {
                let retired = lock_retired(&self.retired_lives);
                // A queued worker can overtake a startup error allocated by the retry owner.
                let stored = if counter.retired.load(std::sync::atomic::Ordering::Acquire)
                    || counter.last.load(std::sync::atomic::Ordering::Acquire) != seq
                    || retired
                        .get(&session_id)
                        .is_some_and(|&last| counter.life <= last)
                {
                    false
                } else {
                    #[cfg(any(test, debug_assertions))]
                    crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                        "{session_id}#accepted"
                    ));
                    let publish = || {
                        self.publish_tagged(&session_id, seq, &event, None, None, None)
                            .1
                    };
                    if let Some(claim) = claim {
                        // Only the original attempt may record a queued failure.
                        // Recheck the atomics here; locking counter.next in the
                        // writer would deadlock a submitter on a full queue.
                        // Linearize the decision to record history here. The owner
                        // lock must be gone before the store or control cache:
                        // a frontier reader acquires these locks the other way.
                        let current = claim.id == session_id
                            && claim.delivery_owner().is_some_and(|_owner| {
                                !counter.retired.load(std::sync::atomic::Ordering::Acquire)
                                    && counter.last.load(std::sync::atomic::Ordering::Acquire)
                                        == seq
                            });
                        current && publish()
                    } else {
                        publish()
                    }
                };
                drop(retired);
                _ = done.send(Some((seq, stored)));
            }
            Job::DeleteTopic {
                session_id,
                retired_life,
                checked,
                fresh_conversation,
                done,
            } => {
                let mut retired = lock_retired(&self.retired_lives);
                let prepared = if fresh_conversation {
                    self.event_store.advance_usage_journal(&session_id)
                } else {
                    self.event_store
                        .advance_usage_journal_preserving_baseline(&session_id)
                };
                let deleted = match prepared {
                    Ok(_) => {
                        if checked {
                            self.event_store.delete_session_checked(&session_id)
                        } else {
                            self.event_store.delete_session(&session_id);
                            Ok(())
                        }
                    }
                    Err(error) => Err(anyhow::anyhow!("start a usage journal generation: {error}")),
                };
                self.event_store.control_cache().forget(&session_id);
                super::lock_recover(&self.launch_accounts).remove(&session_id);
                self.acp_usage
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&session_id);
                self.turn_usage
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&session_id);
                crate::process::usage::forget_cached_usage(&session_id);
                // Retired even when the delete failed: the counter is already forgotten.
                if let Some(life) = retired_life {
                    let entry = retired.entry(session_id).or_default();
                    *entry = (*entry).max(life);
                }
                drop(retired);
                _ = done.send(deleted);
            }
            #[cfg(any(test, debug_assertions))]
            Job::Test(run) => run(),
        }
    }

    fn flush_usage_pending(&self, session_id: &str) {
        if let Err(error) = self.event_store.flush_usage_pending(session_id) {
            tracing::warn!(target: "acp.event_store", session = %session_id,
                "apply queued usage: {error}");
        }
    }

    /// Keep the ACP usage observation current, and record one usage row when a turn ends.
    fn observe_usage(&self, session_id: &str, seq: u64, event: &Event, at_ms: i64) {
        use crate::process::usage::AgentUsage;
        let to_cost = |c: &crate::acp::state::UsageCost| crate::process::usage::UsageCost {
            amount: c.amount,
            currency: c.currency.clone(),
        };
        self.flush_usage_pending(session_id);
        match event {
            Event::UserPromptSent { .. } => {
                self.turn_usage
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(session_id);
            }
            Event::UsageUpdated { usage } => {
                let fresh_tokens = usage.tokens.unwrap_or_default();
                let event_cost = usage.cost.as_ref().map(to_cost);
                {
                    let mut map = self.acp_usage.lock().unwrap_or_else(|p| p.into_inner());
                    let previous = map.get(session_id).cloned();
                    let old_tokens = previous.as_ref().map(|u| u.tokens).unwrap_or_default();
                    let tokens = if usage.tokens_are_turn {
                        old_tokens.added(&fresh_tokens)
                    } else {
                        old_tokens.merged_with(&fresh_tokens)
                    };
                    let cost = event_cost
                        .clone()
                        .or_else(|| previous.as_ref().and_then(|u| u.cost.clone()));
                    let merged = AgentUsage {
                        tokens,
                        cost: cost.clone(),
                        costs: cost.into_iter().collect(),
                        model: usage
                            .model
                            .clone()
                            .or_else(|| previous.as_ref().and_then(|u| u.model.clone())),
                        as_of: at_ms,
                        source: "acp".into(),
                    };
                    map.insert(session_id.to_owned(), merged);
                }
                let mut turn = self.turn_usage.lock().unwrap_or_else(|p| p.into_inner());
                let mut observation = turn.remove(session_id).unwrap_or_default();
                observation.source = "acp".into();
                observation.as_of = at_ms;
                if let Some(cost) = event_cost {
                    observation.cost = Some(cost);
                }
                if let Some(model) = &usage.model {
                    observation.model = Some(model.clone());
                }
                if let Some(tokens) = usage.tokens {
                    if usage.tokens_are_turn {
                        observation.tokens = tokens;
                        observation.tokens_are_turn = true;
                        observation.models = usage.models.clone();
                    } else if !observation.tokens_are_turn {
                        observation.tokens = observation.tokens.merged_with(&tokens);
                        observation.models = usage.models.clone();
                    }
                }
                turn.insert(session_id.to_owned(), observation);
            }
            Event::SessionCleared | Event::SessionContextReset { .. } => {
                self.acp_usage
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(session_id);
                self.turn_usage
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(session_id);
                crate::process::usage::forget_cached_usage(session_id);
                if let Err(error) = self.event_store.enqueue_acp_usage_reset(session_id) {
                    tracing::warn!(target: "acp.event_store", session = %session_id,
                        "queue usage reset: {error}");
                }
                self.flush_usage_pending(session_id);
            }
            Event::Stopped { .. } => {
                let observation = self
                    .turn_usage
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(session_id);
                let Some(reported) = observation else {
                    return;
                };
                let attribution =
                    crate::acp::event_store::UsageAttribution::from_session(session_id);
                if let Err(error) = self.event_store.enqueue_acp_usage_turn(
                    session_id,
                    seq,
                    &reported,
                    &attribution,
                ) {
                    tracing::warn!(target: "acp.event_store", session = %session_id, seq,
                        "queue usage turn: {error}");
                    return;
                }
                self.flush_usage_pending(session_id);
            }
            _ => {}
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
        let cache = Arc::clone(self.event_store.control_cache());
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
        data: &AcpEventData,
        worker_generation: Option<u64>,
        native_subject: Option<crate::acp::state::NativeEventSubject>,
        replay: Option<(u64, &mut crate::acp::event_store::ReplayCommit)>,
    ) -> (u64, bool) {
        let replaying = replay.is_some();
        let inherited = match data.event.as_ref() {
            Event::RateLimit { info }
                if info.resets_at.is_none()
                    && !replaying
                    && matches!(
                        data.metadata.scope,
                        EventScope::SessionCurrent | EventScope::OperationCurrent
                    ) =>
            {
                let previous = match self
                    .event_store
                    .latest_rate_limit_with_provenance(session_id)
                {
                    Ok(previous) => previous,
                    Err(error) => {
                        tracing::warn!(target: "acp.event_store", session = %session_id,
                            %error, "quota calendar inheritance unavailable");
                        None
                    }
                };
                inheritable_rate_limit_reset(previous, &info.kind, crate::time::Timestamp::now())
                    .map(|inherited| {
                        let event = Arc::new(Event::RateLimit {
                            info: RateLimitInfo {
                                resets_at: Some(inherited.resets_at),
                                kind: inherited.window,
                                ..info.clone()
                            },
                        });
                        (event, inherited.observed_at_ms, inherited.source_window)
                    })
            }
            _ => None,
        };
        let event = inherited.as_ref().map_or(&data.event, |(event, ..)| event);
        let metadata = &data.metadata;
        let native_subject = native_subject.or_else(|| event.native_subject());
        let account = if matches!(event.as_ref(), Event::RateLimit { .. }) {
            super::lock_recover(&self.launch_accounts)
                .get(session_id)
                .cloned()
        } else {
            None
        };
        let (event, persisted, recorded_at) = match blocking_io(|| match replay {
            Some((ordinal, replay)) => self
                .event_store
                .record_replay_stamped(session_id, seq, event, metadata, ordinal, replay),
            None if inherited.is_some() || account.is_some() => self.event_store.record_rate_limit(
                session_id,
                seq,
                event,
                metadata,
                inherited
                    .as_ref()
                    .map(|(_, observed, window)| (*observed, window.as_str())),
                account.as_deref(),
            ),
            None => self
                .event_store
                .record_stamped(session_id, seq, event, metadata),
        }) {
            Ok((RecordDisposition::Existing { seq: stored_seq }, _)) => {
                self.bind_pending_publication(session_id, stored_seq, data);
                self.flush_usage_pending(session_id);
                return (stored_seq, true);
            }
            Ok((RecordDisposition::Inserted, at)) => {
                self.bind_pending_publication(session_id, seq, data);
                (Arc::clone(event), true, Some(at))
            }
            // The publisher retries the handoff marker later.
            Err(e) if matches!(event.as_ref(), Event::PromptHandoffFailed { .. }) => {
                tracing::warn!(target: "acp.event_store", session = %session_id, seq, "failed handoff not stored: {e}");
                return (seq, false);
            }
            Err(e) => {
                tracing::warn!(
                    target: "acp.event_store",
                    session = %session_id,
                    seq,
                    "event store write failed: {e}"
                );
                let failure = Event::SessionNotice {
                    key: Some(format!("event-store-{seq}")),
                    severity: "error".into(),
                    title: "Event storage failed".into(),
                    description: Some(
                        "The event could not be saved; the native session was not replaced.".into(),
                    ),
                };
                (Arc::new(failure), false, None)
            }
        };

        // Fold before broadcasting, in the same seq order the log is written in.
        let sidebar_status = if persisted {
            self.event_store
                .control_cache()
                .apply_if_cached(session_id, seq, &event, metadata)
        } else {
            self.event_store.control_cache().record_failed_observation(
                session_id,
                seq,
                matches!(
                    metadata.scope,
                    EventScope::SessionCurrent | EventScope::OperationCurrent
                )
                .then_some(native_subject)
                .flatten(),
            );
            None
        };
        if metadata.host_action
            || matches!(
                metadata.scope,
                EventScope::SessionCurrent | EventScope::OperationCurrent
            )
        {
            self.event_store
                .control_cache()
                .record_start_error(session_id, &data.event);
        }
        if persisted && observes_usage(metadata, &event, replaying) {
            let at_ms = recorded_at
                .map(|at| at.as_millis())
                .unwrap_or_else(|| crate::time::Timestamp::now().as_millis());
            self.observe_usage(session_id, seq, &event, at_ms);
        }
        let failure_metadata = EventMetadata::history();
        let mut frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
            session_id.to_owned(),
            seq,
            event,
            if persisted {
                metadata
            } else {
                &failure_metadata
            },
            worker_generation,
            if persisted { native_subject } else { None },
            sidebar_status,
        );
        frame.recorded_at = recorded_at;
        _ = self.tx.send(frame);
        if persisted {
            self.checkpoint(session_id, seq);
        }
        (seq, persisted)
    }
    fn checkpoint(&self, session_id: &str, seq: u64) {
        if let Some(due) = self
            .event_store
            .control_cache()
            .take_due_checkpoint(session_id)
        {
            let written = due.gate.write(|| {
                blocking_io(|| {
                    self.event_store.write_checkpoint(
                        session_id,
                        due.last_seq,
                        due.sidebar_status,
                        &due.state_json,
                    )
                })
            });
            // The next event's checkpoint is newer, so the store
            // takes it. A failing store waits for the next due one.
            if written == Some(CheckpointWrite::Refused) {
                self.event_store
                    .control_cache()
                    .rearm_checkpoint(session_id, &due);
            }
        }
        self.submit_transcript_rung(session_id, seq);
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
        assert!(sink.publish_persisted("s-1", 1, &AcpEventData::from_host(prompt("go"))));
        let frame = rx.try_recv().unwrap();
        let page = store.replay_page("s-1", 0, None).unwrap();
        assert_eq!(frame.recorded_at, page.recorded_at.get(&1).copied());
        assert!(frame.recorded_at.is_some());
    }

    #[test]
    fn a_failed_handoff_the_store_refuses_shows_clients_no_error() {
        use crate::acp::state::test_support::{handoff_failed, prompt};
        let (sink, store, mut rx, _tmp) = channel_sink();
        assert!(sink.publish_persisted("s-1", 1, &AcpEventData::from_host(prompt("go"))));
        rx.try_recv().unwrap();
        let marker = AcpEventData::from_host(handoff_failed(1));
        store.test_set_writes_failing(true);
        assert!(!sink.publish_persisted("s-1", 2, &marker));
        assert!(rx.try_recv().is_err());
        assert!(!sink.publish_persisted("s-1", 3, &AcpEventData::from_host(prompt("next"))));
        let frame = rx.try_recv().unwrap();
        assert!(matches!(*frame.event, Event::SessionNotice { .. }));

        store.test_set_writes_failing(false);
        assert!(sink.publish_persisted("s-1", 4, &marker));
        let later = store.handoffs_after("s-1", 1, &["user-seq-1"]).unwrap();
        assert!(matches!(
            later.as_slice(),
            [(stored, Some(_))] if stored.seq == 4
                && matches!(
                    stored.event.as_ref(),
                    Event::PromptHandoffFailed { row_id, failure }
                        if row_id == "user-seq-1" && failure.attempt == 1
                            && failure.outcome == crate::acp::state::PromptHandoffOutcome::Refused
                )
        ));
    }

    #[tokio::test]
    async fn drain_stores_worker_events_when_the_writer_could_not_start() {
        let (mut sink, store, _rx, _tmp) = channel_sink();
        Arc::get_mut(&mut sink).unwrap().jobs = None;
        let inline = Arc::clone(&sink);
        let publication = WorkerPublication::new(move || {
            let data = AcpEventData::from_history(Event::ThinkingStarted);
            assert_eq!(
                inline.publish_replay_from_worker("s-1", 1, &data, 7, None, None),
                (1, true)
            );
        });
        sink.publish_from_worker(publication)
            .await
            .expect("inline completion")
            .run();
        assert!(
            matches!(store.replay_from("s-1",0).unwrap().as_slice(), [stored] if matches!(stored.event.as_ref(),Event::ThinkingStarted))
        );
    }
    /// The writer starts a transcript rung build at each interval and moves on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_writer_builds_a_transcript_rung_each_interval() {
        use crate::acp::control_cache::{ControlStateCache, CHECKPOINT_INTERVAL};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Arc::new(
            EventStore::open(
                &tmp.path().join("acp.db"),
                0,
                Arc::new(ControlStateCache::new()),
            )
            .unwrap(),
        );
        let (tx, _rx) = broadcast::channel(16);
        let sink = ChannelSink::new(tx, store.clone());
        for seq in 1..=CHECKPOINT_INTERVAL {
            sink.publish(
                "s-1",
                seq,
                &AcpEventData::from_host(crate::acp::state::test_support::chunk("x")),
            );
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
        sink.store()
            .control_cache()
            .get_or_hydrate("s-1", || Ok(Default::default()))
            .unwrap();
        assert!(sink.publish_persisted("s-1", 1, &AcpEventData::from_host(prompt("go"))));
        assert!(store.load_checkpoint("s-1").is_none());
        assert!(sink.publish_persisted("s-1", 2, &AcpEventData::from_host(stopped("end_turn"))));
        sink.flush();
        assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 2);
    }

    #[test]
    fn a_failed_checkpoint_write_waits_for_the_next_due_checkpoint() {
        use crate::acp::state::test_support::{prompt, stopped};
        let (sink, store, _rx, _tmp) = channel_sink();
        sink.store()
            .control_cache()
            .get_or_hydrate("s-1", || Ok(Default::default()))
            .unwrap();
        let rename = |from: &str, to: &str| {
            store
                .hold_writer()
                .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .unwrap()
        };
        rename("acp_control_checkpoint", "parked_checkpoint");
        assert!(sink.publish_persisted("s-1", 1, &AcpEventData::from_host(stopped("end_turn"))));
        sink.flush();
        rename("parked_checkpoint", "acp_control_checkpoint");
        assert!(store.load_checkpoint("s-1").is_none());
        // A failing store is not retried on every event.
        assert!(sink.publish_persisted("s-1", 2, &AcpEventData::from_host(prompt("go"))));
        sink.flush();
        assert!(store.load_checkpoint("s-1").is_none());
        assert!(sink.publish_persisted("s-1", 3, &AcpEventData::from_host(stopped("end_turn"))));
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
        sink.publish_persisted(
            "s-1",
            1,
            &AcpEventData::from_host(Event::IncompatibleAgent { detail }),
        );
        sink.publish_persisted(
            "s-1",
            2,
            &AcpEventData::from_host(Event::startup_error("launch failed")),
        );
        let start_error = || sink.store().control_cache().start_error("s-1");
        assert_eq!(start_error(), Some(rich.clone()));

        // A Retry that rolls back before recording anything still reports the diagnosis.
        sink.launch_started("s-1", None);
        assert_eq!(start_error(), Some(rich));
        sink.publish_persisted(
            "s-1",
            3,
            &AcpEventData::from_host(Event::startup_error("node missing")),
        );
        assert_eq!(
            start_error().map(|e| (e.kind, e.message)),
            Some(("startup_failed".into(), "node missing".into()))
        );

        // A launch that starts retires it, so a later failure doesn't report it.
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "a".into(),
            connection_ready: true,
            native_subject: None,
        };
        sink.publish_persisted("s-1", 4, &AcpEventData::from_host(assigned));
        assert_eq!(start_error(), None);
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
        let counter = Arc::new(super::super::SeqCounter::starting_at(1));
        let life = counter.life;
        let (gate, entered) = BlockingGate::arm(&format!("{id}#accepted"));
        let publisher = {
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || {
                sink.queue_persisted_in_life(id, 1, Event::ThinkingStarted, counter)
                    .wait()
            })
        };
        entered
            .blocking_recv()
            .expect("the publication parks after its check");
        let contended = FENCE_CONTENDED.load(SeqCst);
        let purge = {
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || sink.delete_session_events(id, Some(life), false, false))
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
        assert_eq!(
            store.highest_seq(id).unwrap(),
            0,
            "the purged topic stays empty"
        );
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
            let persister = Arc::clone(&sink.persister);
            let publication = WorkerPublication::new(move || {
                assert!(
                    persister
                        .publish_tagged(
                            "writer-panic",
                            seq,
                            &AcpEventData::from_history(Event::ThinkingStarted),
                            Some(7),
                            None,
                            None
                        )
                        .1
                );
            });
            sink.submit(Job::Worker(publication));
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
            .expect("read retained events")
            .into_iter()
            .map(|stored| stored.seq)
            .collect();
        assert_eq!(seqs, [1, 2]);
        for seq in 1..=2 {
            let frame = rx.try_recv().unwrap();
            assert_eq!(frame.seq, seq);
            assert_eq!(frame.worker_generation, Some(7));
        }
        assert!(sink.publish_persisted(
            "writer-panic",
            3,
            &AcpEventData::from_history(Event::ThinkingStarted)
        ));
        assert_eq!(store.highest_seq("writer-panic").unwrap(), 3);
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn detach_persists_the_dequeued_event_when_the_writer_is_full() {
        use crate::acp::event_sender::SdkEvent;
        use std::time::Duration;

        let (_home, _temp) = super::super::test_support::isolate_home();
        let (sink, store, _rx, _tmp) = channel_sink();
        let supervisor = super::super::Supervisor::new(Arc::clone(&sink));
        let id = "detach-full-writer";
        let lease = supervisor.test_install_stdio(id).await;

        let release = stall_writer(&sink);
        let jobs = sink.jobs.as_ref().unwrap();
        for _ in 0..WRITE_QUEUE_CAPACITY {
            assert!(jobs.try_send(Job::Test(Box::new(|| {}))).is_ok());
        }
        let (send, receive) = tokio::sync::mpsc::channel(1);
        let drain = supervisor.start_drain_task(id.into(), lease.clone(), receive, None);
        supervisor
            .workers
            .lock()
            .await
            .get_mut(id)
            .unwrap()
            .drain_task = drain;
        for text in ["received", "not received"] {
            let item = SdkEvent::Data(AcpEventData::from_history(Event::AgentMessageChunk {
                text: text.into(),
                message_id: None,
            }));
            tokio::time::timeout(Duration::from_secs(5), send.send(item))
                .await
                .expect("drain takes the first event")
                .unwrap();
        }

        let detach = supervisor.detach_all();
        tokio::pin!(detach);
        tokio::select! {
            _ = &mut detach => panic!("detach returned before draining the admitted event"),
            closed = tokio::time::timeout(Duration::from_secs(5), lease.retirement().detach.cancelled()) => {
                closed.expect("the closed client cuts off new receives before the writer unblocks");
            }
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), detach)
            .await
            .expect("detach drains the admitted event");
        assert!(matches!(
            store.replay_from(id, 0).unwrap().as_slice(),
            [stored] if stored.seq == 1
                && matches!(stored.event.as_ref(), Event::AgentMessageChunk { text, .. } if text == "received")
        ));
    }

    #[tokio::test]
    async fn saturated_worker_submission_yields_on_a_current_thread_runtime() {
        let (sink, store, _rx, _tmp) = channel_sink();
        let release = stall_writer(&sink);
        let jobs = sink.jobs.as_ref().unwrap();
        for _ in 0..WRITE_QUEUE_CAPACITY {
            assert!(jobs.try_send(Job::Test(Box::new(|| {}))).is_ok());
        }
        let persister = Arc::clone(&sink.persister);
        let pending = write_worker(
            sink.as_ref(),
            move || {
                persister.publish_tagged(
                    "saturated",
                    1,
                    &AcpEventData::from_history(Event::ThinkingStarted),
                    Some(1),
                    None,
                    None,
                )
            },
            None,
        );
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert_eq!(store.highest_seq("saturated").unwrap(), 0);
        release
            .send(())
            .expect("saturated submission did not block the runtime");
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), pending)
                .await
                .unwrap()
                .unwrap(),
            (1, true)
        );
        assert_eq!(store.highest_seq("saturated").unwrap(), 1);
    }

    /// A synchronous receipt waiter never owns the seq lock while the writer is blocked.
    #[test]
    fn a_stalled_sync_publish_leaves_the_seq_lock_to_the_drain() {
        use std::time::Duration;
        for with_attachment in [false, true] {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (sink, store, _rx, _tmp) = channel_sink();
            let sup = Arc::new(super::super::Supervisor::new(Arc::clone(&sink)));
            let release = stall_writer(&sink);
            let (submitted, queued) = std::sync::mpsc::sync_channel(1);
            let publisher = {
                let sink = Arc::clone(&sink);
                let seqs = Arc::clone(&sup.next_seqs);
                std::thread::spawn(move || {
                    let receipt = if with_attachment {
                        let blob = AttachmentBlob {
                            id: "a-1".into(),
                            kind: crate::daemon::PromptAttachmentKind::Image,
                            mime_type: "image/png".into(),
                            name: None,
                            data: vec![1, 2, 3],
                        };
                        sink.queue_prompt(
                            "stalled",
                            seqs,
                            &[blob],
                            AcpEventData::from_host(crate::acp::state::test_support::prompt(
                                "look",
                            )),
                        )
                    } else {
                        sink.queue_persisted(
                            "stalled",
                            seqs,
                            AcpEventData::from_history(Event::ThinkingStarted),
                            None,
                        )
                    };
                    submitted.send(()).unwrap();
                    receipt.wait()
                })
            };
            queued
                .recv_timeout(Duration::from_secs(5))
                .expect("the real host publication is enqueued before its receipt wait");
            assert_eq!(
                super::super::try_activity_seq(&sup.next_seqs, "stalled")
                    .expect("a durable waiter must leave seq custody free"),
                0
            );
            let persister = Arc::clone(&sink.persister);
            let seqs = Arc::clone(&sup.next_seqs);
            let publication = WorkerPublication::new(move || {
                let seq = super::super::with_publication_seq(&seqs, "stalled", |seq| seq);
                assert!(
                    persister
                        .publish_tagged(
                            "stalled",
                            seq,
                            &AcpEventData::from_history(Event::ThinkingEnded),
                            Some(1),
                            None,
                            None
                        )
                        .1
                );
            });
            assert!(
                runtime
                    .block_on(sink.publish_from_worker(publication))
                    .is_none(),
                "the owned drain publication queues while the writer is stalled"
            );
            assert_eq!(
                super::super::try_activity_seq(&sup.next_seqs, "stalled")
                    .expect("queued completion owns no seq guard"),
                0
            );
            assert!(
                !publisher.is_finished(),
                "the actual durable receipt remains blocked"
            );
            release.send(()).unwrap();
            assert_eq!(publisher.join().unwrap(), Some((1, true)));
            sink.flush();
            let stored: Vec<_> = store
                .replay_from("stalled", 0)
                .unwrap()
                .into_iter()
                .map(|stored| stored.seq)
                .collect();
            assert_eq!(
                stored,
                [1, 2],
                "host and worker share actual allocation and durable FIFO order"
            );
        }
    }

    #[test]
    fn dropping_the_sink_stores_queued_publications() {
        use std::time::{Duration, Instant};

        let (sink, store, _rx, _tmp) = channel_sink();
        let release = stall_writer(&sink);
        let receipt = sink.queue_persisted(
            "shutdown",
            Default::default(),
            AcpEventData::from_history(Event::ThinkingStarted),
            None,
        );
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
                store.highest_seq("shutdown").unwrap(),
                1,
                "drop returned before the queued save"
            );
        }
        release.send(()).unwrap();
        dropper.join().unwrap();
        assert_eq!(store.highest_seq("shutdown").unwrap(), 1);
        assert_eq!(receipt.wait(), Some((1, true)));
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
        use crate::acp::establishment::NativeOperationCorrelation;
        use crate::acp::event_sender::{AcpEventData, EventMetadata, EventScope};
        use crate::acp::protocol::{
            AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
        };
        use crate::acp::state::NativeEventOrigin;
        let (sink, event_store, _rx, _tmp) = channel_sink();
        let resets_at = crate::time::Timestamp::now() + crate::time::Duration::hours(3);
        let info = |resets_at| RateLimitInfo {
            status: "usage limit reached".into(),
            resets_at,
            kind: "rate_limit".into(),
        };
        // SQL/projection DATA only: this fixture never creates a Native request,
        // receipt, witness, ACK or filesystem grant. No Drain consumes these rows.
        let origin = NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([41u8; 32]).unwrap()).unwrap(),
            generation: 9,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: Some(super::super::test_support::attested_test_identity(
                505309, 9,
            )),
        };
        let correlation = NativeOperationCorrelation::new(None);
        let admission = EventMetadata {
            scope: EventScope::OperationCurrent,
            native_origin: Some(origin),
            operation: Some(AcpOperationMetadata {
                correlation,
                outcome: None,
            }),
            prompt_observation: Some(AcpPromptObservation::Written {
                window_id: AcpPromptWindowId::new(),
            }),
            ..EventMetadata::history()
        };
        let publish = |seq, event, metadata| {
            assert!(sink.publish_persisted(
                "s-rl",
                seq,
                &AcpEventData {
                    event: Arc::new(event),
                    metadata,
                    current_scope: None,
                    constructor_scope: None,
                    journal_publication: None,
                    pending_request: None,
                }
            ));
        };
        sink.launch_started("s-rl", Some("/home/u/.claude-a"));
        publish(1, Event::ThinkingStarted, admission.clone());
        let quota = EventMetadata {
            operation: Some(AcpOperationMetadata {
                correlation,
                outcome: Some(AcpOriginalRequestResult::Failed),
            }),
            ..admission.clone()
        };
        publish(
            2,
            Event::RateLimit {
                info: info(Some(resets_at)),
            },
            quota.clone(),
        );
        publish(
            3,
            Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
            },
            quota,
        );
        let account = || {
            let crate::acp::event_store::ControlKnowledge::Known(Some(park)) =
                event_store.rate_limit_park("s-rl").unwrap()
            else {
                panic!("qualified quota must park")
            };
            park.account
        };
        assert_eq!(account().as_deref(), Some("/home/u/.claude-a"));
        sink.launch_started("s-rl", None);
        let next_correlation = NativeOperationCorrelation::new(None);
        let next_admission = EventMetadata {
            operation: Some(AcpOperationMetadata {
                correlation: next_correlation,
                outcome: None,
            }),
            prompt_observation: Some(AcpPromptObservation::Written {
                window_id: AcpPromptWindowId::new(),
            }),
            ..admission
        };
        publish(4, Event::ThinkingStarted, next_admission.clone());
        publish(
            5,
            Event::RateLimit { info: info(None) },
            EventMetadata {
                operation: Some(AcpOperationMetadata {
                    correlation: next_correlation,
                    outcome: Some(AcpOriginalRequestResult::Failed),
                }),
                ..next_admission.clone()
            },
        );
        publish(
            6,
            Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
            },
            EventMetadata {
                operation: Some(AcpOperationMetadata {
                    correlation: next_correlation,
                    outcome: Some(AcpOriginalRequestResult::Failed),
                }),
                ..next_admission
            },
        );
        assert_eq!(account(), None);
        let stored = event_store
            .replay_from("s-rl", 4)
            .expect("durable quota suffix");
        let last = stored.first().expect("second quota persisted");
        assert_eq!(last.seq, 5);
        let Event::RateLimit { info: stored_info } = last.event.as_ref() else {
            panic!("expected stored RateLimit, got {:?}", last.event);
        };
        assert_eq!(stored_info.resets_at, Some(resets_at));
    }

    /// ACP usage keeps fields a later update omits; `/clear` resets the baseline so the
    /// fresh conversation counts in full.
    #[test]
    fn acp_usage_merges_omitted_fields_and_restarts_after_clear() {
        use crate::acp::state::{NativeEventOrigin, SessionUsage, UsageCost};
        let (sink, store, _rx, _tmp) = channel_sink();
        let origin = NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([41u8; 32]).unwrap()).unwrap(),
            generation: 9,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: Some(super::super::test_support::attested_test_identity(
                505309, 9,
            )),
        };
        let metadata = EventMetadata {
            scope: EventScope::SessionCurrent,
            native_origin: Some(origin),
            ..EventMetadata::history()
        };
        let publish = |seq: u64, event: Event| {
            let data = AcpEventData {
                event: Arc::new(event),
                metadata: metadata.clone(),
                current_scope: None,
                constructor_scope: None,
                journal_publication: None,
                pending_request: None,
            };
            assert!(sink.publish_persisted("s-u", seq, &data), "seq {seq}");
        };
        let usage = |input: u64, cost: f64| Event::UsageUpdated {
            usage: SessionUsage {
                used: 0,
                size: 0,
                context_reading: true,
                cost: Some(UsageCost {
                    amount: cost,
                    currency: "USD".into(),
                }),
                tokens: Some(crate::process::usage::TokenCounts {
                    input: Some(input),
                    ..Default::default()
                }),
                model: Some("sonnet".into()),
                models: Vec::new(),
                tokens_are_turn: false,
            },
        };
        let stopped = || Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        publish(1, usage(100, 1.0));
        // A later context-only update omits tokens, cost and model.
        publish(
            2,
            Event::UsageUpdated {
                usage: SessionUsage {
                    used: 0,
                    size: 0,
                    context_reading: true,
                    cost: None,
                    tokens: None,
                    model: None,
                    models: Vec::new(),
                    tokens_are_turn: false,
                },
            },
        );
        publish(3, stopped());
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].tokens.input, Some(100));
        assert_eq!(turns[0].cost.as_ref().map(|c| c.amount), Some(1.0));

        // A second stop with no fresh usage report must not record a $0 turn.
        publish(4, stopped());
        assert_eq!(store.usage_turns(0).unwrap().len(), 1);

        publish(5, Event::SessionCleared);
        publish(6, usage(150, 1.5));
        publish(7, stopped());
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].tokens.input, Some(150));
        assert_eq!(turns[1].cost.as_ref().map(|c| c.amount), Some(1.5));
    }

    /// A turn whose adopted qualified completion arrives after reattach records
    /// its staged usage; an unqualified history stop and a replay do not.
    #[test]
    fn adopted_qualified_completion_records_the_staged_turn() {
        use crate::acp::establishment::NativeOperationCorrelation;
        use crate::acp::event_sender::{AcpEventData, EventMetadata, EventScope};
        use crate::acp::protocol::{
            AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
        };
        use crate::acp::state::{NativeEventOrigin, SessionUsage, UsageCost};
        let (sink, store, _rx, _tmp) = channel_sink();
        let origin = NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([41u8; 32]).unwrap()).unwrap(),
            generation: 9,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: Some(super::super::test_support::attested_test_identity(
                505309, 9,
            )),
        };
        let current = EventMetadata {
            scope: EventScope::SessionCurrent,
            native_origin: Some(origin),
            ..EventMetadata::history()
        };
        let adopted = EventMetadata {
            scope: EventScope::HistoryOnly,
            operation: Some(AcpOperationMetadata {
                correlation: NativeOperationCorrelation::new(None),
                outcome: Some(AcpOriginalRequestResult::Succeeded),
            }),
            prompt_observation: Some(AcpPromptObservation::Written {
                window_id: AcpPromptWindowId::new(),
            }),
            ..current.clone()
        };
        let publish = |seq: u64, event: Event, metadata: EventMetadata| {
            metadata.validate_for_event(&event).unwrap();
            let data = AcpEventData {
                event: Arc::new(event),
                metadata,
                current_scope: None,
                constructor_scope: None,
                journal_publication: None,
                pending_request: None,
            };
            assert!(sink.publish_persisted("s-adopt", seq, &data), "seq {seq}");
        };
        let usage = || Event::UsageUpdated {
            usage: SessionUsage {
                used: 0,
                size: 0,
                context_reading: false,
                cost: Some(UsageCost {
                    amount: 1.0,
                    currency: "USD".into(),
                }),
                tokens: Some(crate::process::usage::TokenCounts {
                    input: Some(100),
                    ..Default::default()
                }),
                model: Some("sonnet".into()),
                models: Vec::new(),
                tokens_are_turn: true,
            },
        };
        let stopped = || Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        publish(1, usage(), current.clone());
        publish(2, stopped(), adopted);
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].cost.as_ref().map(|c| c.amount), Some(1.0));

        publish(3, usage(), current);
        publish(4, stopped(), EventMetadata::history());
        assert_eq!(store.usage_turns(0).unwrap().len(), 1);
    }

    /// Terminal handoff retirement advances the journal generation and keeps
    /// the baseline unless a fresh conversation was confirmed.
    #[test]
    fn delete_topic_advances_usage_journal_at_retirement() {
        use crate::acp::event_sender::{AcpEventData, EventMetadata, EventScope};
        use crate::acp::state::{SessionUsage, UsageCost};
        let (sink, store, _rx, _tmp) = channel_sink();
        let origin = crate::acp::state::NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([41u8; 32]).unwrap()).unwrap(),
            generation: 9,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: Some(super::super::test_support::attested_test_identity(
                505309, 9,
            )),
        };
        let metadata = EventMetadata {
            scope: EventScope::SessionCurrent,
            native_origin: Some(origin),
            ..EventMetadata::history()
        };
        let publish = |session: &str, seq: u64, event: Event| {
            let data = AcpEventData {
                event: Arc::new(event),
                metadata: metadata.clone(),
                current_scope: None,
                constructor_scope: None,
                journal_publication: None,
                pending_request: None,
            };
            assert!(sink.publish_persisted(session, seq, &data), "seq {seq}");
        };
        let usage = |input: u64, cost: f64| Event::UsageUpdated {
            usage: SessionUsage {
                used: 0,
                size: 0,
                context_reading: false,
                cost: Some(UsageCost {
                    amount: cost,
                    currency: "USD".into(),
                }),
                tokens: Some(crate::process::usage::TokenCounts {
                    input: Some(input),
                    ..Default::default()
                }),
                model: None,
                models: Vec::new(),
                tokens_are_turn: false,
            },
        };
        let stopped = || Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        for session in ["s-keep", "s-fresh"] {
            publish(session, 1, usage(100, 1.0));
            publish(session, 2, stopped());
        }
        sink.delete_session_events("s-keep", None, false, false)
            .unwrap();
        sink.delete_session_events("s-fresh", None, false, true)
            .unwrap();
        for (session, input, cost) in [("s-keep", 150, 1.5), ("s-fresh", 20, 0.2)] {
            publish(session, 1, usage(input, cost));
            publish(session, 2, stopped());
        }
        let keep: Vec<_> = store
            .usage_turns(0)
            .unwrap()
            .into_iter()
            .filter(|turn| turn.session_id == "s-keep")
            .collect();
        assert_eq!(keep.len(), 2);
        assert_eq!(keep[1].tokens.input, Some(50));
        assert!((keep[1].cost.as_ref().unwrap().amount - 0.5).abs() < 1e-9);
        let fresh: Vec<_> = store
            .usage_turns(0)
            .unwrap()
            .into_iter()
            .filter(|turn| turn.session_id == "s-fresh")
            .collect();
        assert_eq!(fresh.len(), 2);
        assert_eq!(fresh[1].tokens.input, Some(20));
        assert!((fresh[1].cost.as_ref().unwrap().amount - 0.2).abs() < 1e-9);
    }

    /// A usage row that failed after its Stopped event was committed is retried
    /// on the next observed event.
    #[test]
    fn a_failed_usage_insert_is_retried_after_storage_recovers() {
        use crate::acp::state::{SessionUsage, UsageCost};
        let (sink, store, _rx, _tmp) = channel_sink();
        let origin = crate::acp::state::NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([41u8; 32]).unwrap()).unwrap(),
            generation: 9,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: Some(super::super::test_support::attested_test_identity(
                505309, 9,
            )),
        };
        let metadata = EventMetadata {
            scope: EventScope::SessionCurrent,
            native_origin: Some(origin),
            ..EventMetadata::history()
        };
        let publish = |seq: u64, event: Event| {
            let data = AcpEventData {
                event: Arc::new(event),
                metadata: metadata.clone(),
                current_scope: None,
                constructor_scope: None,
                journal_publication: None,
                pending_request: None,
            };
            assert!(sink.publish_persisted("s-r", seq, &data), "seq {seq}");
        };
        let usage = |input: u64| Event::UsageUpdated {
            usage: SessionUsage {
                used: 0,
                size: 0,
                context_reading: true,
                cost: Some(UsageCost {
                    amount: 1.0,
                    currency: "USD".into(),
                }),
                tokens: Some(crate::process::usage::TokenCounts {
                    input: Some(input),
                    ..Default::default()
                }),
                model: None,
                models: Vec::new(),
                tokens_are_turn: false,
            },
        };
        let stopped = || Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        publish(1, usage(40));
        let rename = |from: &str, to: &str| {
            store
                .test_conn()
                .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .unwrap()
        };
        rename("acp_usage_turns", "offline_usage_turns");
        publish(2, stopped());
        publish(3, usage(60));
        publish(4, stopped());
        rename("offline_usage_turns", "acp_usage_turns");
        assert!(store.usage_turns(0).unwrap().is_empty());

        publish(5, Event::ThinkingStarted);
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].tokens.input, Some(40));
        assert_eq!(turns[1].tokens.input, Some(20));
    }
}
