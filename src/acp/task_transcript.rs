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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio::sync::mpsc::WeakSender;
use tokio_util::sync::CancellationToken;

use crate::time::Timestamp;

use crate::acp::aoe_meta::TaskOutcome;
use crate::acp::background_agent::TailerStart;
use crate::acp::state::{BackgroundTaskLaunch, Event};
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
pub(crate) const READ_CHUNK_BYTES: usize = 256 * 1024;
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
pub(crate) type IdleHook = Arc<dyn Fn() + Send + Sync>;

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

/// The process-wide watcher the transcript tailers share. Created on first
/// use, inside the runtime; a failed backend degrades to a no-op service.
fn shared_watch() -> Arc<FileWatchService> {
    static WATCH: OnceLock<Arc<FileWatchService>> = OnceLock::new();
    WATCH
        .get_or_init(|| FileWatchService::new().unwrap_or_else(|_| FileWatchService::noop()))
        .clone()
}

#[derive(Default)]
pub(crate) struct ActiveTasks {
    owners: Mutex<HashMap<String, Arc<TaskOwner>>>,
    /// Tasks `TaskStop` ended before any tailer followed them, as when the
    /// result is replayed ahead of the resumed tailing.
    stopped_early: Mutex<HashSet<String>>,
    publication: tokio::sync::Mutex<()>,
}

struct TaskOwner {
    tool_call_id: Option<String>,
    /// Another launch took over the task: stop without reporting an end.
    cancellation: CancellationToken,
    /// `TaskStop` killed the task: settle its agents, then report the end.
    stop: CancellationToken,
}

