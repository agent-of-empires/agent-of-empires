//! Where supervisor events go: the durable event store and the live broadcast.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::acp::acp_client::FIVE_HOUR_WINDOW_SECS;
use crate::acp::approvals::Nonce;
use crate::acp::event_sender::{AcpEventData, EventMetadata, EventScope};
use crate::acp::event_store::{
    AttachmentBlob, CheckpointWrite, EventStore, RecordDisposition, ResetProvenance,
    StartupAppendNotCommitted, UnresolvedBackgroundAgentLaunch,
};
use crate::acp::startup_claim::{neutral_after_retry_failure, StartupErrorClaim};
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
    /// Preparation passes a reserved sequence. A launch passes its expected frontier:
    /// the writer then returns the committed successor or the unchanged frontier on rollback.
    fn queue_startup_receipt(
        &self,
        session_id: &str,
        seq: u64,
        event: Event,
        counter: Arc<super::SeqCounter>,
        claim: Option<StartupErrorClaim>,
        cancellation: Option<CancellationToken>,
    ) -> Persisted {
        // A non-journal sink cannot certify a failed write for another attempt.
        let Some(claim) = claim else {
            let mut last = super::lock_recover(&counter.next);
            if *last != seq
                || counter.retired.load(std::sync::atomic::Ordering::Acquire)
                || cancellation.is_none_or(|token| token.is_cancelled())
            {
                return Persisted(Receipt::Ready(None));
            }
            let seq = counter.allocate(&mut last);
            drop(last);
            let stored = self.publish_persisted(session_id, seq, &AcpEventData::from_host(event));
            return Persisted(Receipt::Ready(stored.then_some((seq, true))));
        };
        if cancellation.is_some() || !admits_retry_startup(session_id, seq, &counter, &claim, None)
        {
            return Persisted(Receipt::Ready(None));
        }
        let stored = self.publish_persisted(session_id, seq, &AcpEventData::from_history(event));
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

/// The actual allocated seq and durable result, or `None` for refusal or a missing receipt.
#[must_use = "wait for the store, or say why the outcome is not needed"]
pub struct Persisted(Receipt);

enum Receipt {
    Ready(Option<(u64, bool)>),
    Pending(std::sync::mpsc::Receiver<Option<(u64, bool)>>),
    Startup(std::sync::mpsc::Receiver<StartupResult>),
}

pub(super) enum StartupFailure {
    Busy,
    Uncertain,
}

type StartupResult = Result<Option<(u64, bool)>, StartupFailure>;

impl Persisted {
    pub fn wait(self) -> Option<(u64, bool)> {
        self.startup_result().ok().flatten()
    }

    pub(super) fn startup_result(self) -> StartupResult {
        match self.0 {
            Receipt::Ready(stored) => Ok(stored),
            Receipt::Pending(wait) => Ok(blocking_io(|| wait.recv()).ok().flatten()),
            Receipt::Startup(wait) => {
                blocking_io(|| wait.recv()).unwrap_or(Err(StartupFailure::Uncertain))
            }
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

// This is the delivery linearization point. The writer must not acquire the launch
// lifecycle, sequence or producer-order locks. Release the owner lock before appending:
// a frontier reader acquires the store/cache locks before checking the owner.
fn admits_retry_startup(
    session_id: &str,
    seq: u64,
    counter: &super::SeqCounter,
    claim: &StartupErrorClaim,
    cancellation: Option<&CancellationToken>,
) -> bool {
    use std::sync::atomic::Ordering::Acquire;

    claim.id == session_id
        && claim.delivery_owner().is_some_and(|_owner| {
            !counter.retired.load(Acquire)
                && counter.last.load(Acquire) == seq
                && !cancellation.is_some_and(CancellationToken::is_cancelled)
        })
}

// Keyed setup progress needs gap-free writes too, but is not neutral evidence
// for a later receipt settling the Session.
fn protect_retry_write(data: &AcpEventData) -> bool {
    neutral_after_retry_failure(&data.event, &data.metadata)
        || (matches!(
            data.event.as_ref(),
            Event::SessionNotice { key: Some(_), .. }
        ) && data.metadata == EventMetadata::host(&data.event))
}

type NeutralResult = Result<Option<(u64, bool)>, Box<AcpEventData>>;

enum Job {
    Publish(Box<Publication>),
    Summary {
        session_id: String,
        counter: Arc<super::SeqCounter>,
        during_retry: bool,
        data: Box<AcpEventData>,
        done: std::sync::mpsc::SyncSender<NeutralResult>,
    },
    Worker(WorkerPublication),
    Clear(ClearJournal),
    Flush(std::sync::mpsc::SyncSender<()>),
    DeleteTopic {
        session_id: String,
        retired_life: Option<u64>,
        checked: bool,
        done: std::sync::mpsc::SyncSender<anyhow::Result<()>>,
    },
    Startup {
        session_id: String,
        seq: u64,
        event: Box<AcpEventData>,
        counter: Arc<super::SeqCounter>,
        claim: Option<StartupErrorClaim>,
        cancellation: Option<CancellationToken>,
        done: std::sync::mpsc::SyncSender<StartupResult>,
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

    // Only allocator contention returns the unattempted event. Wait on the producer
    // side, preserving the counter life and producer order without blocking the writer.
    fn submit_neutral(
        &self,
        id: &str,
        counter: Arc<super::SeqCounter>,
        data: AcpEventData,
        mut during_retry: bool,
    ) -> Persisted {
        let mut data = Box::new(data);
        let outcome = blocking_io(|| loop {
            let (done, wait) = std::sync::mpsc::sync_channel(1);
            self.submit(Job::Summary {
                session_id: id.to_owned(),
                counter: Arc::clone(&counter),
                during_retry,
                data,
                done,
            });
            match wait.recv() {
                Ok(Ok(receipt)) => break receipt,
                Err(_) => break None,
                Ok(Err(unattempted)) => {
                    #[cfg(any(test, debug_assertions))]
                    crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                        "{id}#neutral_busy"
                    ));
                    drop(super::lock_recover(&counter.next));
                    if counter.retired.load(std::sync::atomic::Ordering::Acquire) {
                        break None;
                    }
                    during_retry = true;
                    data = unattempted;
                }
            }
        });
        Persisted(Receipt::Ready(outcome))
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

    fn queue_summary_in_life(
        &self,
        session_id: &str,
        counter: Arc<super::SeqCounter>,
        event: Event,
    ) -> Persisted {
        let during_retry = counter
            .active_retry
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
            || matches!(event, Event::SessionNotice { .. });
        #[cfg(any(test, debug_assertions))]
        if matches!(event, Event::SessionNotice { .. }) {
            crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                "{session_id}#notice_reserved"
            ));
        }
        self.submit_neutral(
            session_id,
            counter,
            AcpEventData::from_host(event),
            during_retry,
        )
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
            cancellation: None,
            done,
        });
        Persisted(Receipt::Startup(wait))
    }

    fn queue_startup_receipt(
        &self,
        session_id: &str,
        seq: u64,
        event: Event,
        counter: Arc<super::SeqCounter>,
        claim: Option<StartupErrorClaim>,
        cancellation: Option<CancellationToken>,
    ) -> Persisted {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.submit(Job::Startup {
            session_id: session_id.to_owned(),
            seq,
            event: Box::new(if claim.is_some() {
                AcpEventData::from_history(event)
            } else {
                AcpEventData::from_host(event)
            }),
            counter,
            claim,
            cancellation,
            done,
        });
        Persisted(Receipt::Startup(wait))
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
        if expected_seq.is_none() && protect_retry_write(&data) {
            let counter = super::sequence_slot(&next_seqs, session_id);
            let during_retry = counter
                .active_retry
                .load(std::sync::atomic::Ordering::Acquire)
                != 0;
            return self.submit_neutral(session_id, counter, data, during_retry);
        }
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

impl Persister {
    // Call only after an admitted append fails, never after refusal or a missing receipt.
    fn remember_failed_neutral_write(counter: &super::SeqCounter, seq: u64, data: &AcpEventData) {
        if neutral_after_retry_failure(&data.event, &data.metadata) {
            let mut failures = super::lock_recover(&counter.failed_neutral_writes);
            if failures.len() == 64 {
                _ = failures.pop_front();
            }
            failures.push_back(seq);
        }
    }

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
                during_retry,
                data,
                done,
            } => {
                if (during_retry
                    || counter
                        .active_retry
                        .load(std::sync::atomic::Ordering::Acquire)
                        != 0)
                    && protect_retry_write(&data)
                {
                    let receipt = self.publish_retry_event(&session_id, &data, &counter, None);
                    _ = done.send(match receipt {
                        Err(StartupFailure::Busy) => Err(data),
                        Ok(Some(receipt)) => Ok(Some(receipt)),
                        Ok(None) | Err(StartupFailure::Uncertain) => Ok(Some((
                            counter.last.load(std::sync::atomic::Ordering::Acquire),
                            false,
                        ))),
                    });
                    return;
                }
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
                    if !result.1 {
                        Self::remember_failed_neutral_write(&counter, seq, &data);
                    }
                    drop(retired);
                    if result.1 && result.0 < seq {
                        counter.rollback(seq);
                    }
                    Some(result)
                });
                _ = done.send(Ok(outcome));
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
                    // The writer orders clear with every append. No sequence/global lock
                    // survives the durable delete or a writer barrier.
                    self.event_store.delete_session_checked(&session_id)?;
                    self.event_store.control_cache().forget(&session_id);
                    super::lock_recover(&self.launch_accounts).remove(&session_id);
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
                    // Reseeding changes the history, not the owning Retry. Purge removes
                    // the sequence slot separately and never inherits this marker.
                    if expected
                        .active_retry
                        .load(std::sync::atomic::Ordering::Acquire)
                        != 0
                    {
                        sequences.insert(
                            session_id,
                            Arc::new(super::SeqCounter {
                                active_retry: Arc::clone(&expected.active_retry),
                                ..Default::default()
                            }),
                        );
                    } else {
                        sequences.remove(&session_id);
                    }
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
                cancellation,
                done,
            } => {
                if let Some(cancellation) = &cancellation {
                    _ = done.send(self.publish_retry_event(
                        &session_id,
                        &event,
                        &counter,
                        Some((seq, claim.as_ref(), cancellation)),
                    ));
                    return;
                }
                let retired = lock_retired(&self.retired_lives);
                // A queued worker can overtake a preparation diagnostic or notice.
                let receipt = if counter.retired.load(std::sync::atomic::Ordering::Acquire)
                    || counter.last.load(std::sync::atomic::Ordering::Acquire) != seq
                    || retired
                        .get(&session_id)
                        .is_some_and(|&last| counter.life <= last)
                {
                    // Unclaimed notice publishers retain their existing refusal contract.
                    claim.is_none().then_some((seq, false))
                } else {
                    #[cfg(any(test, debug_assertions))]
                    crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                        "{session_id}#accepted"
                    ));
                    let publish =
                        || self.publish_tagged(&session_id, seq, &event, None, None, None);
                    match claim {
                        Some(claim) => admits_retry_startup(
                            &session_id,
                            seq,
                            &counter,
                            &claim,
                            cancellation.as_ref(),
                        )
                        .then(publish),
                        None => {
                            let receipt = publish();
                            if !receipt.1 {
                                Self::remember_failed_neutral_write(&counter, seq, &event);
                            }
                            Some((seq, receipt.1))
                        }
                    }
                };
                drop(retired);
                _ = done.send(Ok(receipt));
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
                self.event_store.control_cache().forget(&session_id);
                super::lock_recover(&self.launch_accounts).remove(&session_id);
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

    /// Only a startup diagnostic needs launch authority. Neutral predecessors still
    /// belong to their original counter life and commit before spending a sequence.
    fn publish_retry_event(
        &self,
        session_id: &str,
        data: &AcpEventData,
        counter: &super::SeqCounter,
        launch: Option<(u64, Option<&StartupErrorClaim>, &CancellationToken)>,
    ) -> StartupResult {
        #[cfg(any(test, debug_assertions))]
        if launch.is_some() {
            crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                "{session_id}#accepted"
            ));
        }
        use std::sync::atomic::Ordering::Acquire;
        let retired = lock_retired(&self.retired_lives);
        if retired
            .get(session_id)
            .is_some_and(|&life| counter.life <= life)
        {
            return Ok(None);
        }
        // The producer waits for the allocator, never the shared writer.
        let mut last = super::try_lock_recover(&counter.next).ok_or(StartupFailure::Busy)?;
        let frontier = *last;
        if let Some((expected, claim, cancellation)) = launch {
            if expected != frontier
                || cancellation.is_cancelled()
                || claim.is_some_and(|claim| {
                    !admits_retry_startup(session_id, frontier, counter, claim, Some(cancellation))
                })
            {
                return Ok(None);
            }
        }
        let Some(seq) = frontier.checked_add(1) else {
            return Ok(None);
        };
        let mut committing = false;
        let recorded_at = match self.event_store.record_claimed_launch_startup(
            session_id,
            seq,
            &data.event,
            &data.metadata,
            |tx: rusqlite::Transaction<'_>| {
                // SQLite and the control slot are already held. Retry admission samples
                // last under the owner lock, so it cannot miss a committed predecessor.
                let _owner = if let Some((_, claim, cancellation)) = launch {
                    let owner = claim
                        .map(|claim| {
                            claim
                                .delivery_owner()
                                .ok_or_else(|| anyhow::anyhow!("startup owner changed"))
                        })
                        .transpose()?;
                    anyhow::ensure!(!cancellation.is_cancelled(), "startup cancelled");
                    owner
                } else {
                    None
                };
                anyhow::ensure!(!counter.retired.load(Acquire), "Retry history retired");
                committing = true;
                tx.commit()?;
                counter.allocate(&mut last);
                Ok(())
            },
        ) {
            Ok(at) => at,
            Err(error) => {
                tracing::warn!(target: "acp.event_store", session = %session_id, seq,
                    "Retry journal write not acknowledged: {error:#}");
                // A failed neutral reservation from before the launch window is
                // already exposed. Settle without reusing it or writing past it.
                if let Some(crate::acp::event_store::RetryFrontierMismatch(durable)) =
                    error.downcast_ref()
                {
                    let failures = super::lock_recover(&counter.failed_neutral_writes);
                    if *durable < frontier
                        && failures
                            .iter()
                            .rev()
                            .copied()
                            .take_while(|seq| seq > durable)
                            .eq((*durable + 1..=frontier).rev())
                    {
                        return Ok(Some((frontier, false)));
                    }
                }
                if committing {
                    return Err(StartupFailure::Uncertain);
                }
                return Ok(error
                    .is::<StartupAppendNotCommitted>()
                    .then_some((frontier, false)));
            }
        };
        if data.metadata.host_action {
            self.event_store
                .control_cache()
                .record_start_error(session_id, &data.event);
        }
        let sidebar = self.event_store.control_cache().apply_if_cached(
            session_id,
            seq,
            &data.event,
            &data.metadata,
        );
        let mut frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
            session_id.to_owned(),
            seq,
            Arc::clone(&data.event),
            &data.metadata,
            None,
            data.event.native_subject(),
            sidebar,
        );
        frame.recorded_at = Some(recorded_at);
        _ = self.tx.send(frame);
        drop(last);
        self.checkpoint(session_id, seq);
        drop(retired);
        Ok(Some((seq, true)))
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
        let inherited = match data.event.as_ref() {
            Event::RateLimit { info }
                if info.resets_at.is_none()
                    && replay.is_none()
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
            std::thread::spawn(move || sink.delete_session_events(id, Some(life), false))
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

    #[tokio::test]
    async fn neutral_summary_survives_allocator_contention() {
        use crate::acp::startup_claim::retry_test_gate::BlockingGate;
        let (sink, store, mut frames, _tmp) = channel_sink();
        let id = "summary-busy";
        let counter = Arc::new(super::super::SeqCounter::default());
        counter
            .active_retry
            .store(1, std::sync::atomic::Ordering::Release);
        let (producer, busy) = BlockingGate::arm(&format!("{id}#neutral_busy"));
        let deadline = std::time::Duration::from_secs(5);
        let event = Event::ConversationSummary {
            text: "retained".into(),
            summarized_until_seq: 0,
        };
        let publish = tokio::task::spawn_blocking(move || {
            let guard = counter.next.lock().unwrap();
            let slot = Arc::clone(&counter);
            let task = tokio::task::spawn_blocking(move || {
                sink.queue_summary_in_life(id, slot, event).wait()
            });
            tokio::runtime::Handle::current()
                .block_on(tokio::time::timeout(deadline, busy))
                .unwrap()
                .unwrap();
            assert_eq!(*guard, 0);
            task
        })
        .await
        .unwrap();
        assert_eq!(store.highest_seq(id).unwrap(), 0);
        producer.release();
        assert_eq!(
            tokio::time::timeout(deadline, publish)
                .await
                .unwrap()
                .unwrap(),
            Some((1, true))
        );
        let frame = frames.try_recv().unwrap();
        assert_eq!(frame.seq, 1);
        assert!(
            matches!(frame.event.as_ref(), Event::ConversationSummary { text, .. } if text == "retained")
        );
        assert!(frames.try_recv().is_err());
        assert_eq!(store.highest_seq(id).unwrap(), 1);
    }

    #[tokio::test]
    async fn startup_revalidates_after_allocator_contention() {
        use super::super::publish::{publish_startup_receipt, RetryStartupLaunch};
        use crate::acp::startup_claim::retry_test_gate::BlockingGate;
        let (sink, store, mut frames, _tmp) = channel_sink();
        let id = "allocator-busy";
        let counters = super::super::SeqMap::default();
        let counter = super::super::sequence_slot(&counters, id);
        let (writer, accepted) = BlockingGate::arm(&format!("{id}#accepted"));
        let (producer, busy) = BlockingGate::arm(&format!("{id}#allocator_busy"));
        let publish = tokio::task::spawn_blocking(move || {
            publish_startup_receipt(
                sink.as_ref(),
                &counters,
                id,
                None,
                std::borrow::Cow::Owned(Event::startup_error("startup failed")),
                None,
                Some(RetryStartupLaunch {
                    cancellation: &CancellationToken::new(),
                    pending: &|| true,
                }),
            )
        });
        let deadline = std::time::Duration::from_secs(5);
        tokio::time::timeout(deadline, accepted)
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let guard = counter.next.lock().unwrap();
            writer.release();
            tokio::runtime::Handle::current()
                .block_on(tokio::time::timeout(deadline, busy))
                .unwrap()
                .unwrap();
            assert_eq!(*guard, 0);
        })
        .await
        .unwrap();
        assert_eq!(store.test_claimed_startup_append_attempts(), 0);
        producer.release();
        assert!(
            tokio::time::timeout(deadline, publish)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .stored
        );
        assert_eq!(store.test_claimed_startup_append_attempts(), 1);
        assert_eq!(store.highest_seq(id).unwrap(), 1);
        assert_eq!(frames.try_recv().unwrap().seq, 1);
    }

    #[test]
    fn unclaimed_startup_does_not_retry_a_commit_error() {
        let (sink, store, mut frames, _tmp) = channel_sink();
        // The INSERT succeeds; only COMMIT detects the deferred constraint.
        store.test_conn().execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TEMP TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE child(id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TEMP TRIGGER fail_commit AFTER INSERT ON acp_events
             BEGIN INSERT INTO child VALUES (1); END;",
        ).unwrap();
        let id = "unconfirmed";
        let counters = super::super::SeqMap::default();
        let receipt = super::super::publish::publish_startup_receipt(
            sink.as_ref(),
            &counters,
            id,
            None,
            std::borrow::Cow::Owned(Event::startup_error("failed")),
            None,
            Some(super::super::publish::RetryStartupLaunch {
                cancellation: &CancellationToken::new(),
                pending: &|| true,
            }),
        );
        assert!(!receipt.unwrap().stored);
        assert_eq!(store.test_claimed_startup_append_attempts(), 1);
        assert_eq!(store.highest_seq(id).unwrap(), 0);
        assert!(frames.try_recv().is_err());
    }

    #[test]
    fn claimed_startup_does_not_overtake_a_reserved_predecessor() {
        use crate::acp::startup_claim::{RetryAttempt, RetryOrigin};

        let (sink, store, mut frames, _tmp) = channel_sink();
        let id = "prior-reservation";
        let counter = Arc::new(super::super::SeqCounter::default());
        let predecessor = counter.allocate_if_live().unwrap();
        let claim = StartupErrorClaim {
            owners: Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([(
                id.into(),
                RetryAttempt {
                    attempt: 1,
                    watermark: 0,
                    epoch: Some(1),
                    origin: RetryOrigin::ResumedStop,
                    rolled_back: false,
                    resumed_row: None,
                    restored_idle: false,
                },
            )]))),
            id: id.into(),
            attempt: 1,
        };
        let startup = || {
            sink.queue_startup_receipt(
                id,
                predecessor,
                Event::startup_error("launch failed"),
                Arc::clone(&counter),
                Some(claim.clone()),
                Some(CancellationToken::new()),
            )
            .wait()
        };
        // The producer has reserved the predecessor but has not queued it. Matching
        // the live frontier alone would allow an out-of-order startup append here.
        assert_eq!(startup(), None);
        assert_eq!(store.test_claimed_startup_append_attempts(), 0);
        assert_eq!(store.highest_seq(id).unwrap(), 0);
        assert_eq!(*super::super::lock_recover(&counter.next), predecessor);
        assert!(frames.try_recv().is_err());
        assert_eq!(
            sink.queue_persisted_in_life(id, predecessor, Event::ThinkingStarted, counter.clone())
                .wait(),
            Some((predecessor, true))
        );
        assert_eq!(startup(), Some((predecessor + 1, true)));
        assert_eq!(store.highest_seq(id).unwrap(), predecessor + 1);
        assert_eq!(frames.try_recv().unwrap().seq, predecessor);
        assert_eq!(frames.try_recv().unwrap().seq, predecessor + 1);

        // A confirmed failure before the Retry window permits settlement only.
        store.test_set_writes_failing(true);
        assert_eq!(
            sink.queue_summary_in_life(
                id,
                counter.clone(),
                Event::ConversationSummary {
                    text: "late".into(),
                    summarized_until_seq: 0,
                }
            )
            .wait(),
            Some((predecessor + 2, false))
        );
        store.test_set_writes_failing(false);
        let exposed = frames.try_recv().unwrap().seq;
        assert_eq!(
            sink.queue_startup_receipt(
                id,
                exposed,
                Event::startup_error("failed"),
                counter.clone(),
                Some(claim),
                Some(CancellationToken::new())
            )
            .wait(),
            Some((exposed, false))
        );
        assert_eq!(store.highest_seq(id).unwrap(), predecessor + 1);
        assert!(frames.try_recv().is_err());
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
}
