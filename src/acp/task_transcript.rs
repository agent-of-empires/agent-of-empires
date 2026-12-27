//! Ends a background task when Claude's session transcript records its
//! `<task-notification>`.
//!
//! claude-agent-acp reports a backgrounded command's lifecycle to a client
//! only through the AIR extension, and declaring that makes the adapter strip
//! the output of every Read that names a path. So the start comes from the
//! tool result (`toolResponse.backgroundTaskId`) and the end from the
//! transcript Claude Code writes itself: a `<task-notification>` naming the
//! task id and a terminal `<status>` lands there the moment the task ends.
//! The transcript is followed through the shared file watcher, so nothing
//! polls while it is quiet. The outcome uses the `background_task` primitive's
//! vocabulary; decoding it moves to plugin-claude with #6387.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use crate::acp::event_sender::WeakEventSender;
use std::io::{Read, Seek, SeekFrom};
use tokio_util::sync::CancellationToken;

use crate::time::Timestamp;

use crate::acp::aoe_meta::TaskOutcome;
use crate::acp::background_agent::{ActiveAgents, TailerStart};
use crate::acp::establishment::NativeResourceAuthority;
use crate::acp::state::{BackgroundTaskLaunch, Event, MonitorTask};
use crate::acp::workflow_journal::WorkflowJournal;
use crate::file_watch::{FileMatcher, FileWatchService, WatchSpec};

/// Coalesces the burst of writes one transcript entry causes.
pub(crate) const WATCH_DEBOUNCE: Duration = Duration::from_millis(50);
/// A kernel watcher can drop events (queue overflow), so the transcript is
/// also re-read this often. Rare enough not to be polling.
pub(crate) const SAFETY_REREAD: Duration = Duration::from_secs(30);
/// Used only when no watcher is available (file watching off or failed).
pub(crate) const FALLBACK_POLL: Duration = Duration::from_millis(500);
/// A live launch also reads this much of the transcript's tail, for a
/// notification that landed before the tailer started.
const LIVE_LOOKBACK_BYTES: u64 = 256 * 1024;
/// The transcript is read and scanned in chunks of this size, so a long
/// conversation is never held in memory.
pub const READ_CHUNK_BYTES: usize = 256 * 1024;
/// A single line longer than this is skipped, not buffered.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// How a task ended, from its terminal notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TaskEnd {
    status: TaskOutcome,
    exit_code: Option<i32>,
    ended_at: Timestamp,
}

/// The `<status>` values after which a task will not report again.
fn terminal_status(status: &str) -> Option<TaskOutcome> {
    serde_json::from_value(serde_json::Value::from(status)).ok()
}

/// The `N` of a trailing `exit code N` (optionally parenthesised) in a
/// notification summary. Quoted command text earlier in the summary is ignored.
fn summary_exit_code(summary: &str) -> Option<i32> {
    let tail = summary.trim_end();
    let tail = tail.strip_suffix(')').unwrap_or(tail);
    let code = tail.rsplit_once("exit code ")?.1;
    let digits = code.strip_prefix('-').unwrap_or(code);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    code.parse().ok()
}

/// Called each time a tailer has scanned everything written so far and is
/// about to wait for the next change. Tests use it as a causal checkpoint.
pub type IdleHook = Arc<dyn Fn() + Send + Sync>;

