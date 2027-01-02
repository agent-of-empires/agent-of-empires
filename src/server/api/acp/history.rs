//! Read endpoints: transcript replay, context primer, workspace files, worker
//! log, and importable native sessions.

use serde::{Deserialize, Serialize};

use crate::acp::event_store::ReplaySnapshot;
use crate::acp::protocol::{
    ContextPrimerQuery, ContextPrimerResponse, FilesResponse, ReplayQuery, ReplayResponse,
};
use crate::server::api::sessions::cityhall_block_non_structured;
use crate::server::api::{find_instance, instance_exists};

use super::*;

const DEFAULT_REPLAY_PAGE: usize = 1000;
const MAX_REPLAY_PAGE: usize = 2000;

const WORKER_LOG_DEFAULT_TAIL: usize = 200;
const WORKER_LOG_MAX_TAIL: usize = 2000;
/// Read window cap so a runaway log cannot pin the daemon.
const WORKER_LOG_MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// A modal rereads task output every couple of seconds, so its window is far smaller than a log's.
const TASK_OUTPUT_MAX_READ_BYTES: u64 = 256 * 1024;

const MAX_LISTED_FILES: usize = 5000;

fn blocking_failed(context: &str, e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{context}: {e}")).into_response()
}

/// Workspace files for the @-mention picker.
pub async fn acp_files(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Some(inst) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let root = PathBuf::from(&inst.project_path);
    match tokio::task::spawn_blocking(move || list_files(&root, MAX_LISTED_FILES)).await {
        Ok(Ok((files, truncated))) => Json(FilesResponse { files, truncated }).into_response(),
        Ok(Err(e)) => blocking_failed("file listing failed", e),
        Err(e) => blocking_failed("blocking task failed", e),
    }
}

/// Relative file paths under `root`, skipping dotfiles and build/VCS dirs.
/// Entries are walked in name order so the capped subset is deterministic.
fn list_files(root: &std::path::Path, cap: usize) -> std::io::Result<(Vec<String>, bool)> {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        "dist",
        "build",
        ".next",
        ".venv",
        ".cache",
        ".turbo",
        ".idea",
        ".vscode",
    ];
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut truncated = false;
    while let Some(dir) = stack.pop() {
        if out.len() >= cap {
            truncated = true;
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().to_string());
                    if out.len() >= cap {
                        truncated = true;
                        break;
                    }
                }
            }
        }
    }
    out.sort();
    Ok((out, truncated))
}

#[derive(Debug, Deserialize)]
pub struct WorkerLogQuery {
    pub tail: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct WorkerLogResponse {
    pub path: String,
    pub exists: bool,
    pub tail: String,
    pub lines_returned: usize,
    /// The file exceeded the read window, so the tail starts mid-file.
    pub truncated: bool,
}

/// Tail of the per-session runner log (what `aoe acp logs` reads).
pub async fn acp_worker_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<WorkerLogQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    if !instance_exists(&state, &id).await {
        return session_not_found();
    }
    let log_path = match crate::process::worker_registry::log_path_for(&id) {
        Ok(p) => p,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("invalid session id: {e}")).into_response();
        }
    };
    let tail = q
        .tail
        .unwrap_or(WORKER_LOG_DEFAULT_TAIL)
        .clamp(1, WORKER_LOG_MAX_TAIL);
    let path = log_path.display().to_string();
    match tokio::task::spawn_blocking(move || read_log_tail(&log_path, tail)).await {
        Ok(Ok((lines, truncated, exists))) => Json(WorkerLogResponse {
            path,
            exists,
            tail: lines.join("\n"),
            lines_returned: lines.len(),
            truncated,
        })
        .into_response(),
        Ok(Err(e)) => blocking_failed("worker log read failed", e),
        Err(e) => blocking_failed("blocking task failed", e),
    }
}

/// The last `tail` lines within the read window, as `(lines, truncated, exists)`.
pub(crate) fn read_log_tail(
    path: &std::path::Path,
    tail: usize,
) -> std::io::Result<(Vec<String>, bool, bool)> {
    match std::fs::File::open(path) {
        Ok(file) => read_tail(file, tail, WORKER_LOG_MAX_READ_BYTES),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), false, false)),
        Err(e) => Err(e),
    }
}

fn read_tail(
    mut file: std::fs::File,
    tail: usize,
    max_bytes: u64,
) -> std::io::Result<(Vec<String>, bool, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    let read_from = len.saturating_sub(max_bytes);
    let truncated = len > max_bytes;

    // The first line is partial unless the window starts right after a newline.
    let prev_is_newline = if truncated && read_from > 0 {
        let mut prev_byte = [0u8; 1];
        file.seek(SeekFrom::Start(read_from - 1))?;
        file.read_exact(&mut prev_byte)?;
        prev_byte[0] == b'\n'
    } else {
        false
    };

    file.seek(SeekFrom::Start(read_from))?;
    let window_len = len - read_from;
    let mut raw = Vec::with_capacity(window_len as usize);
    // `take` keeps a concurrent append from growing past the window.
    (&mut file).take(window_len).read_to_end(&mut raw)?;
    let buf = String::from_utf8_lossy(&raw);
    let mut lines: Vec<String> = buf.lines().map(|l| l.to_string()).collect();
    if truncated && !prev_is_newline && !lines.is_empty() {
        lines.remove(0);
    }
    let start = lines.len().saturating_sub(tail);
    Ok((lines[start..].to_vec(), truncated, true))
}

const TASK_OUTPUT_TAIL_LINES: usize = 5000;

#[derive(Debug, Serialize)]
pub struct TaskOutputResponse {
    /// False when the file is gone or lives off this host (sandboxed session).
    pub exists: bool,
    pub output: String,
    /// The output was cut: the file exceeded the read window or the line cap, so only its end is shown.
    pub truncated: bool,
}