impl ActiveTasks {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<TaskOwner>>> {
        self.owners.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Ends `task_id` because `TaskStop` killed it. Returns whether a tailer
    /// follows it and publishes the end; with none, the stop is kept for the
    /// resumed tailer that registers next.
    pub(crate) fn stop(&self, task_id: &str) -> bool {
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

    fn take_early_stop(&self, task_id: &str) -> bool {
        self.stopped_early
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(task_id)
    }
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

struct ActiveGuard {
    active: Arc<ActiveTasks>,
    task_id: String,
    owner: Arc<TaskOwner>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        release(&mut self.active.lock(), &self.task_id, &self.owner);
    }
}

/// Follows one exact launch without retaining the worker's event channel.
pub(crate) struct TaskTailer {
    pub claude_home: Option<PathBuf>,
    pub watch: Arc<FileWatchService>,
    pub task_id: String,
    pub tool_call_id: Option<String>,
    pub session_id: String,
    pub active: Arc<ActiveTasks>,
    pub event_tx: WeakSender<Event>,
    pub start: TailerStart,
    pub idle: IdleHook,
    /// Set for a `Workflow` run, whose agents are followed alongside.
    pub workflow: Option<WorkflowJournal>,
}

impl TaskTailer {
    pub(crate) async fn spawn(
        mut self,
        start_event: Option<Event>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let publication = self.active.publication.lock().await;
        let owner = {
            let mut owners = self.active.lock();
            if let Some(current) = owners.get(&self.task_id) {
                if current.tool_call_id == self.tool_call_id {
                    return None;
                }
                current.cancellation.cancel();
            }
            let owner = Arc::new(TaskOwner {
                tool_call_id: self.tool_call_id.clone(),
                cancellation: CancellationToken::new(),
                stop: CancellationToken::new(),
            });
            owners.insert(self.task_id.clone(), owner.clone());
            // Under the owners lock, so a concurrent `stop` either finds this
            // owner or leaves its marker here. A live launch supersedes a
            // stale marker.
            if self.active.take_early_stop(&self.task_id) && self.start == TailerStart::Resumed {
                owner.stop.cancel();
            }
            owner
        };
        let guard = ActiveGuard {
            active: self.active.clone(),
            task_id: self.task_id.clone(),
            owner: owner.clone(),
        };
        if let Some(event) = start_event {
            let tx = self.event_tx.upgrade()?;
            if tx.send(event).await.is_err() {
                return None;
            }
        }
        drop(publication);
        Some(tokio::spawn(async move {
            let _guard = guard;
            // The run's agents are settled before the task reports its end.
            let ended = CancellationToken::new();
            let journal = self.workflow.take().map(|journal| {
                tokio::spawn(journal.run(ended.clone(), owner.cancellation.clone()))
            });
            let end = tokio::select! {
                () = owner.cancellation.cancelled() => return,
                () = owner.stop.cancelled() => Some(TaskEnd {
                    status: TaskOutcome::Stopped,
                    exit_code: None,
                    ended_at: Timestamp::now(),
                }),
                end = self.follow() => end,
            };
            ended.cancel();
            if let Some(journal) = journal {
                let _ = journal.await;
            }
            // Keep owner validation and enqueue ordered against replacement starts.
            let _publication = self.active.publication.lock().await;
            let Some(tx) = self.event_tx.upgrade() else {
                return;
            };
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
            permit.send(Event::BackgroundTaskFinished {
                task_id: self.task_id.clone(),
                // With no end seen, the status stays unknown.
                status: end.map(|e| e.status.into()),
                exit_code: end.and_then(|e| e.exit_code),
                ended_at: end.map(|e| e.ended_at),
            });
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn spawn_task_tailer(
    launch: BackgroundTaskLaunch,
    session_id: String,
    claude_home: Option<PathBuf>,
    active: Arc<ActiveTasks>,
    bg_agents: Arc<Mutex<HashSet<String>>>,
    event_tx: WeakSender<Event>,
    start: TailerStart,
    start_event: Option<Event>,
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
        session_id,
        active,
        event_tx,
        start,
        idle: Arc::new(|| {}),
        workflow,
    }
    .spawn(start_event)
    .await;
}

/// Where a transcript has been read to, and the partial line after it.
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
    /// Returns how the task ended, or `None` once tracking was given up.
    async fn follow(&self) -> Option<TaskEnd> {
        let tool_call_id = self.tool_call_id.as_deref()?;
        // A task start implies the session already ran a tool, so its
        // transcript exists; one that cannot be found is not trackable.
        let home = self.claude_home.clone()?;
        let session = self.session_id.clone();
        let Ok(Some(path)) =
            tokio::task::spawn_blocking(move || find_session_transcript(&home, &session)).await
        else {
            return None;
        };
        let path = tokio::fs::canonicalize(&path).await.unwrap_or(path);
        let dir = path.parent()?;
        // Subscribe before the first read, so an append between the two still
        // wakes the loop. No watcher (noop service, failed install) means a
        // closed channel: fall back to polling.
        let (mut changes, _subscription) = match self.watch.subscribe_channel(
            WatchSpec {
                dir: dir.to_path_buf(),
                matcher: FileMatcher::Exact(path.clone()),
                debounce: Some(WATCH_DEBOUNCE),
            },
            16,
        ) {
            Ok((changes, subscription)) => (changes, Some(subscription)),
            Err(_) => (tokio::sync::mpsc::channel(1).1, None),
        };
        let size = tokio::fs::metadata(&path)
            .await
            .map(|meta| meta.len())
            .unwrap_or(0);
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
            match scan(&path, &mut cursor, &self.task_id, tool_call_id).await {
                Scan::Ended(end) => return Some(end),
                Scan::Gone => return None,
                Scan::Pending => {}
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

/// Reads what was appended since the cursor, one bounded chunk at a time, and
/// looks for the task's end. Stops at the first terminal notification without
/// reading the rest.
async fn scan(path: &Path, cursor: &mut Cursor, task_id: &str, tool_call_id: &str) -> Scan {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return Scan::Gone;
    };
    if file.seek(SeekFrom::Start(cursor.offset)).await.is_err() {
        return Scan::Gone;
    }
    let mut buf = vec![0u8; READ_CHUNK_BYTES];
    let mut read_any = false;
    loop {
        let read = match file.read(&mut buf).await {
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
        let len = tokio::fs::metadata(path)
            .await
            .map(|meta| meta.len())
            .unwrap_or(0);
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
    use crate::acp::state::BackgroundTaskStatus;
    use std::io::Write;
    use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver};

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
    fn a_terminal_notification_reports_its_status_and_summary_exit_code() {
        use TaskOutcome::*;
        let line = |status: &str, summary: Option<&str>, result: Option<&str>| {
            let summary = summary
                .map(|s| format!("<summary>{s}</summary>\\n"))
                .unwrap_or_default();
            let result = result
                .map(|r| format!("<result>{r}</result>\\n"))
                .unwrap_or_default();
            notification_line("t-1", Some(status)).replace(
                "</task-notification>",
                &format!("{summary}{result}</task-notification>"),
            )
        };
        let cases = [
            (
                "completed",
                line("completed", Some("done (exit code 0)"), None),
                Completed,
                Some(0),
            ),
            (
                "failed positive",
                line("failed", Some("failed with exit code 2"), None),
                Failed,
                Some(2),
            ),
            (
                "killed negative",
                line("killed", Some("exit code -9"), None),
                Killed,
                Some(-9),
            ),
            (
                "stopped no code",
                line("stopped", Some("stopped by user"), None),
                Stopped,
                None,
            ),
            ("no summary", line("completed", None, None), Completed, None),
            (
                "last occurrence wins",
                line(
                    "completed",
                    Some("check exit code 1 handling completed (exit code 0)"),
                    None,
                ),
                Completed,
                Some(0),
            ),
            (
                "quoted command text, no reported code",
                line(
                    "stopped",
                    Some(r#"Background command \"make exit code 7 check\" was stopped"#),
                    None,
                ),
                Stopped,
                None,
            ),
            (
                "quoted command text then real code",
                line(
                    "failed",
                    Some(
                        r#"Background command \"make exit code 7 check\" failed with exit code 3"#,
                    ),
                    None,
                ),
                Failed,
                Some(3),
            ),
            (
                "trailing garbage after digits",
                line("failed", Some("failed with exit code 2oops"), None),
                Failed,
                None,
            ),
            (
                "malformed",
                line("failed", Some("exit code abc"), None),
                Failed,
                None,
            ),
            (
                "out of range",
                line("failed", Some("exit code 99999999999"), None),
                Failed,
                None,
            ),
            (
                "only from summary",
                line("failed", None, Some("exit code 7")),
                Failed,
                None,
            ),
        ];
        for (name, line, status, exit_code) in cases {
            let end = terminal_notification(&line, "t-1", "toolu_1").expect(name);
            assert_eq!((end.status, end.exit_code), (status, exit_code), "{name}");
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

    struct Fixture {
        _home: tempfile::TempDir,
        home: PathBuf,
        transcript: PathBuf,
        active: Arc<ActiveTasks>,
        tx: Option<Sender<Event>>,
        rx: Receiver<Event>,
        idle: IdleHook,
        idle_rx: UnboundedReceiver<()>,
    }

    fn fixture(initial: &str) -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("projects/-enc");
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("sess.jsonl");
        std::fs::write(&transcript, initial).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel();
        Fixture {
            home: home.path().to_path_buf(),
            _home: home,
            transcript,
            active: Arc::default(),
            tx: Some(tx),
            rx,
            idle: Arc::new(move || {
                let _ = idle_tx.send(());
            }),
            idle_rx,
        }
    }

    impl Fixture {
        async fn spawn_with(&self, watch: Arc<FileWatchService>, start: TailerStart) {
            self.spawn_task("t-1", watch, start).await;
        }

        async fn spawn_task(
            &self,
            task_id: &str,
            watch: Arc<FileWatchService>,
            start: TailerStart,
        ) {
            let _ = TaskTailer {
                tool_call_id: Some("toolu_1".into()),
                claude_home: Some(self.home.clone()),
                watch,
                task_id: task_id.into(),
                session_id: "sess".into(),
                active: self.active.clone(),
                event_tx: self.tx.as_ref().expect("sender kept").downgrade(),
                start,
                idle: self.idle.clone(),
                workflow: None,
            }
            .spawn(None)
            .await;
        }

        async fn spawn(&self, start: TailerStart) {
            self.spawn_with(FileWatchService::new().unwrap(), start)
                .await;
        }

        /// Waits until a tailer has scanned everything written so far and is
        /// waiting for the next change. A later append can then only be found
        /// by a wake, never by the initial catch-up. The deadline only bounds
        /// a failure.
        async fn parked(&mut self) {
            tokio::time::timeout(Duration::from_secs(10), self.idle_rx.recv())
                .await
                .expect("the tailer reached its wait")
                .expect("hook alive");
        }

        fn append(&self, text: &str) {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.transcript)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }

        /// The next event. The deadline only bounds a failure, and sits well
        /// below the safety re-read, so an event here was a wake.
        async fn next(&mut self) -> Event {
            tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
                .await
                .expect("an event within the deadline")
                .expect("channel open")
        }

        /// Drops the connection's strong sender, as a lost worker does.
        fn drop_sender(&mut self) {
            self.tx = None;
        }

        async fn released_task(&self, task_id: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.active.lock().contains_key(task_id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the tailer released its slot");
        }

        async fn released(&self) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !self.active.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the tailer released its slot");
        }
    }

    fn finished_id(event: Event) -> String {
        match event {
            Event::BackgroundTaskFinished { task_id, .. } => task_id,
            other => panic!("expected BackgroundTaskFinished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_change_after_the_initial_scan_wakes_the_tailer() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        f.spawn(TailerStart::Live).await;
        f.parked().await;
        // Another task's end first: the tailer keeps following.
        f.append(&notification_line("t-9", Some("completed")));
        f.append(&notification_line("t-1", Some("completed")));
        assert_eq!(finished_id(f.next().await), "t-1");
        f.released().await;
    }

    #[tokio::test]
    async fn without_a_watcher_a_later_append_is_found_by_the_fallback_poll() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        f.spawn_with(FileWatchService::noop(), TailerStart::Live)
            .await;
        // A no-op watcher hands back a closed channel, so the tailer switches
        // to polling right after its first checkpoint, and rescans once on
        // the way. Only the second checkpoint is after that switch: an append
        // here can no longer be caught by the rescan, only by a poll.
        f.parked().await;
        f.parked().await;
        f.append(&notification_line("t-1", Some("failed")));
        assert_eq!(finished_id(f.next().await), "t-1");
    }

    #[tokio::test]
    async fn a_stopped_task_reports_one_end_and_releases_its_slot() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        f.spawn(TailerStart::Live).await;
        f.parked().await;
        f.active.stop("t-1");
        match f.next().await {
            Event::BackgroundTaskFinished {
                task_id,
                status,
                ended_at,
                ..
            } => {
                assert_eq!(task_id, "t-1");
                assert_eq!(status, Some(BackgroundTaskStatus::Stopped));
                assert!(ended_at.is_some());
            }
            other => panic!("expected BackgroundTaskFinished, got {other:?}"),
        }
        f.released().await;
        f.active.stop("t-1");
        assert!(
            f.active.take_early_stop("t-1"),
            "a stop with no tailer is kept"
        );
        f.append(&notification_line("t-1", Some("completed")));
        f.drop_sender();
        assert!(f.rx.recv().await.is_none(), "no second end event");
    }

    #[tokio::test]
    async fn a_new_launch_forgets_an_earlier_stop_of_its_id() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        f.active.stop("t-1");
        f.spawn(TailerStart::Live).await;
        assert!(!f.active.take_early_stop("t-1"));
        f.drop_sender();
        f.released().await;
    }

    /// A task still open in the persisted log whose `TaskStop` result arrives
    /// before tailing resumes ends Idle.
    #[tokio::test]
    async fn a_stop_before_resume_ends_the_persisted_task() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        use crate::session::Status;

        let mut state = AcpState::new(
            AcpSessionId("s-1".into()),
            AgentName("aoe-agent".into()),
            None,
        );
        let started = Event::BackgroundTaskStarted {
            task_id: "t-1".into(),
            tool_call_id: Some("toolu_1".into()),
            description: Some(String::new()),
            workflow: None,
            started_at: None,
        };
        state.apply_event(1, started).unwrap();

        let mut f = fixture("{\"type\":\"user\"}\n");
        f.active.stop("t-1");
        f.spawn(TailerStart::Resumed).await;
        let finished = f.next().await;
        assert_eq!(finished_id(finished.clone()), "t-1");
        state.apply_event(2, finished).unwrap();
        assert_eq!(state.sidebar_status(), Status::Idle);
        f.released().await;
    }

    /// Stopping one of two tracked tasks leaves the other followed and the
    /// session Running until it ends too.
    #[tokio::test]
    async fn a_stop_leaves_the_other_tracked_task_running() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        use crate::session::Status;

        let mut state = AcpState::new(
            AcpSessionId("s-1".into()),
            AgentName("aoe-agent".into()),
            None,
        );
        for (seq, id) in [(1, "t-1"), (2, "t-2")] {
            let started = Event::BackgroundTaskStarted {
                task_id: id.into(),
                tool_call_id: Some("toolu_1".into()),
                description: Some(String::new()),
                workflow: None,
                started_at: None,
            };
            state.apply_event(seq, started).unwrap();
        }

        let mut f = fixture("{\"type\":\"user\"}\n");
        for id in ["t-1", "t-2"] {
            f.spawn_task(id, FileWatchService::new().unwrap(), TailerStart::Live)
                .await;
            f.parked().await;
        }
        f.active.stop("t-1");
        let finished = f.next().await;
        assert_eq!(finished_id(finished.clone()), "t-1");
        state.apply_event(3, finished).unwrap();
        f.released_task("t-1").await;
        assert!(f.active.lock().contains_key("t-2"), "t-2 is still followed");
        assert_eq!(state.sidebar_status(), Status::Running);

        f.append(&notification_line("t-2", Some("completed")));
        let finished = f.next().await;
        assert_eq!(finished_id(finished.clone()), "t-2");
        state.apply_event(4, finished).unwrap();
        assert_eq!(state.sidebar_status(), Status::Idle);
        f.released().await;
    }

    #[tokio::test]
    async fn a_workflow_stopped_before_resume_settles_its_agents() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        f.active.stop("t-1");
        spawn_workflow_tailer(&f).await;
        assert_agent_settled_then_finished(&mut f).await;
    }

    #[tokio::test]
    async fn a_spawned_tailer_emits_the_notification_status_and_exit_code() {
        let line = notification_line("t-1", Some("failed")).replace(
            "</task-notification>",
            "<summary>build failed (exit code 2)</summary>\\n</task-notification>",
        );
        let mut f = fixture(&line);
        f.spawn(TailerStart::Live).await;
        match f.next().await {
            Event::BackgroundTaskFinished {
                task_id,
                status,
                exit_code,
                ..
            } => {
                assert_eq!(task_id, "t-1");
                assert_eq!(status, Some(BackgroundTaskStatus::Failed));
                assert_eq!(exit_code, Some(2));
            }
            other => panic!("expected BackgroundTaskFinished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_notification_before_the_tailer_started_is_still_found() {
        let mut f = fixture(&notification_line("t-1", Some("failed")));
        f.spawn(TailerStart::Live).await;
        assert_eq!(finished_id(f.next().await), "t-1");
    }

    /// A resumed run of workflow `t-1` with agent `a1` open and no journal.
    async fn spawn_workflow_tailer(f: &Fixture) {
        let tx = f.tx.as_ref().expect("sender kept").downgrade();
        let _ = TaskTailer {
            tool_call_id: Some("toolu_1".into()),
            claude_home: Some(f.home.clone()),
            watch: FileWatchService::noop(),
            task_id: "t-1".into(),
            session_id: "sess".into(),
            active: f.active.clone(),
            event_tx: tx.clone(),
            start: TailerStart::Resumed,
            idle: f.idle.clone(),
            workflow: Some(WorkflowJournal {
                launch: crate::acp::state::WorkflowLaunch {
                    run_id: "wf_1".into(),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: f.home.join("gone").to_string_lossy().into_owned(),
                },
                tool_call_id: "toolu_1".into(),
                claude_home: f.home.clone(),
                known: crate::acp::state::WorkflowAgents {
                    launched: HashSet::from(["a1".to_string()]),
                    completed: HashSet::new(),
                },
                event_tx: tx,
                bg_agents: Arc::default(),
                watch: FileWatchService::noop(),
            }),
        }
        .spawn(None)
        .await;
    }

    async fn assert_agent_settled_then_finished(f: &mut Fixture) {
        assert!(matches!(
            f.next().await,
            Event::BackgroundAgentCompleted { agent_id, status: crate::acp::state::BackgroundAgentStatus::Detached, .. }
                if agent_id == "a1"
        ));
        assert_eq!(finished_id(f.next().await), "t-1");
    }

    /// A resumed workflow run whose journal is gone settles the agents the log
    /// recorded before the task reports its end.
    #[tokio::test]
    async fn a_workflow_run_settles_its_agents_before_it_finishes() {
        let mut f = fixture(&notification_line("t-1", Some("completed")));
        spawn_workflow_tailer(&f).await;
        assert_agent_settled_then_finished(&mut f).await;
    }

    #[tokio::test]
    async fn a_stopped_workflow_settles_its_agents_before_it_finishes() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        spawn_workflow_tailer(&f).await;
        f.active.stop("t-1");
        assert_agent_settled_then_finished(&mut f).await;
    }

    #[tokio::test]
    async fn a_resumed_tailer_scans_the_whole_transcript() {
        // The notification sits beyond the live lookback window and many
        // chunks in.
        let mut initial = "x".repeat(READ_CHUNK_BYTES * 3);
        initial.push('\n');
        initial.push_str(&notification_line("t-1", Some("killed")));
        let mut resumed = fixture(&initial);
        resumed.spawn(TailerStart::Resumed).await;
        // It ended while the daemon was down: the finish keeps that time.
        match resumed.next().await {
            Event::BackgroundTaskFinished {
                task_id, ended_at, ..
            } => {
                assert_eq!(task_id, "t-1");
                assert_eq!(
                    ended_at.map(|at| at.to_rfc3339()).as_deref(),
                    Some("2026-01-01T00:00:05+00:00")
                );
            }
            other => panic!("expected BackgroundTaskFinished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_task_that_cannot_be_followed_ends_without_a_status_or_a_monitor() {
        let mut f = fixture("{}\n");
        std::fs::remove_file(&f.transcript).unwrap();
        f.spawn(TailerStart::Live).await;
        assert!(matches!(
            f.next().await,
            Event::BackgroundTaskFinished { status: None, .. }
        ));
        f.drop_sender();
        assert!(f.rx.recv().await.is_none(), "nothing else is published");
    }

    /// Tracking gives up (no transcript) while the run's journal is still
    /// settling; a stop landing then must still end the task as stopped.
    #[tokio::test]
    async fn a_stop_after_tracking_gave_up_ends_the_task_as_stopped() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        let tx = f.tx.as_ref().expect("sender kept").downgrade();
        let tailer = TaskTailer {
            tool_call_id: Some("toolu_1".into()),
            claude_home: Some(f.home.clone()),
            watch: FileWatchService::noop(),
            task_id: "t-1".into(),
            session_id: "missing".into(),
            active: f.active.clone(),
            event_tx: tx.clone(),
            start: TailerStart::Live,
            idle: f.idle.clone(),
            workflow: Some(WorkflowJournal {
                launch: crate::acp::state::WorkflowLaunch {
                    run_id: "wf_1".into(),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: f.home.join("gone").to_string_lossy().into_owned(),
                },
                tool_call_id: "toolu_1".into(),
                claude_home: f.home.clone(),
                known: crate::acp::state::WorkflowAgents {
                    launched: HashSet::from(["a1".to_string()]),
                    completed: HashSet::new(),
                },
                event_tx: tx,
                bg_agents: Arc::default(),
                watch: FileWatchService::noop(),
            }),
        };
        let _ = tailer.spawn(None).await;
        // The tailer task has not run yet on this runtime. Holding the
        // publication lock keeps it from reporting until the stop has landed.
        let active = f.active.clone();
        let publication = active.publication.lock().await;
        // The agent settles only after tracking gave up and the run ended.
        assert!(matches!(
            f.next().await,
            Event::BackgroundAgentCompleted { agent_id, .. } if agent_id == "a1"
        ));
        f.active.stop("t-1");
        drop(publication);
        match f.next().await {
            Event::BackgroundTaskFinished {
                task_id,
                status,
                exit_code,
                ended_at,
            } => {
                assert_eq!(task_id, "t-1");
                assert_eq!(status, Some(BackgroundTaskStatus::Stopped));
                assert_eq!(exit_code, None);
                assert!(ended_at.is_some());
            }
            other => panic!("expected BackgroundTaskFinished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stop_while_the_end_waits_for_the_channel_is_not_lost() {
        let mut f = fixture("{}\n");
        std::fs::remove_file(&f.transcript).unwrap();
        let tx = f.tx.clone().expect("sender kept");
        while tx.try_send(Event::ThinkingStarted).is_ok() {}
        f.spawn(TailerStart::Live).await;
        // On this runtime the tailer runs on from the lock until the full channel stops it.
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.active.publication.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the tailer is about to report");
        assert!(f.active.stop("t-1"), "the tailer still owns the task");
        let end = loop {
            match f.next().await {
                Event::ThinkingStarted => {}
                event => break event,
            }
        };
        assert!(
            matches!(
                end,
                Event::BackgroundTaskFinished {
                    status: Some(BackgroundTaskStatus::Stopped),
                    ..
                }
            ),
            "{end:?}"
        );
        assert!(
            !f.active.stop("t-1"),
            "a later stop is its caller's to report"
        );
    }

    #[tokio::test]
    async fn a_transcript_that_cannot_be_found_ends_tracking() {
        let home = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let _ = TaskTailer {
            tool_call_id: Some("toolu_1".into()),
            claude_home: Some(home.path().to_path_buf()),
            watch: FileWatchService::noop(),
            task_id: "t-1".into(),
            session_id: "missing".into(),
            active: Arc::default(),
            event_tx: tx.downgrade(),
            start: TailerStart::Live,
            idle: Arc::new(|| {}),
            workflow: None,
        }
        .spawn(None)
        .await;
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("an event within the deadline")
            .expect("channel open");
        assert_eq!(finished_id(event), "t-1");
    }

    /// The start is published before the tailer exists, so no way out of
    /// tracking may skip the finish.
    #[tokio::test]
    async fn an_unresolvable_claude_home_ends_tracking() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let _ = TaskTailer {
            tool_call_id: Some("toolu_1".into()),
            claude_home: None,
            watch: FileWatchService::noop(),
            task_id: "t-1".into(),
            session_id: "sess".into(),
            active: Arc::default(),
            event_tx: tx.downgrade(),
            start: TailerStart::Live,
            idle: Arc::new(|| {}),
            workflow: None,
        }
        .spawn(None)
        .await;
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("an event within the deadline")
            .expect("channel open");
        assert_eq!(finished_id(event), "t-1");
    }

    #[tokio::test]
    async fn a_poisoned_in_flight_set_does_not_strand_the_task() {
        let mut f = fixture(&notification_line("t-1", Some("completed")));
        let active = f.active.clone();
        // A tailer that panicked while holding the set's lock.
        let _ = std::thread::spawn(move || {
            let _held = active.owners.lock().unwrap();
            panic!("poison the in-flight set");
        })
        .join();
        assert!(f.active.owners.is_poisoned());

        f.spawn(TailerStart::Live).await;
        assert_eq!(finished_id(f.next().await), "t-1");
    }

    #[tokio::test]
    async fn a_task_already_tracked_is_not_tailed_twice() {
        let mut f = fixture("");
        f.spawn(TailerStart::Live).await;
        f.spawn(TailerStart::Live).await;
        f.parked().await;
        f.append(&notification_line("t-1", Some("completed")));
        assert_eq!(finished_id(f.next().await), "t-1");
        f.released().await;
        // One tailer, one finish: nothing else is queued behind it.
        f.drop_sender();
        let rest = tokio::time::timeout(Duration::from_secs(5), f.rx.recv())
            .await
            .expect("channel closes once the tailers are gone");
        assert!(rest.is_none(), "a second finish was published: {rest:?}");
    }

    /// A tailer waiting on a task that never reports must not keep the
    /// worker's event channel open after the connection is gone, or the
    /// drain never sees EOF and recovery never starts.
    #[tokio::test]
    async fn a_pending_tailer_does_not_hold_the_event_channel_open() {
        let mut f = fixture("{\"type\":\"user\"}\n");
        f.spawn(TailerStart::Live).await;
        f.parked().await;

        f.drop_sender();
        let closed = tokio::time::timeout(Duration::from_secs(5), f.rx.recv())
            .await
            .expect("the channel closes with the connection, tailer or not");
        assert!(closed.is_none());

        // Its next wake finds no connection and ends it.
        f.append("{\"type\":\"user\"}\n");
        f.released().await;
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

    #[tokio::test]
    async fn an_early_notification_stops_the_read_before_the_large_suffix() {
        let mut contents = notification_line("t-1", Some("completed"));
        contents.push_str(&"filler\n".repeat(READ_CHUNK_BYTES * 4 / 7));
        let (_dir, path) = write_transcript(&contents);
        assert!(contents.len() > READ_CHUNK_BYTES * 3);

        let mut cursor = start_of_transcript();
        assert!(matches!(
            scan(&path, &mut cursor, "t-1", "toolu_1").await,
            Scan::Ended(_)
        ));
        assert!(
            cursor.offset <= READ_CHUNK_BYTES as u64,
            "read {} bytes for a notification in the first line",
            cursor.offset
        );
    }

    #[tokio::test]
    async fn a_notification_straddling_a_chunk_boundary_is_found() {
        // The line starts 50 bytes before the boundary and runs past it.
        let mut contents = "x".repeat(READ_CHUNK_BYTES - 51);
        contents.push('\n');
        contents.push_str(&notification_line("t-1", Some("failed")));
        contents.push_str("{\"type\":\"user\"}\n");
        let (_dir, path) = write_transcript(&contents);

        let mut cursor = start_of_transcript();
        assert!(matches!(
            scan(&path, &mut cursor, "t-1", "toolu_1").await,
            Scan::Ended(_)
        ));
        assert!(
            cursor.offset > READ_CHUNK_BYTES as u64,
            "the second chunk was needed"
        );
    }

    #[tokio::test]
    async fn an_overlong_line_is_skipped_without_being_buffered() {
        let mut contents = "y".repeat(MAX_LINE_BYTES + 10);
        contents.push('\n');
        contents.push_str(&notification_line("t-1", Some("completed")));
        let (_dir, path) = write_transcript(&contents);

        let mut cursor = start_of_transcript();
        assert!(matches!(
            scan(&path, &mut cursor, "t-1", "toolu_1").await,
            Scan::Ended(_)
        ));
        assert!(cursor.carry.len() <= MAX_LINE_BYTES);
    }

    #[tokio::test]
    async fn a_reused_task_id_waits_for_its_captured_launch_completion() {
        for start in [TailerStart::Live, TailerStart::Resumed] {
            let old = notification_line("t-1", Some("completed")).replace("toolu_1", "toolu_old");
            let mut fixture = fixture(&old);
            fixture.spawn(start).await;
            fixture.parked().await;
            assert!(fixture.rx.try_recv().is_err());
            fixture.append(&notification_line("t-1", Some("completed")));
            assert_eq!(finished_id(fixture.next().await), "t-1");
            fixture.released().await;
        }
    }

    #[tokio::test]
    async fn a_superseded_tailer_cannot_finish_or_release_the_new_launch() {
        let mut fixture = fixture("");
        let tailer = |tool_call_id: &str| TaskTailer {
            claude_home: Some(fixture.home.clone()),
            watch: FileWatchService::new().unwrap(),
            task_id: "t-1".into(),
            tool_call_id: Some(tool_call_id.into()),
            session_id: "sess".into(),
            active: fixture.active.clone(),
            event_tx: fixture.tx.as_ref().unwrap().downgrade(),
            start: TailerStart::Live,
            idle: fixture.idle.clone(),
            workflow: None,
        };
        let old_tailer = tailer("toolu_old");
        let new_tailer = tailer("toolu_1");
        let started = |tool_call_id: &str| Event::BackgroundTaskStarted {
            task_id: "t-1".into(),
            tool_call_id: Some(tool_call_id.into()),
            description: Some("sleep".into()),
            workflow: None,
            started_at: None,
        };
        let old = old_tailer.spawn(Some(started("toolu_old"))).await.unwrap();
        assert!(matches!(
            fixture.next().await,
            Event::BackgroundTaskStarted { .. }
        ));
        fixture.parked().await;
        let new = new_tailer.spawn(Some(started("toolu_1"))).await.unwrap();
        assert!(matches!(
            fixture.next().await,
            Event::BackgroundTaskStarted { .. }
        ));
        tokio::time::timeout(Duration::from_secs(5), old)
            .await
            .unwrap()
            .unwrap();
        fixture.parked().await;
        fixture
            .append(&notification_line("t-1", Some("completed")).replace("toolu_1", "toolu_old"));
        fixture.parked().await;
        assert!(fixture.rx.try_recv().is_err());
        fixture.append(&notification_line("t-1", Some("completed")));
        assert_eq!(finished_id(fixture.next().await), "t-1");
        tokio::time::timeout(Duration::from_secs(5), new)
            .await
            .unwrap()
            .unwrap();
        fixture.released().await;
        fixture.drop_sender();
        assert!(fixture.rx.recv().await.is_none());
    }
}