/// Whether `line` is the harness-written record of `task_id` ending: either
/// the queued notification or the user message delivering it, whose text is
/// the notification itself. The transcript also holds content the task id can
/// leak into (a tool result that read another transcript, model text, API
/// dumps), so a substring match on the raw line is not enough. Monitor event
/// notifications carry the task id without a status.
/// Returns how it ended, timed by the entry's own timestamp so a resumed read
/// does not count daemon downtime. The exit code comes only from the
/// notification's own `<summary>`, never from `<result>`.
fn terminal_notification(line: &str, task_id: &str, tool_call_id: &str) -> Option<TaskEnd> {
    if !line.contains(task_id) {
        return None;
    }
    let entry = serde_json::from_str::<serde_json::Value>(line).ok()?;
    let content = match entry.get("type").and_then(serde_json::Value::as_str) {
        Some("queue-operation")
            if entry.get("operation").and_then(serde_json::Value::as_str) == Some("enqueue") =>
        {
            entry.get("content")
        }
        Some("user") => entry.pointer("/message/content"),
        _ => None,
    };
    let content = content?;
    let matches = |text: &str| -> Option<(TaskOutcome, Option<i32>)> {
        let body = text.trim_start().strip_prefix("<task-notification>")?;
        let (body, _) = body.split_once("</task-notification>")?;
        let body = body
            .split_once("<result>")
            .map_or(body, |(header, _)| header);
        let (header, summary) = body
            .split_once("<summary>")
            .map_or((body, ""), |(header, rest)| {
                (header, rest.split_once("</summary>").map_or(rest, |s| s.0))
            });
        let field = |open, close| {
            header
                .split_once(open)?
                .1
                .split_once(close)
                .map(|(value, _)| value.trim())
        };
        if field("<task-id>", "</task-id>") != Some(task_id)
            || field("<tool-use-id>", "</tool-use-id>") != Some(tool_call_id)
        {
            return None;
        }
        let status = terminal_status(field("<status>", "</status>")?)?;
        Some((status, summary_exit_code(summary)))
    };
    let (status, exit_code) = content.as_str().and_then(matches).or_else(|| {
        content.as_array()?.iter().find_map(|part| {
            if part.get("type").and_then(serde_json::Value::as_str) != Some("text") {
                return None;
            }
            matches(part.get("text").and_then(serde_json::Value::as_str)?)
        })
    })?;
    let ended_at = entry
        .get("timestamp")
        .and_then(serde_json::Value::as_str)
        .and_then(|at| Timestamp::parse_rfc3339(at).ok())
        .unwrap_or_else(Timestamp::now);
    Some(TaskEnd {
        status,
        exit_code,
        ended_at,
    })
}