/// Tail of a background shell's output file. The path is rebuilt from the
/// session and task ids, never taken from the client or the agent.
pub async fn acp_task_output(
    State(state): State<Arc<AppState>>,
    Path((id, task_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let Some(inst) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let claude_session = current_conversation_id(
        inst.acp_session_id.as_deref(),
        inst.agent_session_id.as_deref(),
    )
    .unwrap_or_default()
    .to_owned();
    let found = tokio::task::spawn_blocking(move || {
        let root = PathBuf::from("/tmp").join(format!("claude-{}", nix::unistd::getuid().as_raw()));
        match open_task_output(&root, &claude_session, &task_id) {
            Some(file) => read_task_tail(file),
            None => Ok((Vec::new(), false, false)),
        }
    })
    .await;
    match found {
        Ok(Ok((lines, truncated, exists))) => Json(TaskOutputResponse {
            exists,
            output: lines.join("\n"),
            truncated,
        })
        .into_response(),
        Ok(Err(e)) => blocking_failed("task output read failed", e),
        Err(e) => blocking_failed("blocking task failed", e),
    }
}

/// The task output tail; `truncated` also covers the line cap, not only the
/// byte window.
fn read_task_tail(file: std::fs::File) -> std::io::Result<(Vec<String>, bool, bool)> {
    // One extra line tells whether the line cap cut the output too.
    let (mut lines, truncated, exists) =
        read_tail(file, TASK_OUTPUT_TAIL_LINES + 1, TASK_OUTPUT_MAX_READ_BYTES)?;
    let cut = lines.len() > TASK_OUTPUT_TAIL_LINES;
    if cut {
        lines.remove(0);
    }
    Ok((lines, truncated || cut, exists))
}

/// The live structured conversation: the ACP assignment wins over a legacy
/// terminal id, which is unset on a fresh session and stale after a new one.
fn current_conversation_id<'a>(acp: Option<&'a str>, legacy: Option<&'a str>) -> Option<&'a str> {
    [acp, legacy]
        .into_iter()
        .flatten()
        .find(|id| !id.is_empty())
}

fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Opens `<root>/<project>/<session>/tasks/<task>.output`, where Claude Code
/// writes a backgrounded command's output under `/tmp/claude-<uid>`. Every
/// component is opened relative to its parent without following symlinks, and
/// the opened file must be a regular one, so a swapped path can neither
/// escape the tree nor block the read on a FIFO.
fn open_task_output(
    root: &std::path::Path,
    session_id: &str,
    task_id: &str,
) -> Option<std::fs::File> {
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::{fstat, Mode, SFlag};
    if !is_plain_id(session_id) || !is_plain_id(task_id) {
        tracing::debug!(target: "acp", "task output: rejected non-plain session or task id");
        return None;
    }
    let dir_flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY;
    let root_fd = open(root, dir_flags, Mode::empty())
        .inspect_err(|e| tracing::debug!(target: "acp", root = %root.display(), "task output: cannot open root: {e}"))
        .ok()?;
    // Another user's or a shared-writable root could serve forged output.
    let root_stat = fstat(&root_fd).ok()?;
    if root_stat.st_uid != nix::unistd::getuid().as_raw() || root_stat.st_mode & 0o022 != 0 {
        tracing::debug!(target: "acp", root = %root.display(), "task output: root owned by another user or group/world writable");
        return None;
    }
    let file_name = format!("{task_id}.output");
    std::fs::read_dir(root).ok()?.flatten().find_map(|project| {
        let project_fd = openat(
            &root_fd,
            project.file_name().as_os_str(),
            dir_flags,
            Mode::empty(),
        )
        .ok()?;
        let session_fd = openat(&project_fd, session_id, dir_flags, Mode::empty()).ok()?;
        let tasks_fd = openat(&session_fd, "tasks", dir_flags, Mode::empty()).ok()?;
        let file_fd = openat(
            &tasks_fd,
            file_name.as_str(),
            OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .ok()?;
        let kind = SFlag::from_bits_truncate(fstat(&file_fd).ok()?.st_mode as _) & SFlag::S_IFMT;
        if kind != SFlag::S_IFREG {
            tracing::debug!(target: "acp", "task output: leaf is not a regular file");
            return None;
        }
        Some(std::fs::File::from(file_fd))
    })
}

/// A markdown recap of the persisted transcript, offered after a failed
/// `session/load` left the agent without context (#1004).
pub async fn acp_context_primer(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ContextPrimerQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let events = match state.acp_event_store.replay_before(&id, q.before_seq) {
        Ok(events) => events,
        Err(error) => return blocking_failed("retained transcript read failed", error),
    };
    let primer = crate::acp::context_primer::build_context_primer(
        events
            .iter()
            .map(|stored| (stored.seq, stored.event.as_ref())),
        crate::acp::context_primer::PrimerOptions {
            before_seq: Some(q.before_seq),
            ..Default::default()
        },
    );
    Json(ContextPrimerResponse {
        primer: primer.text,
        included_event_count: primer.included_event_count,
        included_turn_count: primer.included_turn_count,
        truncated: primer.truncated,
        max_chars: primer.max_chars,
        unprocessed_prompt: primer.unprocessed_prompt,
    })
    .into_response()
}

/// Events read per batch when looking below a `view=rows` page.
const ROWS_PRIOR_BATCH: usize = 256;

/// Only an identified chunk before the page's first user turn can use an older marker.
fn prior_message_marker_for_page<'a>(
    events: impl IntoIterator<Item = &'a crate::acp::event_store::StoredEvent>,
    lookup: impl FnOnce(u64) -> anyhow::Result<Option<crate::acp::event_store::StoredEvent>>,
) -> anyhow::Result<Option<crate::acp::event_store::StoredEvent>> {
    use crate::acp::state::Event;
    let mut events = events.into_iter().peekable();
    let Some(first) = events.peek().map(|event| event.seq) else {
        return Ok(None);
    };
    for stored in events {
        match stored.event.as_ref() {
            Event::AgentMessageChunk {
                message_id: Some(_),
                ..
            }
            | Event::AgentMessageImage {
                message_id: Some(_),
                ..
            } => return lookup(first),
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. } => return Ok(None),
            _ => {}
        }
    }
    Ok(None)
}

/// The latest event below `before` that says which agent message a page
/// continues: a chunk with a message id, or a user turn, which resets it.
/// Walks retained history backward in batches until one is found.
fn prior_message_marker(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    before: u64,
    batch: usize,
) -> anyhow::Result<Option<crate::acp::event_store::StoredEvent>> {
    let mut cursor = before;
    loop {
        let page = store.replay_page_before(session_id, cursor, Some(batch))?;
        let marker = page.events.iter().rev().find(|stored| {
            matches!(
                stored.event.as_ref(),
                crate::acp::state::Event::AgentMessageChunk {
                    message_id: Some(_),
                    ..
                } | crate::acp::state::Event::AgentMessageImage {
                    message_id: Some(_),
                    ..
                } | crate::acp::state::Event::UserPromptSent { .. }
                    | crate::acp::state::Event::UserDiffCommentsPrompt { .. }
            )
        });
        if let Some(stored) = marker {
            return Ok(Some(stored.clone()));
        }
        match page.last_scanned_seq {
            Some(next) if page.has_more && next < cursor => cursor = next,
            _ => return Ok(None),
        }
    }
}

/// The chunks right below `before`, oldest first, of the message or thought
/// `events` continues. Failed handoffs, in the page or below it, don't end it.
fn chunk_run_before(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    before: u64,
    events: &[crate::acp::event_store::StoredEvent],
    batch: usize,
) -> anyhow::Result<Vec<crate::acp::event_store::StoredEvent>> {
    use crate::acp::state::Event;
    let kind = |event: &Event| match event {
        Event::AgentMessageChunk { .. } | Event::AgentMessageImage { .. } => Some(true),
        Event::AgentThoughtChunk { .. } => Some(false),
        _ => None,
    };
    let labels_only = |event: &Event| matches!(event, Event::PromptHandoffFailed { .. });
    let mut run = Vec::new();
    let first = events.iter().find(|stored| !labels_only(&stored.event));
    let Some(open) = first.and_then(|stored| kind(&stored.event)) else {
        return Ok(run);
    };
    let mut cursor = before;
    loop {
        let page = store.replay_page_before(session_id, cursor, Some(batch))?;
        for stored in page.events.into_iter().rev() {
            if labels_only(&stored.event) {
                continue;
            }
            if kind(&stored.event) != Some(open) {
                run.reverse();
                return Ok(run);
            }
            run.push(stored);
        }
        match page.last_scanned_seq {
            Some(next) if page.has_more && next < cursor => cursor = next,
            _ => {
                run.reverse();
                return Ok(run);
            }
        }
    }
}

fn page_model(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    events: &[crate::acp::event_store::StoredEvent],
) -> anyhow::Result<crate::acp::transcript::TranscriptModel> {
    use crate::acp::transcript::TranscriptModel;
    let Some(first) = events.first() else {
        return Ok(TranscriptModel::new());
    };
    let lowest = first.seq;
    if let Some(grouping) = store.transcript_grouping_before(session_id, lowest) {
        return Ok(TranscriptModel::from_grouping(grouping, lowest - 1));
    }
    let mut model = TranscriptModel::new();
    let run = chunk_run_before(store, session_id, lowest, events, ROWS_PRIOR_BATCH)?;
    if let Some(prior) = prior_message_marker_for_page(run.iter().chain(events), |lowest| {
        prior_message_marker(store, session_id, lowest, ROWS_PRIOR_BATCH)
    })? {
        model.observe_prior(prior.seq, &prior.event, &prior.metadata);
    }
    model.observe_run(&run);
    // Last, since the marker observed above may be older than the Turn's boundary.
    model.set_unprompted_turn(store.unprompted_turn_before(session_id, lowest));
    model.set_imported(store.imported_before(session_id, lowest));
    Ok(model)
}

/// Paged transcript replay from the durable event store. `before` pages
/// backward; `view=rows` returns the page folded into transcript rows with
/// identical paging metadata.
pub async fn acp_replay(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ReplayQuery>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let limit = q
        .limit
        .map(|l| l as usize)
        .unwrap_or(DEFAULT_REPLAY_PAGE)
        .clamp(1, MAX_REPLAY_PAGE);
    let backward = q.before.is_some();
    let (snapshot, history_identity) = if q.view.as_deref() == Some("retained") {
        match state.acp_event_store.retained_page(
            &id,
            q.since,
            q.before,
            limit,
            q.history_identity.as_deref(),
        ) {
            Ok(Some((page, identity))) => (ReplaySnapshot { page, floor: None }, Some(identity)),
            Ok(None) => {
                return (StatusCode::CONFLICT, "retained history changed during read")
                    .into_response()
            }
            Err(error) => return blocking_failed("retained history read failed", error),
        }
    } else {
        let snapshot = match q.before {
            Some(before) => {
                match state
                    .acp_event_store
                    .replay_page_before(&id, before, Some(limit))
                {
                    Ok(page) => ReplaySnapshot { page, floor: None },
                    Err(error) => return blocking_failed("replay read failed", error),
                }
            }
            None => match state
                .acp_event_store
                .replay_page_with_floor(&id, q.since, Some(limit))
            {
                Ok(snapshot) => snapshot,
                Err(error) => return blocking_failed("replay read failed", error),
            },
        };
        (snapshot, None)
    };
    let ReplaySnapshot { mut page, floor } = snapshot;
    let recorded = std::mem::take(&mut page.recorded_at);
    let (highest_seq, lowest_seq, next_cursor, has_more) = (
        page.highest_seq,
        page.lowest_seq,
        page.last_scanned_seq,
        page.has_more,
    );
    let (frames, rows, recorded_at) = if q.view.as_deref() == Some("rows") {
        let mut model = match page_model(&state.acp_event_store, &id, &page.events) {
            Ok(model) => model,
            Err(error) => return blocking_failed("prior history read failed", error),
        };
        for stored in &page.events {
            model.apply_recorded_event(
                stored.seq,
                &stored.event,
                recorded.get(&stored.seq).copied(),
                &stored.metadata,
            );
        }
        let sent = model.rows().iter().filter(|r| r.prompt_seq.is_some());
        let prompts: Vec<_> = sent.map(|r| r.id.as_str()).collect();
        let last = page.events.last().map_or(0, |stored| stored.seq);
        if last < highest_seq && !prompts.is_empty() {
            let store = &state.acp_event_store;
            let Some(later) = store.handoffs_after(&id, last, &prompts) else {
                return blocking_failed("replay read failed", "later handoffs");
            };
            // Each is about a row the page has: a failure labels it, a retry replaces it.
            for (stored, at) in later {
                model.apply_recorded_event(stored.seq, &stored.event, at, &stored.metadata);
            }
        }
        (Vec::new(), Some(model.rows().to_vec()), Default::default())
    } else {
        let handoffs = q.handoffs == Some(1);
        page.events
            .retain(|stored| stored.event.in_raw_stream(true, handoffs));
        // Only the retained reader folds frames, so only it gets their times, and
        // only the frames sent: a scan also reads rows past the page and rows it can't decode.
        let times = match history_identity {
            Some(_) => page
                .events
                .iter()
                .filter_map(|stored| Some((stored.seq, *recorded.get(&stored.seq)?)))
                .collect(),
            None => Default::default(),
        };
        let frames = page
            .events
            .into_iter()
            .map(|stored| {
                crate::server::AcpBroadcastFrame::from_qualified(
                    id.clone(),
                    stored.seq,
                    stored.event,
                    &stored.metadata,
                    None,
                    None,
                    None,
                )
            })
            .collect();
        (frames, None, times)
    };
    let lost = !backward && crate::acp::event_store::cursor_evicted(q.since, floor);
    Json(ReplayResponse {
        frames,
        lost,
        highest_seq,
        lowest_seq,
        next_cursor,
        has_more,
        recorded_at,
        rows,
        history_identity,
    })
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ImportableSessionsQuery {
    pub agent: String,
    /// The wizard's selected profile, so the list reads the store create will re-list from.
    pub profile: Option<String>,
}

/// Namespace-protected inputs only: no native store resolution or worktree scan.
#[derive(PartialEq, Eq)]
struct NativeImportSettings {
    profile: String,
    identity: Option<(u64, u64)>,
    call: Option<crate::plugin::native_data::SessionsSnapshot>,
}

fn native_import_settings(
    agent: &str,
    profile: &str,
) -> (NativeImportSettings, Option<crate::session::Storage>) {
    let profile = crate::session::config::effective_profile(profile);
    let storage = crate::session::Storage::open_reference(&profile).ok();
    let settings = NativeImportSettings {
        identity: storage
            .as_ref()
            .and_then(|storage| storage.bound_profile_identity().ok()),
        call: crate::plugin::native_data::sessions_snapshot(agent, &profile),
        profile,
    };
    (settings, storage)
}

/// Lists sessions the agent can import for the picker or for the proposed `import` launch.
/// Claude needs a store binding, so its plugin answers or AoE scans its disk store.
/// Release `namespace` before native store resolution, scans, or a provider call.
pub(crate) async fn importable_sessions(
    state: &AppState,
    agent: &str,
    profile: &str,
    import: Option<crate::acp::session_listing::ImportLaunch>,
    namespace: Option<tokio::sync::RwLockReadGuard<'_, ()>>,
) -> Result<crate::session::import::ImportableList, crate::acp::acp_client::ListSessionsError> {
    use crate::acp::acp_client::ListSessionsError;
    use crate::session::import::{retain_importable, worktree_dir_markers, Owned};
    if !crate::server::api::agent_policy().await.allows(agent) {
        return Err(ListSessionsError::NotAllowed);
    }
    let join_failed = |e: tokio::task::JoinError| ListSessionsError::Failed(e.to_string());
    let snapshot = || {
        let (agent, profile) = (agent.to_string(), profile.to_string());
        tokio::task::spawn_blocking(move || native_import_settings(&agent, &profile))
    };
    let namespace = match namespace {
        Some(namespace) => namespace,
        None => state.profile_namespace.read().await,
    };
    // Keep the original directory open so deletion cannot recycle its inode
    // into a replacement profile while native filesystem work is in flight.
    let (selected, _profile_binding) = snapshot().await.map_err(join_failed)?;
    let claude = matches!(agent, "claude" | "claude-code");
    // The adapter listing path retains its existing namespace contract. Native
    // providers must release it even before the worktree scan and store lookup.
    let namespace = if claude {
        drop(namespace);
        None
    } else {
        Some(namespace)
    };
    let markers = tokio::task::spawn_blocking(worktree_dir_markers)
        .await
        .map_err(join_failed)?;
    let owned = {
        let instances = state.instances.read().await;
        Owned::new(&instances, markers)
    };
    if !claude {
        match crate::acp::session_listing::list_agent_sessions(agent, profile, import, &owned).await
        {
            Err(ListSessionsError::Unsupported) => {}
            listed => {
                let listed = listed?;
                return Ok(retain_importable(listed.sessions, &owned, listed.truncated));
            }
        }
    }
    drop(namespace);
    let failed = |e: anyhow::Error| {
        use crate::plugin::native_data::{PluginFailed, SettingsChanged};
        tracing::warn!(target: "plugin.host", agent, error = %format_args!("{e:#}"), "native sessions not listed");
        let retry = "Open the Import session tab again to retry.";
        ListSessionsError::Failed(if let Some(failed) = PluginFailed::of(&e) {
            format!(
                "The plugin that lists this agent's sessions failed. {retry} {}",
                failed.advice()
            )
        } else if e.is::<SettingsChanged>() {
            format!("This agent's settings changed while its sessions were listed. {retry}")
        } else {
            "AoE could not list this agent's sessions. The Daemon's log says why.".to_string()
        })
    };
    if let Some(call) = selected.call.clone() {
        let call = tokio::task::spawn_blocking(move || call.resolve())
            .await
            .map_err(join_failed)?;
        let call = call.map_err(failed)?;
        let reply = call.dispatch().await.map_err(failed)?;
        let question = call.question();
        // Stats every entry, then resolves the current route without namespace exclusion.
        let listed = tokio::task::spawn_blocking(move || call.sessions(reply))
            .await
            .map_err(join_failed)?
            .map_err(failed)?;
        let (resolved, _) = snapshot().await.map_err(join_failed)?;
        let now = resolved.call.clone();
        let now = tokio::task::spawn_blocking(move || now.map(|call| call.resolve()).transpose())
            .await
            .map_err(join_failed)?
            .map_err(failed)?;
        // A profile may have been renamed/replaced, or settings changed while the
        // filesystem lookup was blocked. Only config/profile reads belong under this guard.
        let _namespace = state.profile_namespace.read().await;
        let (current, _) = snapshot().await.map_err(join_failed)?;
        if current != selected
            || current != resolved
            || now.map(|now| now.question()) != Some(question)
        {
            return Err(failed(crate::plugin::native_data::SettingsChanged.into()));
        }
        return Ok(retain_importable(listed.sessions, &owned, listed.truncated));
    }
    if !claude
        || !crate::session::claude_import::disk_import_allowed(
            &crate::acp::AgentRegistry::with_defaults(),
            agent,
        )
    {
        return Err(ListSessionsError::Unsupported);
    }
    let scanned = tokio::task::spawn_blocking(crate::session::claude_import::scan_sessions)
        .await
        .map_err(join_failed)?;
    let _namespace = state.profile_namespace.read().await;
    if snapshot().await.map_err(join_failed)?.0 != selected {
        return Err(failed(crate::plugin::native_data::SettingsChanged.into()));
    }
    Ok(retain_importable(
        scanned.into_iter().map(Into::into).collect(),
        &owned,
        false,
    ))
}

pub(crate) fn list_error_response(e: crate::acp::acp_client::ListSessionsError) -> Response {
    use crate::acp::acp_client::ListSessionsError as E;
    let (status, code) = match &e {
        E::UnknownAgent => (StatusCode::BAD_REQUEST, "unknown_agent"),
        E::NotInstalled => (StatusCode::BAD_REQUEST, "agent_not_installed"),
        E::NotAllowed => (StatusCode::FORBIDDEN, "agent_not_allowed"),
        E::Unsupported => (StatusCode::UNPROCESSABLE_ENTITY, "list_unsupported"),
        E::OtherAdapter => (StatusCode::UNPROCESSABLE_ENTITY, "import_other_adapter"),
        E::PluginChanged | E::Timeout(_) | E::Failed(_) => (StatusCode::BAD_GATEWAY, "list_failed"),
    };
    crate::server::api::api_error(status, code, e.to_string())
}

/// Blocked in read-only mode: it exposes titles and paths outside AoE state (#2276).
pub async fn list_importable_sessions(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<ImportableSessionsQuery>,
) -> impl IntoResponse {
    // Native session discovery exposes titles and paths outside this mode's scope.
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    let namespace = state.profile_namespace.read().await;
    let profile = q.profile.filter(|p| !p.is_empty());
    if let Some(resp) = profile
        .as_deref()
        .and_then(crate::server::api::unknown_profile_response)
    {
        return resp;
    }
    let profile = profile.unwrap_or_else(|| state.served_profile().clone());
    match importable_sessions(&state, &q.agent, &profile, None, Some(namespace)).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => list_error_response(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::Event;
    use std::io::Write;

    #[test]
    fn task_output_is_opened_beneath_the_tree_as_a_regular_file() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let tasks = root.path().join("-proj").join("sess-1").join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        std::fs::write(tasks.join("abc123.output"), "hi").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", tasks.join("link.output")).unwrap();
        nix::unistd::mkfifo(&tasks.join("fifo.output"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_tasks = outside.path().join("sess-2").join("tasks");
        std::fs::create_dir_all(&outside_tasks).unwrap();
        std::fs::write(outside_tasks.join("abc123.output"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("-linked")).unwrap();

        let open = |session: &str, task: &str| open_task_output(root.path(), session, task);
        let mut text = String::new();
        open("sess-1", "abc123")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "hi");
        assert!(open("sess-1", "missing").is_none());
        assert!(
            open("sess-1", "link").is_none(),
            "symlinks are not followed"
        );
        assert!(
            open("sess-1", "fifo").is_none(),
            "a FIFO is not a regular file"
        );
        assert!(
            open("sess-2", "abc123").is_none(),
            "a symlinked project directory is not followed"
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            open("sess-1", "abc123").is_none(),
            "a writable root is rejected"
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        for bad in ["", "../x", "a/b", "..", "a.b"] {
            assert!(open("sess-1", bad).is_none(), "task id {bad:?}");
            assert!(open(bad, "abc123").is_none(), "session id {bad:?}");
        }
    }

    #[test]
    fn read_log_tail_windows_and_partial_lines() {
        let dir = tempfile::tempdir().unwrap();

        let (lines, truncated, exists) =
            read_log_tail(&dir.path().join("missing.log"), 100).unwrap();
        assert!(lines.is_empty() && !truncated && !exists);

        let path = dir.path().join("a.log");
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0..10 {
            writeln!(f, "line {i}").unwrap();
        }
        drop(f);
        assert_eq!(
            read_log_tail(&path, 3).unwrap(),
            (
                vec!["line 7".to_string(), "line 8".into(), "line 9".into()],
                false,
                true
            )
        );
        assert_eq!(read_log_tail(&path, 999).unwrap().0.len(), 10);

        // (padding past the window, expected first line when truncated)
        let window = WORKER_LOG_MAX_READ_BYTES as usize;
        for (big_len, first) in [(window - 1, Some("first")), (window + 64, None)] {
            let path = dir.path().join(format!("big-{big_len}.log"));
            let mut f = std::fs::File::create(&path).unwrap();
            let big_line = "x".repeat(big_len);
            writeln!(f, "{big_line}").unwrap();
            writeln!(f, "first").unwrap();
            writeln!(f, "second").unwrap();
            drop(f);
            let (lines, truncated, exists) = read_log_tail(&path, 10).unwrap();
            assert!(truncated && exists);
            assert_eq!(lines.last().map(String::as_str), Some("second"));
            assert!(!lines.contains(&big_line));
            if let Some(first) = first {
                assert_eq!(lines.first().map(String::as_str), Some(first));
            }
        }
    }

    #[test]
    fn list_files_sorts_skips_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("b.rs"), "").unwrap();
        std::fs::write(root.join("a.rs"), "").unwrap();
        std::fs::write(root.join(".hidden"), "").unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("c.rs"), "").unwrap();
        // Dotfiles are skipped at every level.
        std::fs::write(root.join("sub").join(".env"), "").unwrap();
        for skip in [".git", "node_modules", "target"] {
            std::fs::create_dir(root.join(skip)).unwrap();
            std::fs::write(root.join(skip).join("junk"), "").unwrap();
        }

        assert_eq!(
            list_files(root, 5000).unwrap(),
            (vec!["a.rs".into(), "b.rs".into(), "sub/c.rs".into()], false)
        );
        assert_eq!(
            list_files(root, 2).unwrap(),
            (vec!["a.rs".into(), "b.rs".into()], true)
        );
    }

    #[tokio::test]
    async fn import_discovery_refuses_cityhall_and_read_only_before_listing() {
        for cityhall in [false, true] {
            for agent in ["claude", "codex"] {
                let state = crate::server::test_support::build_test_app_state_configured(
                    Vec::new(),
                    |state| {
                        state.cityhall_mode = cityhall;
                        state.read_only = !cityhall;
                    },
                );
                let response = list_importable_sessions(
                    State(state),
                    axum::extract::Query(ImportableSessionsQuery {
                        agent: agent.into(),
                        profile: Some("missing-profile".into()),
                    }),
                )
                .await
                .into_response();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    body["error"],
                    if cityhall {
                        "cityhall_mode"
                    } else {
                        "read_only"
                    },
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn importable_sessions_lists_the_selected_profile_and_never_launches_a_denied_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ran = tmp.path().join("ran");
        let pi_acp = bin.join("pi-acp");
        std::fs::write(
            &pi_acp,
            format!(
                r#"#!/bin/sh
touch '{}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"list":{{}}}}}}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"s","cwd":"%s"}}]}}}}\n' "$id" "$PI_CODING_AGENT_DIR" ;;
  esac
done
"#,
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &pi_acp,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        // aoe runs its pinned pi-acp only from its own install or the prebuilt dir.
        let _env = crate::session::test_support::isolate_home(tmp.path())
            .and_set("PATH", path)
            .and_set("AOE_ACP_ADAPTERS_DIR", &bin);
        for name in ["a", "b"] {
            let profile: crate::session::config::profile_config::ProfileConfig = toml::from_str(
                &format!(r#"environment = ["PI_CODING_AGENT_DIR=/stores/{name}"]"#),
            )
            .unwrap();
            crate::session::config::profile_config::save_profile_config(name, &profile).unwrap();
        }

        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let get = |profile: Option<&str>| {
            let q = ImportableSessionsQuery {
                agent: "pi".into(),
                profile: profile.map(str::to_owned),
            };
            let state = state.clone();
            async move {
                let resp = list_importable_sessions(State(state), axum::extract::Query(q))
                    .await
                    .into_response();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                (status, body)
            }
        };
        for name in ["a", "b"] {
            let (status, body) = get(Some(name)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["sessions"][0]["cwd"], format!("/stores/{name}"));
        }
        let served_profile = state.served_profile().to_string();
        state.rename_served_profile(&served_profile, "b");
        for profile in [None, Some("")] {
            let (status, body) = get(profile).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["sessions"][0]["cwd"], "/stores/b");
        }
        state.rename_served_profile("b", "a");
        let (status, body) = get(None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions"][0]["cwd"], "/stores/a");
        let (status, body) = get(Some("missing")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "profile_not_found");

        crate::session::config::update_config(|c| {
            c.acp.restrict_agents = true;
            c.acp.allowed_agents = vec!["claude".to_string()];
        })
        .unwrap();
        std::fs::remove_file(&ran).unwrap();
        let (status, body) = get(Some("a")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "agent_not_allowed");
        assert!(!ran.exists(), "a denied adapter must not be spawned");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn importable_sessions_come_from_the_owning_plugin_bound_to_the_resolved_store() {
        use crate::plugin::native_data::test_support::FakeProvider;
        let home = tempfile::tempdir().unwrap();
        let home_dir = home.path().canonicalize().unwrap();
        let _env = crate::session::test_support::isolate_home(&home_dir)
            .and_set("CLAUDE_CONFIG_DIR", home_dir.join("store"));
        let decoy = home_dir.join("store/projects/p");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::write(
            decoy.join("decoy.jsonl"),
            r#"{"type":"user","cwd":"/tmp","message":{"content":"hi"}}"#,
        )
        .unwrap();
        let (provider, _slot, _registry) = FakeProvider::install();
        let state = crate::server::test_support::build_test_app_state(Vec::new());

        provider.answer(Some(serde_json::json!({ "sessions": [
            { "id": "good", "cwd": "/work", "title": "T" },
            { "id": "--flag", "cwd": "/work" },
            { "id": "relative", "cwd": "work" },
            { "cwd": "/work" },
        ] })));
        let list = importable_sessions(&state, "claude", "", None, None)
            .await
            .unwrap();
        let [session] = list.sessions.as_slice() else {
            panic!("{list:?}");
        };
        assert_eq!(session.session_id, "good");
        let binding = session.conversation_binding.as_ref().unwrap();
        let execution = binding.execution.as_ref().unwrap();
        assert_eq!(execution.stores, [home_dir.join("store")]);
        assert_eq!(
            provider.params.lock().unwrap()[0]["store"],
            serde_json::json!({ "dir": home_dir.join("store"), "exported": true })
        );

        // Nothing is listed for a store the settings left during the call.
        *provider.during_call.lock().unwrap() = Some(|| std::env::remove_var("CLAUDE_CONFIG_DIR"));
        let moved = importable_sessions(&state, "claude", "", None, None).await;
        assert!(moved.unwrap_err().to_string().contains("settings"));

        // Neither a failed call nor a reply with no usable entry reads as an empty store.
        for reply in [
            None,
            Some(serde_json::json!({ "sessions": [{ "cwd": "/work" }] })),
        ] {
            provider.answer(reply);
            let error = importable_sessions(&state, "claude", "", None, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("disable the Takeover plugin"), "{error}");
            assert!(!error.contains("list_native"), "{error}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_store_lookup_releases_namespace_and_refuses_stale_profiles() {
        use crate::plugin::native_data::test_support::{on_next_store_resolution, FakeProvider};
        let home = tempfile::tempdir().unwrap();
        let home_dir = home.path().canonicalize().unwrap();
        let _env = crate::session::test_support::isolate_home(&home_dir)
            .and_set("CLAUDE_CONFIG_DIR", home_dir.join("store"));
        let (provider, _slot, _registry) = FakeProvider::install();
        provider.answer(Some(serde_json::json!({ "sessions": [
            { "id": "accepted", "cwd": "/work" }
        ] })));
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        for change in [
            "unchanged",
            "store-changed",
            "renamed",
            "replaced",
            "recreated",
        ] {
            let profile = format!("lookup-{change}");
            drop(crate::session::Storage::new_unwatched(&profile).unwrap());
            let root = crate::session::get_profile_dir_path(&profile).unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            on_next_store_resolution(move || {
                _ = entered_tx.send(());
                released
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            });
            let reading_state = state.clone();
            let reading_profile = profile.clone();
            let listing = tokio::spawn(async move {
                let namespace = reading_state.profile_namespace.read().await;
                importable_sessions(
                    &reading_state,
                    "claude",
                    &reading_profile,
                    None,
                    Some(namespace),
                )
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), entered)
                .await
                .unwrap()
                .unwrap();
            let namespace = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                state.profile_namespace.write(),
            )
            .await
            .expect("native store lookup must not hold the namespace");
            match change {
                "store-changed" => {
                    std::env::set_var("CLAUDE_CONFIG_DIR", home_dir.join("relocated"));
                }
                "renamed" | "replaced" => {
                    std::fs::rename(&root, root.with_extension("moved")).unwrap();
                    if change == "replaced" {
                        std::fs::create_dir(&root).unwrap();
                    }
                }
                "recreated" => {
                    std::fs::remove_dir_all(&root).unwrap();
                    std::fs::create_dir(&root).unwrap();
                }
                _ => {}
            }
            drop(namespace);
            release.send(()).unwrap();
            let listed = listing.await.unwrap();
            if change == "unchanged" {
                let listed = listed.unwrap();
                assert_eq!(listed.sessions[0].session_id, "accepted");
                assert_eq!(
                    listed.sessions[0]
                        .conversation_binding
                        .as_ref()
                        .unwrap()
                        .execution
                        .as_ref()
                        .unwrap()
                        .stores,
                    [home_dir.join("store")]
                );
            } else {
                assert!(
                    listed.unwrap_err().to_string().contains("settings"),
                    "{change}"
                );
            }
            std::env::set_var("CLAUDE_CONFIG_DIR", home_dir.join("store"));
        }
    }

    /// A rows page that opens on a new agent message marks it, from the
    /// events just below the page.
    #[tokio::test]
    async fn acp_replay_view_rows_marks_a_message_that_continues_the_previous_page() {
        let chunk = |text: &str, message_id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(message_id.into()),
        };
        let prompt = || Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "status".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        // More invisible events between the messages than a fixed lookback
        // would have read, within the test store's retention.
        let thoughts = || std::iter::repeat_n(Event::ThinkingStarted, 70);
        // (events before the page, page events, message_start per page row)
        let cases: [(Vec<Event>, Vec<Event>, Vec<bool>); 6] = [
            (
                vec![prompt(), chunk("for #4656.", "m-a")],
                vec![chunk("", "m-b"), chunk("The waiter has the lock.", "m-b")],
                vec![true, false],
            ),
            (
                std::iter::once(prompt())
                    .chain([chunk("for #4656.", "m-a")])
                    .chain(thoughts())
                    .collect(),
                vec![chunk("", "m-b"), chunk("The waiter has the lock.", "m-b")],
                vec![true, false],
            ),
            (
                std::iter::once(prompt())
                    .chain([chunk("Still ", "m-a")])
                    .chain(thoughts())
                    .collect(),
                vec![chunk("going.", "m-a")],
                vec![false],
            ),
            (
                vec![chunk("earlier turn", "m-a"), prompt()],
                vec![chunk("", "m-b"), chunk("New turn.", "m-b")],
                vec![false, false],
            ),
            (
                vec![chunk("earlier message", "m-a")],
                vec![
                    Event::AgentMessageChunk {
                        text: "id-less prefix".into(),
                        message_id: None,
                    },
                    chunk("new message", "m-b"),
                ],
                vec![false, true],
            ),
            (
                vec![chunk("earlier turn", "m-a")],
                vec![prompt(), chunk("new turn", "m-b")],
                vec![false],
            ),
        ];
        for (before, page, expected) in cases {
            let inst = crate::session::Instance::new("t", "/tmp");
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let since = before.len() as u64;
            for (i, ev) in before.iter().chain(&page).enumerate() {
                state
                    .acp_event_store
                    .record(
                        &id,
                        i as u64 + 1,
                        ev,
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .expect("record");
            }
            let q = ReplayQuery {
                since,
                limit: None,
                before: None,
                view: Some("rows".into()),
                history_identity: None,
                handoffs: None,
            };
            let resp = acp_replay(State(state), Path(id), axum::extract::Query(q))
                .await
                .into_response();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let rows = serde_json::from_slice::<ReplayResponse>(&bytes)
                .unwrap()
                .rows
                .expect("rows present");
            let starts: Vec<bool> = rows
                .iter()
                .filter(|r| r.kind == crate::acp::transcript::TranscriptRowKind::Message)
                .map(|r| r.message_start)
                .collect();
            assert_eq!(starts, expected, "{} events before the page", before.len());
        }
    }

    use crate::acp::state::test_support::prompt;
    use crate::acp::transcript::{TranscriptModel, TranscriptRow};

    fn agent_message(text: &str, id: Option<&str>) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        }
    }

    fn numbered(log: Vec<Event>) -> Vec<(u64, Event)> {
        (1..).zip(log).collect()
    }

    fn state_with_log(log: &[(u64, Event)]) -> (Arc<AppState>, String) {
        state_with_capped_log(log, 0)
    }

    /// With a cap, the store keeps no transcript grouping.
    fn state_with_capped_log(log: &[(u64, Event)], max_events: usize) -> (Arc<AppState>, String) {
        let inst = crate::session::Instance::new("t", "/tmp");
        let id = inst.id.clone();
        let store = Arc::new(
            crate::acp::event_store::EventStore::temporary_for_test(max_events)
                .expect("event store"),
        );
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            vec![inst],
            Vec::new(),
            Vec::new(),
            None,
            Some(store),
            |_| {},
            |s| s,
        );
        for (seq, event) in log {
            state
                .acp_event_store
                .record(
                    &id,
                    *seq,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .expect("record");
        }
        (state, id)
    }

    fn folded(log: &[(u64, Event)]) -> TranscriptModel {
        let mut model = TranscriptModel::new();
        for (seq, event) in log {
            model.apply_event(*seq, event);
        }
        model
    }

    #[derive(Debug, Clone, Copy)]
    enum Cursor {
        Since(u64),
        Before(u64),
    }

    async fn rows_page(
        state: &Arc<AppState>,
        id: &str,
        cursor: Cursor,
        limit: Option<u64>,
    ) -> Vec<TranscriptRow> {
        let (since, before) = match cursor {
            Cursor::Since(since) => (since, None),
            Cursor::Before(before) => (0, Some(before)),
        };
        let q = ReplayQuery {
            since,
            limit,
            before,
            view: Some("rows".into()),
            history_identity: None,
            handoffs: None,
        };
        let resp = acp_replay(
            State(Arc::clone(state)),
            Path(id.to_string()),
            axum::extract::Query(q),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK, "{cursor:?} limit {limit:?}");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24)
            .await
            .unwrap();
        serde_json::from_slice::<ReplayResponse>(&bytes)
            .unwrap()
            .rows
            .expect("rows present")
    }

    async fn rows_page_and_rows_read(
        state: &Arc<AppState>,
        id: &str,
        cursor: Cursor,
        limit: Option<u64>,
    ) -> (Vec<TranscriptRow>, u64) {
        let before = state.acp_event_store.rows_read();
        let rows = rows_page(state, id, cursor, limit).await;
        (rows, state.acp_event_store.rows_read() - before)
    }

    fn assert_follows_fold(rows: &[TranscriptRow], fold: &TranscriptModel, context: &str) {
        for row in rows {
            let want = fold
                .rows()
                .iter()
                .find(|r| r.id == row.id)
                .unwrap_or_else(|| panic!("{context}: the fold has no row {}", row.id));
            assert_eq!(
                (&row.group_id, row.message_start, row.unprompted_turn),
                (&want.group_id, want.message_start, want.unprompted_turn),
                "{context}: {}",
                row.id
            );
        }
    }

    #[tokio::test]
    async fn a_failed_handoff_does_not_end_the_run_a_page_continues() {
        use crate::acp::state::test_support::handoff_failed;
        let thought = |text: &str| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: None,
        };
        for [one, two] in [
            [agent_message("one ", None), agent_message("two", None)],
            [thought("one "), thought("two")],
        ] {
            let log = numbered(vec![prompt("lost"), one, handoff_failed(1), two]);
            let fold = folded(&log);
            let (state, id) = state_with_capped_log(&log, 100);
            for (cursor, limit) in [
                // The first two pages start with the failure, the last with the chunk after it.
                (Cursor::Since(2), None),
                (Cursor::Before(5), Some(2)),
                (Cursor::Since(3), None),
            ] {
                let rows = rows_page(&state, &id, cursor, limit).await;
                assert_eq!(rows.len(), 1, "{cursor:?}");
                assert_follows_fold(&rows, &fold, &format!("{:?} {cursor:?}", log[1].1));
            }
        }
    }

    #[tokio::test]
    async fn a_rows_page_reads_the_same_rows_whatever_the_length_of_the_run_it_continues() {
        let mut reads = Vec::new();
        for run_length in [50u64, 5000] {
            let log = numbered(
                std::iter::once(prompt("go"))
                    .chain((0..run_length).map(|_| agent_message("x", None)))
                    .collect(),
            );
            let head = log.len() as u64;
            let fold = folded(&log);
            let (state, id) = state_with_log(&log);
            let mut run_reads = Vec::new();
            for distance_from_end in [0, 20] {
                let first_seq = head - distance_from_end;
                for cursor in [Cursor::Since(first_seq - 1), Cursor::Before(first_seq + 1)] {
                    let (rows, read) = rows_page_and_rows_read(&state, &id, cursor, Some(1)).await;
                    assert_eq!(
                        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                        [format!("msg-{first_seq}")],
                        "run {run_length}: {cursor:?}"
                    );
                    assert_follows_fold(&rows, &fold, &format!("run {run_length}: {cursor:?}"));
                    run_reads.push((distance_from_end, format!("{cursor:?}"), read));
                }
            }
            reads.push(run_reads);
        }
        assert_eq!(reads[0].len(), 4);
        for (short, long) in reads[0].iter().zip(&reads[1]) {
            assert_eq!(
                short.2, long.2,
                "rows read at {} from the end of the run, {}: 50 chunks vs 5000",
                short.0, short.1
            );
        }
    }

    #[tokio::test]
    async fn a_rows_page_labels_its_prompts_as_the_whole_log_does() {
        use crate::acp::state::{PromptHandoffFailure, PromptHandoffOutcome};
        let sent = |id: &str| {
            let mut event = prompt(id);
            if let Event::UserPromptSent { prompt_id, .. } = &mut event {
                *prompt_id = Some(id.into());
            }
            event
        };
        let failed = |id: &str, attempt| Event::PromptHandoffFailed {
            row_id: id.into(),
            failure: PromptHandoffFailure {
                outcome: PromptHandoffOutcome::Refused,
                reason: "worker gone".into(),
                attempt,
            },
        };
        let mut edited = sent("retried");
        if let Event::UserPromptSent { text, .. } = &mut edited {
            *text = "edited before the retry".into();
        }
        let log = numbered(vec![
            sent("retried"),
            failed("retried", 1),
            edited,
            sent("lost"),
            agent_message("x", None),
            failed("lost", 4),
            sent("delivered"),
            // Its first write was refused.
            failed("retried", 1),
        ]);
        let fold = folded(&log);
        let labelled = |rows: &[TranscriptRow]| {
            let labelled = rows.iter().filter(|r| r.handoff_failure.is_some());
            labelled.map(|r| r.id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(labelled(fold.rows()), ["lost"]);
        let (state, id) = state_with_log(&log);
        for limit in 1..=3 {
            for seq in 0..log.len() as u64 {
                for cursor in [Cursor::Since(seq), Cursor::Before(seq + 2)] {
                    let rows = rows_page(&state, &id, cursor, Some(limit)).await;
                    let has_lost = rows.iter().any(|r| r.id == "lost");
                    let want: &[&str] = if has_lost { &["lost"] } else { &[] };
                    assert_eq!(labelled(&rows), want, "{cursor:?} limit {limit}");
                    for row in &rows {
                        let same = |r: &&TranscriptRow| r.id == row.id;
                        let whole = fold.rows().iter().find(same).unwrap();
                        assert_eq!((&row.text, row.prompt_seq), (&whole.text, whole.prompt_seq));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn acp_replay_view_rows_matches_frames_pagination() {
        use crate::acp::transcript::TranscriptRowKind;

        let inst = crate::session::Instance::new("t", "/tmp");
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let events = [
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: "hello".into(),
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::AgentMessageChunk {
                text: "hi".into(),
                message_id: None,
            },
            Event::AgentMessageChunk {
                text: " there".into(),
                message_id: None,
            },
            Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            },
        ];
        for (i, ev) in events.iter().enumerate() {
            state
                .acp_event_store
                .record(
                    &id,
                    i as u64 + 1,
                    ev,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .expect("record");
        }

        let read = |view: Option<&str>| {
            let state = Arc::clone(&state);
            let id = id.clone();
            let q = ReplayQuery {
                since: 0,
                limit: Some(2),
                before: None,
                view: view.map(str::to_string),
                history_identity: None,
                handoffs: None,
            };
            async move {
                let resp = acp_replay(State(state), Path(id), axum::extract::Query(q))
                    .await
                    .into_response();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                serde_json::from_slice::<ReplayResponse>(&bytes).unwrap()
            }
        };

        let frames_resp = read(None).await;
        assert_eq!(frames_resp.frames.len(), 2);
        assert!(frames_resp.rows.is_none());
        assert!(frames_resp.has_more);

        let rows_resp = read(Some("rows")).await;
        assert!(rows_resp.frames.is_empty());
        assert_eq!(
            rows_resp
                .rows
                .as_ref()
                .expect("rows present")
                .iter()
                .map(|r| r.kind)
                .collect::<Vec<_>>(),
            vec![TranscriptRowKind::UserPrompt, TranscriptRowKind::Message]
        );
        assert_eq!(rows_resp.next_cursor, frames_resp.next_cursor);
        assert_eq!(rows_resp.has_more, frames_resp.has_more);
        assert_eq!(rows_resp.highest_seq, frames_resp.highest_seq);
        assert_eq!(rows_resp.lowest_seq, frames_resp.lowest_seq);
        assert_eq!(rows_resp.lost, frames_resp.lost);
    }

    #[tokio::test]
    async fn acp_replay_reports_lost_only_for_an_evicted_cursor() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        for seq in 5..=8 {
            state
                .acp_event_store
                .record(
                    "s-1",
                    seq,
                    &Event::ThinkingStarted,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        // (since, lost): below lowest-1, at the edges; a cursor past the head is not lost.
        for (since, lost) in [
            (3, true),
            (4, false),
            (8, false),
            (9, false),
            (u64::MAX, false),
        ] {
            let q = ReplayQuery {
                since,
                limit: None,
                before: None,
                view: None,
                history_identity: None,
                handoffs: None,
            };
            let resp = acp_replay(
                State(Arc::clone(&state)),
                Path("s-1".to_string()),
                axum::extract::Query(q),
            )
            .await
            .into_response();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = serde_json::from_slice::<ReplayResponse>(&bytes).unwrap();
            assert_eq!(body.lost, lost, "since {since}");
        }
    }

    #[tokio::test]
    async fn acp_replay_fails_when_the_event_table_cannot_be_read() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state
            .acp_event_store
            .record(
                "s-1",
                1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state.acp_event_store.test_set_unavailable(true);
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: None,
            view: None,
            history_identity: None,
            handoffs: None,
        };
        let resp = acp_replay(
            State(Arc::clone(&state)),
            Path("s-1".to_string()),
            axum::extract::Query(q),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn a_rows_page_fails_when_the_handoffs_after_it_cannot_be_read() {
        let (state, id) = state_with_log(&numbered(vec![prompt("a"), prompt("b")]));
        state.acp_event_store.test_fail_handoff_reads();
        for (limit, status) in [
            (1, StatusCode::INTERNAL_SERVER_ERROR),
            // Nothing comes after the last page, so it needs no such read.
            (2, StatusCode::OK),
        ] {
            let q = ReplayQuery {
                since: 0,
                limit: Some(limit),
                before: None,
                view: Some("rows".into()),
                history_identity: None,
                handoffs: None,
            };
            let resp = acp_replay(
                State(Arc::clone(&state)),
                Path(id.clone()),
                axum::extract::Query(q),
            )
            .await
            .into_response();
            assert_eq!(resp.status(), status, "limit {limit}");
        }
    }

    #[tokio::test]
    async fn raw_frames_carry_failed_handoffs_only_when_asked() {
        use crate::acp::state::test_support::handoff_failed;
        let (state, id) =
            state_with_log(&numbered(vec![prompt("a"), handoff_failed(1), prompt("b")]));
        for view in [None, Some("retained")] {
            for (handoffs, want) in [(None, vec![1, 3]), (Some(1), vec![1, 2, 3])] {
                let q = ReplayQuery {
                    view: view.map(Into::into),
                    handoffs,
                    ..Default::default()
                };
                let resp = acp_replay(
                    State(Arc::clone(&state)),
                    Path(id.clone()),
                    axum::extract::Query(q),
                )
                .await
                .into_response();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let page: ReplayResponse = serde_json::from_slice(&bytes).unwrap();
                let seqs: Vec<_> = page.frames.iter().map(|f| f.seq).collect();
                assert_eq!(seqs, want, "{view:?} {handoffs:?}");
                assert_eq!((page.highest_seq, page.next_cursor), (3, Some(3)));
            }
        }
    }

    #[tokio::test]
    async fn acp_replay_fails_when_the_replay_floor_cannot_be_read() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state
            .acp_event_store
            .record(
                "s-1",
                1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        state.acp_event_store.test_fail_floor_reads();
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: None,
            view: None,
            history_identity: None,
            handoffs: None,
        };
        let resp = acp_replay(
            State(Arc::clone(&state)),
            Path("s-1".to_string()),
            axum::extract::Query(q),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