/// `<home>/projects/<encoded-cwd>/<session>.jsonl`. The encoded directory is
/// derived from the cwd the agent ran in, so this scans `projects/` the way
/// the adapter itself does instead of recomputing it.
fn find_session_transcript(claude_home: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id == ".." {
        return None;
    }
    let leaf = format!("{session_id}.jsonl");
    std::fs::read_dir(claude_home.join("projects"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(&leaf))
        .find(|candidate| candidate.is_file())
}

/// Shared within the application's runtime; backend failure uses polling.
pub fn shared_watch() -> Arc<FileWatchService> {
    static WATCHES: OnceLock<
        Mutex<HashMap<tokio::runtime::Id, std::sync::Weak<FileWatchService>>>,
    > = OnceLock::new();
    let runtime = tokio::runtime::Handle::current().id();
    let mut watches = WATCHES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    watches.retain(|_, watch| watch.strong_count() != 0);
    if let Some(watch) = watches.get(&runtime).and_then(std::sync::Weak::upgrade) {
        return watch;
    }
    let watch = FileWatchService::new().unwrap_or_else(|_| FileWatchService::noop());
    watches.insert(runtime, Arc::downgrade(&watch));
    watch
}

#[derive(Default)]
pub struct ActiveTasks {
    owners: Mutex<HashMap<String, Arc<TaskOwner>>>,
    /// Tasks `TaskStop` ended before any tailer followed them, as when the
    /// result is replayed ahead of the resumed tailing.
    stopped_early: Mutex<HashSet<String>>,
    #[doc(hidden)]
    pub publication: tokio::sync::Mutex<()>,
}

struct TaskOwner {
    tool_call_id: Option<String>,
    monitor: bool,
    /// Another launch took over the task: stop without reporting an end.
    cancellation: CancellationToken,
    /// `TaskStop` killed the task: settle its agents, then report the end.
    stop: CancellationToken,
    authority: Arc<NativeResourceAuthority>,
}

impl ActiveTasks {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<TaskOwner>>> {
        self.owners.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn has_non_monitor(&self) -> bool {
        self.lock().values().any(|owner| !owner.monitor)
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub(crate) fn clear(&self) {
        let mut owners = self.lock();
        for owner in owners.values() {
            owner.cancellation.cancel();
        }
        owners.clear();
    }

    /// Ends `task_id` because `TaskStop` killed it. Returns whether a tailer
    /// follows it and publishes the end; with none, the stop is kept for the
    /// resumed tailer that registers next.
    pub fn stop(&self, task_id: &str) -> bool {
        match self.lock().get(task_id) {
            Some(owner) => {
                owner.stop.cancel();
                true
            }
            None => {
                self.stopped_early
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(task_id.to_string());
                false
            }
        }
    }

    pub fn contains(&self, task_id: &str) -> bool {
        self.lock().contains_key(task_id)
    }
    #[doc(hidden)]
    pub fn with_lock_for_test(&self, f: impl FnOnce()) {
        let _lock = self.lock();
        f();
    }
    #[doc(hidden)]
    pub fn is_poisoned_for_test(&self) -> bool {
        self.owners.is_poisoned()
    }
    #[doc(hidden)]
    pub fn take_early_stop(&self, task_id: &str) -> bool {
        self.stopped_early
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(task_id)
    }
}
#[derive(Clone)]
pub struct TaskReadOwner {
    active: Arc<ActiveTasks>,
    task_id: Arc<str>,
    owner: Arc<TaskOwner>,
}

/// Ends `owner`'s claim on the task. False when another launch holds it.
fn release(
    owners: &mut HashMap<String, Arc<TaskOwner>>,
    task_id: &str,
    owner: &Arc<TaskOwner>,
) -> bool {
    let owned = owners
        .get(task_id)
        .is_some_and(|current| Arc::ptr_eq(current, owner));
    if owned {
        owners.remove(task_id);
    }
    owned
}
impl std::fmt::Debug for TaskReadOwner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TaskReadOwner")
            .field("task_id", &self.task_id)
            .finish_non_exhaustive()
    }
}

impl TaskReadOwner {
    fn check(&self, owners: &HashMap<String, Arc<TaskOwner>>) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.owner.cancellation.is_cancelled()
                && owners
                    .get(self.task_id.as_ref())
                    .is_some_and(|current| Arc::ptr_eq(current, &self.owner)),
            crate::acp::establishment::EstablishmentRefusal::Superseded
        );
        Ok(())
    }

    pub(crate) fn with_owner<T>(
        &self,
        effect: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let owners = self.active.lock();
        self.check(&owners)?;
        effect()
    }

    pub(crate) fn authority(&self) -> &Arc<NativeResourceAuthority> {
        &self.owner.authority
    }

    pub(crate) fn effect<T>(
        &self,
        effect: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.child_effect(&self.owner.authority, effect)
    }

    pub(crate) fn child_effect<T>(
        &self,
        authority: &NativeResourceAuthority,
        effect: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        authority.with_read(|| self.with_owner(effect))
    }

    pub(crate) async fn blocking<T, F>(&self, effect: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    {
        let access = self.clone();
        tokio::task::spawn_blocking(move || access.effect(effect)).await?
    }

    async fn publish_with(
        &self,
        events: crate::acp::event_sender::EventSender,
        event: Event,
    ) -> bool {
        let Ok(permit) = events.reserve().await else {
            return false;
        };
        self.with_owner(|| {
            permit.send(event);
            Ok(())
        })
        .is_ok()
    }

    pub(crate) async fn publish_resource(
        &self,
        events: &WeakEventSender,
        event: Event,
        witness: Option<&crate::acp::establishment::NativeResourceWitness>,
    ) -> bool {
        let Some(events) = events.upgrade() else {
            return false;
        };
        let events = match witness {
            Some(witness) => events.with_resource_reference(witness),
            None => events.with_metadata(crate::acp::event_sender::EventMetadata::history()),
        };
        self.publish_with(events, event).await
    }

    async fn publish_start(&self, events: &WeakEventSender, event: Event, qualified: bool) -> bool {
        let Some(events) = events.upgrade() else {
            return false;
        };
        let events = if qualified {
            self.owner.authority.start_sender(&events)
        } else {
            events.with_metadata(crate::acp::event_sender::EventMetadata::history())
        };
        self.publish_with(events, event).await
    }
}

struct ActiveGuard {
    active: Arc<ActiveTasks>,
    task_id: String,
    owner: Arc<TaskOwner>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.owner.cancellation.cancel();
        release(&mut self.active.lock(), &self.task_id, &self.owner);
    }
}

/// Follows one exact launch without retaining the worker's event channel.
pub struct TaskTailer {
    pub claude_home: Option<PathBuf>,
    pub watch: Arc<FileWatchService>,
    pub task_id: String,
    pub tool_call_id: Option<String>,
    pub monitor: Option<MonitorTask>,
    pub session_id: String,
    pub active: Arc<ActiveTasks>,
    pub event_tx: WeakEventSender,
    pub start: TailerStart,
    pub authority: Arc<NativeResourceAuthority>,
    pub idle: IdleHook,
    /// Set for a `Workflow` run, whose agents are followed alongside.
    pub workflow: Option<WorkflowJournal>,
}

impl TaskTailer {
    pub async fn spawn(
        mut self,
        start_event: Option<Event>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let selected = match self.authority.selector() {
            crate::acp::establishment::NativeResourceSelector::Task {
                task_id,
                tool_call_id,
                session_id,
                claude_home,
                workflow,
            } => {
                task_id == &self.task_id
                    && tool_call_id == &self.tool_call_id
                    && session_id == &self.session_id
                    && self.claude_home.as_ref() == Some(claude_home)
                    && match (workflow, self.workflow.as_ref()) {
                        (None, None) => true,
                        (Some(selected), Some(journal)) => {
                            selected.run_id == journal.launch.run_id
                                && selected.transcript_dir == journal.launch.transcript_dir
                                && journal.claude_home == *claude_home
                                && Some(journal.tool_call_id.as_str())
                                    == self.tool_call_id.as_deref()
                        }
                        _ => false,
                    }
            }
            _ => false,
        };
        if !selected {
            if let (Some(tx), Some(event)) = (self.event_tx.upgrade(), start_event) {
                let _ = tx
                    .with_metadata(crate::acp::event_sender::EventMetadata::history())
                    .send(event)
                    .await;
            }
            return None;
        }
        let publication = self.active.publication.lock().await;
        let admit = || {
            self.authority.admit_tracking(|| {
                let mut owners = self.active.lock();
                if owners.get(&self.task_id).is_some_and(|current| {
                    current.tool_call_id == self.tool_call_id
                        && current.authority.same_resource(&self.authority)
                        && !current.cancellation.is_cancelled()
                }) {
                    return Ok(None);
                }
                let allocation = self
                    .authority
                    .witness()
                    .map_or_else(uuid::Uuid::new_v4, |witness| witness.allocation);
                let owner = Arc::new(TaskOwner {
                    tool_call_id: self.tool_call_id.clone(),
                    monitor: self.monitor.is_some(),
                    cancellation: CancellationToken::new(),
                    stop: CancellationToken::new(),
                    authority: self.authority.for_tracking_allocation(allocation)?,
                });
                if let Some(previous) = owners.insert(self.task_id.clone(), Arc::clone(&owner)) {
                    previous.cancellation.cancel();
                }
                // A concurrent stop either finds this owner or leaves a marker.
                // A live launch supersedes a stale marker.
                if self.active.take_early_stop(&self.task_id) && self.start == TailerStart::Resumed
                {
                    owner.stop.cancel();
                }
                Ok(Some(owner))
            })
        };
        // RegistryBusy is reported before insertion. Keep publication ordered
        // while rechecking the same authority, but do not retry an existing owner.
        let owner = self
            .retry_registry_busy(|| std::future::ready(admit()))
            .await;
        let owner = match owner {
            Ok(Some(owner)) => owner,
            _ => {
                if let (Some(tx), Some(event)) = (self.event_tx.upgrade(), start_event) {
                    let _ = tx
                        .with_metadata(crate::acp::event_sender::EventMetadata::history())
                        .send(event)
                        .await;
                }
                return None;
            }
        };
        let guard = ActiveGuard {
            active: Arc::clone(&self.active),
            task_id: self.task_id.clone(),
            owner: Arc::clone(&owner),
        };
        let access = TaskReadOwner {
            active: Arc::clone(&self.active),
            task_id: self.task_id.as_str().into(),
            owner: Arc::clone(&owner),
        };
        let discovered = match (&self.claude_home, self.tool_call_id.as_ref()) {
            (Some(home), Some(_)) => {
                self.retry_registry_busy(|| {
                    let home = home.clone();
                    let session = self.session_id.clone();
                    access.blocking(move || Ok(find_session_transcript(&home, &session)))
                })
                .await
            }
            _ => Err(crate::acp::establishment::EstablishmentRefusal::Unconfirmed.into()),
        };
        if let Some(event) = start_event {
            if !access
                .publish_start(&self.event_tx, event, discovered.is_ok())
                .await
            {
                return None;
            }
        }
        let Ok(path) = discovered else {
            return None;
        };
        drop(publication);
        Some(tokio::spawn(async move {
            let _guard = guard;
            let ended = CancellationToken::new();
            let journal = self.workflow.take().map(|journal| {
                tokio::spawn(journal.run(ended.clone(), owner.cancellation.clone(), access.clone()))
            });
            // Claude Code reports a timed-out monitor without a status, so nothing else ends this.
            let limit = self
                .monitor
                .and_then(|monitor| monitor.timeout_ms)
                .map_or(Duration::MAX, Duration::from_millis);
            let end = tokio::select! {
                () = owner.cancellation.cancelled() => return,
                () = owner.stop.cancelled() => Some(TaskEnd {
                    status: TaskOutcome::Stopped,
                    exit_code: None,
                    ended_at: Timestamp::now(),
                }),
                end = tokio::time::timeout(limit, async {
                    match path {
                        Some(path) => self.follow(path, &access).await,
                        None => None,
                    }
                }) => end.ok().flatten(),
            };
            ended.cancel();
            if let Some(journal) = journal {
                let _ = journal.await;
            }
            let _publication = self.active.publication.lock().await;
            let Some(tx) = self.event_tx.upgrade() else {
                return;
            };
            let tx = owner.authority.progress_sender(&tx);
            let Ok(permit) = tx.reserve().await else {
                return;
            };
            // Released and enqueued under the lock `stop` takes: a stop either still changes
            // this end, or finds no owner and its caller reports it after this event.
            let mut owners = self.active.lock();
            if !release(&mut owners, &self.task_id, &owner) {
                return;
            }
            // A stop that landed after tracking gave up still ends the task.
            let end = end.or_else(|| {
                owner.stop.is_cancelled().then(|| TaskEnd {
                    status: TaskOutcome::Stopped,
                    exit_code: None,
                    ended_at: Timestamp::now(),
                })
            });
            // A monitor's wait already has a limit, which an unknown end would replace.
            if self.monitor.is_some() && end.is_none() {
                return;
            }
            let event = Event::BackgroundTaskFinished {
                task_id: self.task_id.clone(),
                // With no end seen, the status stays unknown.
                status: end.map(|e| e.status.into()),
                exit_code: end.and_then(|e| e.exit_code),
                ended_at: end.map(|e| e.ended_at),
            };
            if end.is_some() {
                permit.send(event);
            } else {
                // Losing the reader ends host tracking, not the native task.
                let mut metadata = crate::acp::event_sender::EventMetadata::host(&event);
                metadata.resource_ref = owner.authority.witness().map(|w| w.allocation);
                permit.with_metadata(metadata).send(event);
            }
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn spawn_task_tailer(
    launch: BackgroundTaskLaunch,
    session_id: String,
    claude_home: Option<PathBuf>,
    active: Arc<ActiveTasks>,
    bg_agents: Arc<ActiveAgents>,
    event_tx: WeakEventSender,
    start: TailerStart,
    start_event: Option<Event>,
    authority: Arc<NativeResourceAuthority>,
) {
    let workflow = match (launch.workflow, &launch.tool_call_id, &claude_home) {
        (Some(workflow), Some(tool_call_id), Some(home)) => Some(WorkflowJournal {
            launch: workflow,
            tool_call_id: tool_call_id.clone(),
            claude_home: home.clone(),
            known: launch.workflow_agents,
            event_tx: event_tx.clone(),
            bg_agents,
            watch: shared_watch(),
        }),
        _ => None,
    };
    let _ = TaskTailer {
        claude_home,
        watch: shared_watch(),
        task_id: launch.task_id,
        tool_call_id: launch.tool_call_id,
        monitor: launch.monitor,
        session_id,
        active,
        event_tx,
        start,
        authority,
        idle: Arc::new(|| {}),
        workflow,
    }
    .spawn(start_event)
    .await;
}

/// Where a transcript has been read to, and the partial line after it.
#[derive(Default)]
struct Cursor {
    offset: u64,
    carry: Vec<u8>,
    /// Inside a line that began before the read window, or was too long.
    skipping_line: bool,
}

enum Scan {
    Ended(TaskEnd),
    /// Nothing ended the task yet.
    Pending,
    /// The transcript cannot be read any more.
    Gone,
}

impl TaskTailer {
    async fn retry_registry_busy<T, F, Fut>(&self, mut attempt: F) -> anyhow::Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        loop {
            match attempt().await {
                Err(error)
                    if error.is::<crate::process::worker_registry::RegistryBusy>()
                        && self.event_tx.upgrade().is_some_and(|tx| !tx.is_closed()) =>
                {
                    tokio::time::sleep(FALLBACK_POLL).await;
                }
                result => return result,
            }
        }
    }

    /// Returns how the task ended, or `None` once tracking was given up.
    async fn follow(&self, path: PathBuf, owner: &TaskReadOwner) -> Option<TaskEnd> {
        self.tool_call_id.as_ref()?;
        let path = self
            .retry_registry_busy(|| {
                let path = path.clone();
                owner.blocking(move || Ok(std::fs::canonicalize(&path).unwrap_or(path)))
            })
            .await
            .ok()?;
        let path = Arc::new(path);
        let dir = path.parent()?;
        let subscription = self
            .retry_registry_busy(|| async {
                owner.effect(|| {
                    Ok(self.watch.subscribe_channel(
                        WatchSpec {
                            dir: dir.to_path_buf(),
                            matcher: FileMatcher::Exact(path.as_ref().clone()),
                            debounce: Some(WATCH_DEBOUNCE),
                        },
                        16,
                    ))
                })
            })
            .await
            .ok()?;
        let (mut changes, _subscription) = match subscription {
            Ok((changes, subscription)) => (changes, Some(subscription)),
            Err(_) => (tokio::sync::mpsc::channel(1).1, None),
        };
        let size = self
            .retry_registry_busy(|| {
                let metadata_path = Arc::clone(&path);
                owner.blocking(move || {
                    Ok(std::fs::metadata(metadata_path.as_ref())
                        .map(|meta| meta.len())
                        .unwrap_or(0))
                })
            })
            .await
            .ok()?;
        let offset = match self.start {
            TailerStart::Live => size.saturating_sub(LIVE_LOOKBACK_BYTES),
            TailerStart::Resumed => 0,
        };
        let mut cursor = Cursor {
            offset,
            carry: Vec::new(),
            // Starting inside the file lands mid-line.
            skipping_line: offset > 0,
        };
        let mut watched = true;
        loop {
            self.event_tx.upgrade()?;
            match scan(Arc::clone(&path), &mut cursor, owner).await {
                Ok(Scan::Ended(at)) => return Some(at),
                Ok(Scan::Gone) => return None,
                Ok(Scan::Pending) => {}
                Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => {
                    tokio::time::sleep(FALLBACK_POLL).await;
                    continue;
                }
                Err(_) => return None,
            }
            (self.idle)();
            if watched {
                tokio::select! {
                    change = changes.recv() => watched = change.is_some(),
                    () = tokio::time::sleep(SAFETY_REREAD) => {}
                }
            } else {
                tokio::time::sleep(FALLBACK_POLL).await;
            }
        }
    }
}

async fn scan(
    path: Arc<PathBuf>,
    cursor: &mut Cursor,
    owner: &TaskReadOwner,
) -> anyhow::Result<Scan> {
    let access = owner.clone();
    let mut owned = std::mem::take(cursor);
    let (result, updated) = tokio::task::spawn_blocking(move || {
        let result = access.effect(|| {
            let tool_call = access
                .owner
                .tool_call_id
                .as_deref()
                .ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?;
            Ok(scan_file(
                path.as_ref(),
                &mut owned,
                &access.task_id,
                tool_call,
            ))
        });
        (result, owned)
    })
    .await?;
    *cursor = updated;
    result
}

fn scan_file(path: &Path, cursor: &mut Cursor, task_id: &str, tool_call_id: &str) -> Scan {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Scan::Gone;
    };
    if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
        return Scan::Gone;
    }
    let mut buf = vec![0u8; READ_CHUNK_BYTES];
    let mut read_any = false;
    loop {
        let read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return Scan::Gone,
        };
        read_any = true;
        cursor.offset += read as u64;
        if let Some(end) = scan_chunk(cursor, &buf[..read], task_id, tool_call_id) {
            return Scan::Ended(end);
        }
    }
    if !read_any {
        // Truncated or rewritten under us: start over.
        let len = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        if len < cursor.offset {
            *cursor = Cursor {
                offset: 0,
                carry: Vec::new(),
                skipping_line: false,
            };
        }
    }
    Scan::Pending
}

/// How the task ended, if a line completed by `chunk` is its terminal notification.
/// Only the partial line at the end of the chunk is carried over.
fn scan_chunk(
    cursor: &mut Cursor,
    chunk: &[u8],
    task_id: &str,
    tool_call_id: &str,
) -> Option<TaskEnd> {
    let mut rest = chunk;
    while !rest.is_empty() {
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            if !cursor.skipping_line {
                if cursor.carry.len() + rest.len() > MAX_LINE_BYTES {
                    cursor.carry.clear();
                    cursor.skipping_line = true;
                } else {
                    cursor.carry.extend_from_slice(rest);
                }
            }
            return None;
        };
        let (line, after) = (&rest[..end], &rest[end + 1..]);
        rest = after;
        if cursor.skipping_line {
            cursor.skipping_line = false;
            cursor.carry.clear();
            continue;
        }
        let ended = if cursor.carry.is_empty() {
            terminal_notification(&String::from_utf8_lossy(line), task_id, tool_call_id)
        } else if cursor.carry.len() + line.len() > MAX_LINE_BYTES {
            None
        } else {
            cursor.carry.extend_from_slice(line);
            terminal_notification(
                &String::from_utf8_lossy(&cursor.carry),
                task_id,
                tool_call_id,
            )
        };
        cursor.carry.clear();
        if ended.is_some() {
            return ended;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const NOTIFIED_AT: &str = "2026-01-01T00:00:05Z";

    /// The shape of the entries Claude Code writes: a JSON line whose string
    /// holds the notification.
    fn notification_line(task_id: &str, status: Option<&str>) -> String {
        let status = status
            .map(|s| format!("<status>{s}</status>\\n"))
            .unwrap_or_default();
        format!(
            "{{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"timestamp\":\"{NOTIFIED_AT}\",\"content\":\"<task-notification>\\n<task-id>{task_id}</task-id>\\n<tool-use-id>toolu_1</tool-use-id>\\n{status}</task-notification>\"}}\n"
        )
    }

    /// A transcript entry of `kind` whose message carries `text`, the way an
    /// echo of a notification (a tool result, model text, an API dump) lands
    /// in the same file as the real record.
    fn entry_carrying(kind: &str, message: serde_json::Value) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": kind, "message": message})
        )
    }

    fn full_notification_text(task_id: &str) -> String {
        format!(
            "<task-notification>\n<task-id>{task_id}</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n</task-notification>"
        )
    }

    /// Only the records the harness writes itself end a task. The transcript
    /// also holds content the task id can leak into: a Read or `cat` of
    /// another transcript, a TaskOutput dump, model text.
    #[test]
    fn an_echo_of_a_notification_does_not_end_the_task() {
        let text = full_notification_text("t-1");
        let cases = [
            (
                "tool result echo",
                entry_carrying(
                    "user",
                    serde_json::json!({"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_1", "content": text}
                    ]}),
                ),
                false,
            ),
            (
                "model text",
                entry_carrying(
                    "assistant",
                    serde_json::json!({"role": "assistant", "content": [
                        {"type": "text", "text": text}
                    ]}),
                ),
                false,
            ),
            (
                "api dump",
                entry_carrying(
                    "api-request-blob",
                    serde_json::json!({"role": "user", "content": text}),
                ),
                false,
            ),
            (
                "user text that only mentions it",
                entry_carrying(
                    "user",
                    serde_json::json!({"role": "user", "content": format!("see {text}")}),
                ),
                false,
            ),
            (
                "queued user text that only mentions it",
                format!(
                    "{}\n",
                    serde_json::json!({"type": "queue-operation", "operation": "enqueue", "content": format!("what about {text}")})
                ),
                false,
            ),
            (
                "dequeue",
                format!(
                    "{}\n",
                    serde_json::json!({"type": "queue-operation", "operation": "dequeue", "content": text})
                ),
                false,
            ),
            (
                "the delivered user message",
                entry_carrying("user", serde_json::json!({"role": "user", "content": text})),
                true,
            ),
        ];
        for (name, line, want) in cases {
            assert_eq!(
                terminal_notification(&line, "t-1", "toolu_1").is_some(),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn only_a_terminal_notification_of_the_task_ends_it() {
        let cases = [
            ("completed", notification_line("t-1", Some("completed")), true),
            ("failed", notification_line("t-1", Some("failed")), true),
            ("stopped", notification_line("t-1", Some("stopped")), true),
            ("killed", notification_line("t-1", Some("killed")), true),
            ("still running", notification_line("t-1", Some("running")), false),
            ("monitor event, no status", notification_line("t-1", None), false),
            ("another task", notification_line("t-2", Some("completed")), false),
            (
                "earlier incarnation of the same task id",
                notification_line("t-1", Some("completed")).replace("toolu_1", "toolu_old"),
                false,
            ),
            (
                "quoted task identity in another task's result",
                entry_carrying("user", serde_json::json!({"content": format!(
                    "<task-notification><task-id>other</task-id><tool-use-id>other</tool-use-id><status>completed</status><result>{}</result></task-notification>",
                    full_notification_text("t-1")
                )})),
                false,
            ),
            (
                "quoted terminal status inside a running task's result",
                notification_line("t-1", Some("running")).replace(
                    "</task-notification>",
                    "<result><status>completed</status></result></task-notification>",
                ),
                false,
            ),
            (
                "completion without captured tool identity",
                notification_line("t-1", Some("completed")).replace("<tool-use-id>toolu_1</tool-use-id>\\n", ""),
                false,
            ),
            (
                "summary cannot supply missing launch identity",
                entry_carrying("user", serde_json::json!({"content":
                    "<task-notification><task-id>t-1</task-id><status>completed</status><summary>quoted <tool-use-id>toolu_1</tool-use-id></summary></task-notification>"
                })),
                false,
            ),
            (
                "summary cannot supply terminal status",
                notification_line("t-1", None).replace(
                    "</task-notification>",
                    "<summary><status>completed</status></summary></task-notification>",
                ),
                false,
            ),
            (
                "not a notification",
                "{\"type\":\"user\",\"content\":\"<task-id>t-1</task-id><status>completed</status>\"}\n".to_string(),
                false,
            ),
        ];
        for (name, line, want) in cases {
            assert_eq!(
                terminal_notification(&line, "t-1", "toolu_1").is_some(),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn the_session_transcript_is_found_under_any_encoded_cwd() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("projects/-some-encoded-cwd");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sess-1.jsonl"), "").unwrap();

        assert_eq!(
            find_session_transcript(home.path(), "sess-1"),
            Some(dir.join("sess-1.jsonl"))
        );
        assert_eq!(find_session_transcript(home.path(), "sess-2"), None);
        for hostile in ["", "..", "../x", "a/b"] {
            assert_eq!(find_session_transcript(home.path(), hostile), None);
        }
    }

    fn write_transcript(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sess.jsonl");
        std::fs::write(&path, contents).unwrap();
        (dir, path)
    }

    fn start_of_transcript() -> Cursor {
        Cursor {
            offset: 0,
            carry: Vec::new(),
            skipping_line: false,
        }
    }

    #[test]
    fn an_early_notification_stops_the_read_before_the_large_suffix() {
        let mut contents = notification_line("t-1", Some("completed"));
        contents.push_str(&"filler\n".repeat(READ_CHUNK_BYTES * 4 / 7));
        let (_dir, path) = write_transcript(&contents);
        assert!(contents.len() > READ_CHUNK_BYTES * 3);

        let mut cursor = start_of_transcript();
        assert!(matches!(
            scan_file(&path, &mut cursor, "t-1", "toolu_1"),
            Scan::Ended(_)
        ));
        assert!(
            cursor.offset <= READ_CHUNK_BYTES as u64,
            "read {} bytes for a notification in the first line",
            cursor.offset
        );
    }

    #[test]
    fn a_notification_straddling_a_chunk_boundary_is_found() {
        // The line starts 50 bytes before the boundary and runs past it.
        let mut contents = "x".repeat(READ_CHUNK_BYTES - 51);
        contents.push('\n');
        contents.push_str(&notification_line("t-1", Some("failed")));
        contents.push_str("{\"type\":\"user\"}\n");
        let (_dir, path) = write_transcript(&contents);

        let mut cursor = start_of_transcript();
        assert!(matches!(
            scan_file(&path, &mut cursor, "t-1", "toolu_1"),
            Scan::Ended(_)
        ));
        assert!(
            cursor.offset > READ_CHUNK_BYTES as u64,
            "the second chunk was needed"
        );
    }

    #[test]
    fn an_overlong_line_is_skipped_without_being_buffered() {
        let mut contents = "y".repeat(MAX_LINE_BYTES + 10);
        contents.push('\n');
        contents.push_str(&notification_line("t-1", Some("completed")));
        let (_dir, path) = write_transcript(&contents);

        let mut cursor = start_of_transcript();
        assert!(matches!(
            scan_file(&path, &mut cursor, "t-1", "toolu_1"),
            Scan::Ended(_)
        ));
        assert!(cursor.carry.len() <= MAX_LINE_BYTES);
    }
}
