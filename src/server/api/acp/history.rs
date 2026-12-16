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
    let events = state.acp_event_store.replay_before(&id, q.before_seq);
    let primer = crate::acp::context_primer::build_context_primer(
        &events,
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
    events: impl IntoIterator<Item = &'a (u64, crate::acp::state::Event)>,
    lookup: impl FnOnce(u64) -> Option<(u64, crate::acp::state::Event)>,
) -> Option<(u64, crate::acp::state::Event)> {
    use crate::acp::state::Event;
    let mut events = events.into_iter().peekable();
    let first = events.peek()?.0;
    for (_, event) in events {
        match event {
            Event::AgentMessageChunk {
                message_id: Some(_),
                ..
            } => return lookup(first),
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. } => return None,
            _ => {}
        }
    }
    None
}

/// The latest event below `before` that says which agent message a page
/// continues: a chunk with a message id, or a user turn, which resets it.
/// Walks retained history backward in batches until one is found.
fn prior_message_marker(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    before: u64,
    batch: usize,
) -> Option<(u64, crate::acp::state::Event)> {
    let mut cursor = before;
    loop {
        let page = store.replay_page_before(session_id, cursor, Some(batch));
        let marker = page.events.iter().rev().find(|(_, event)| {
            matches!(
                event,
                crate::acp::state::Event::AgentMessageChunk {
                    message_id: Some(_),
                    ..
                } | crate::acp::state::Event::UserPromptSent { .. }
                    | crate::acp::state::Event::UserDiffCommentsPrompt { .. }
            )
        });
        if let Some((seq, event)) = marker {
            return Some((*seq, event.clone()));
        }
        match page.last_scanned_seq {
            Some(next) if page.has_more && next < cursor => cursor = next,
            _ => return None,
        }
    }
}

/// The chunks of `first`'s kind right below `before`, oldest first: the open
/// message or thought a page starting with `first` continues.
fn chunk_run_before(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    before: u64,
    first: &crate::acp::state::Event,
    batch: usize,
) -> Vec<(u64, crate::acp::state::Event)> {
    use crate::acp::state::Event;
    let kind = |event: &Event| match event {
        Event::AgentMessageChunk { .. } => Some(true),
        Event::AgentThoughtChunk { .. } => Some(false),
        _ => None,
    };
    let mut run = Vec::new();
    if kind(first).is_none() {
        return run;
    }
    let mut cursor = before;
    loop {
        let page = store.replay_page_before(session_id, cursor, Some(batch));
        for (seq, event) in page.events.into_iter().rev() {
            if kind(&event) != kind(first) {
                run.reverse();
                return run;
            }
            run.push((seq, event));
        }
        match page.last_scanned_seq {
            Some(next) if page.has_more && next < cursor => cursor = next,
            _ => {
                run.reverse();
                return run;
            }
        }
    }
}

fn page_model(
    store: &crate::acp::event_store::EventStore,
    session_id: &str,
    events: &[(u64, crate::acp::state::Event)],
) -> crate::acp::transcript::TranscriptModel {
    use crate::acp::transcript::TranscriptModel;
    let Some((lowest, first)) = events.first() else {
        return TranscriptModel::new();
    };
    if let Some(grouping) = store.transcript_grouping_before(session_id, *lowest) {
        return TranscriptModel::from_grouping(grouping, lowest - 1);
    }
    let mut model = TranscriptModel::new();
    let run = chunk_run_before(store, session_id, *lowest, first, ROWS_PRIOR_BATCH);
    if let Some((seq, prior)) = prior_message_marker_for_page(run.iter().chain(events), |lowest| {
        prior_message_marker(store, session_id, lowest, ROWS_PRIOR_BATCH)
    }) {
        model.observe_prior(seq, &prior);
    }
    model.observe_run(&run);
    model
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
            Ok(Some((snapshot, identity))) => (snapshot, Some(identity)),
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
                    .try_replay_page_before(&id, before, Some(limit))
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
    let ReplaySnapshot { page, floor } = snapshot;
    let (highest_seq, lowest_seq, next_cursor, has_more) = (
        page.highest_seq,
        page.lowest_seq,
        page.last_scanned_seq,
        page.has_more,
    );
    let (frames, rows) = if q.view.as_deref() == Some("rows") {
        let mut model = page_model(&state.acp_event_store, &id, &page.events);
        for (seq, event) in &page.events {
            model.apply_event(*seq, event);
        }
        (Vec::new(), Some(model.rows().to_vec()))
    } else {
        let frames = page
            .events
            .into_iter()
            .map(|(seq, event)| crate::server::AcpBroadcastFrame {
                session_id: id.clone(),
                seq,
                event: Arc::new(event),
                worker_generation: None,
                sidebar_status: None,
            })
            .collect();
        (frames, None)
    };
    let lost = !backward && crate::acp::event_store::cursor_evicted(q.since, floor);
    Json(ReplayResponse {
        frames,
        lost,
        highest_seq,
        lowest_seq,
        next_cursor,
        has_more,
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

/// Native sessions `agent` can import, newest first, minus the ones AoE owns. Claude reads its
/// disk store; any other built-in agent answers ACP `session/list`.
pub(crate) async fn importable_sessions(
    state: &AppState,
    agent: &str,
    profile: &str,
) -> Result<crate::session::import::ImportableList, crate::acp::acp_client::ListSessionsError> {
    use crate::acp::acp_client::ListSessionsError;
    use crate::session::import::{retain_importable, worktree_dir_markers, Owned};
    if !crate::server::api::agent_policy().await.allows(agent) {
        return Err(ListSessionsError::NotAllowed);
    }
    let join_failed = |e: tokio::task::JoinError| ListSessionsError::Failed(e.to_string());
    let markers = tokio::task::spawn_blocking(worktree_dir_markers)
        .await
        .map_err(join_failed)?;
    let owned = {
        let instances = state.instances.read().await;
        Owned::new(&instances, markers)
    };
    if !matches!(agent, "claude" | "claude-code") {
        let listed =
            crate::acp::session_listing::list_agent_sessions(agent, profile, &owned).await?;
        return Ok(retain_importable(listed.sessions, &owned, listed.truncated));
    }
    if !crate::session::claude_import::disk_import_allowed(
        &crate::acp::AgentRegistry::with_defaults(),
        agent,
    ) {
        return Err(ListSessionsError::Unsupported);
    }
    let scanned = tokio::task::spawn_blocking(crate::session::claude_import::scan_sessions)
        .await
        .map_err(join_failed)?;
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
        E::Timeout(_) | E::Failed(_) => (StatusCode::BAD_GATEWAY, "list_failed"),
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
    let _namespace = state.profile_namespace.read().await;
    let profile = q.profile.filter(|p| !p.is_empty());
    if let Some(resp) = profile
        .as_deref()
        .and_then(crate::server::api::unknown_profile_response)
    {
        return resp;
    }
    let profile = profile.unwrap_or_else(|| state.served_profile().clone());
    match importable_sessions(&state, &q.agent, &profile).await {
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
    fn conversation_id_prefers_the_acp_assignment_over_a_stale_or_absent_legacy_id() {
        assert_eq!(
            current_conversation_id(Some("acp"), Some("old")),
            Some("acp")
        );
        assert_eq!(current_conversation_id(Some("acp"), None), Some("acp"));
        assert_eq!(
            current_conversation_id(None, Some("legacy")),
            Some("legacy")
        );
        assert_eq!(
            current_conversation_id(Some(""), Some("legacy")),
            Some("legacy")
        );
        assert_eq!(current_conversation_id(None, None), None);
    }

    #[test]
    fn task_output_tail_flags_a_line_cut_below_the_byte_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.output");
        let body: String = (0..TASK_OUTPUT_TAIL_LINES + 1000)
            .map(|i| format!("l{i}\n"))
            .collect();
        std::fs::write(&path, body).unwrap();

        let (lines, truncated, _) = read_task_tail(std::fs::File::open(&path).unwrap()).unwrap();
        assert!(truncated, "the line cap cut the output");
        assert_eq!(lines.len(), TASK_OUTPUT_TAIL_LINES);
        assert_eq!(lines.first().map(String::as_str), Some("l1000"));
    }

    #[test]
    fn task_output_tail_is_bounded_by_the_small_byte_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.output");
        let line = "x".repeat(99) + "\n";
        let count = (TASK_OUTPUT_MAX_READ_BYTES as usize / line.len()) * 2;
        std::fs::write(&path, line.repeat(count)).unwrap();

        let (lines, truncated, _) = read_task_tail(std::fs::File::open(&path).unwrap()).unwrap();
        assert!(truncated, "the file exceeds the task output window");
        assert!(lines.len() * line.len() <= TASK_OUTPUT_MAX_READ_BYTES as usize);
    }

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
    async fn importable_sessions_maps_list_errors() {
        use crate::acp::acp_client::ListSessionsError as E;
        for (err, status, code) in [
            (E::UnknownAgent, StatusCode::BAD_REQUEST, "unknown_agent"),
            (
                E::NotInstalled,
                StatusCode::BAD_REQUEST,
                "agent_not_installed",
            ),
            (E::NotAllowed, StatusCode::FORBIDDEN, "agent_not_allowed"),
            (
                E::Unsupported,
                StatusCode::UNPROCESSABLE_ENTITY,
                "list_unsupported",
            ),
            (
                E::Timeout("initialize"),
                StatusCode::BAD_GATEWAY,
                "list_failed",
            ),
        ] {
            let resp = list_error_response(err);
            assert_eq!(resp.status(), status);
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], code);
        }

        // The handler reads the agent policy from the user config.
        let home = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::isolate_home(home.path());
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let q = ImportableSessionsQuery {
            agent: "not-an-agent".into(),
            profile: None,
        };
        let resp = list_importable_sessions(State(state), axum::extract::Query(q))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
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
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let _env = crate::session::test_support::isolate_home(tmp.path()).and_set("PATH", path);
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
                    .record(&id, i as u64 + 1, ev)
                    .expect("record");
            }
            let q = ReplayQuery {
                since,
                limit: None,
                before: None,
                view: Some("rows".into()),
                history_identity: None,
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

    use crate::acp::approvals::Nonce;
    use crate::acp::elicitations::{Elicitation, ElicitationKind};
    use crate::acp::state::test_support::{prompt, stopped};
    use crate::acp::state::{ToolCall, WorkflowProgress};
    use crate::acp::transcript::{TranscriptModel, TranscriptRow, TranscriptRowKind};
    use crate::time::Timestamp;

    fn tool_started(id: &str) -> Event {
        Event::ToolCallStarted {
            tool_call: ToolCall {
                prompt: None,
                id: id.into(),
                name: "Bash".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: Timestamp::default(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
        }
    }

    fn tool_updated(id: &str) -> Event {
        Event::ToolCallUpdated {
            tool_call_id: id.into(),
            title: None,
            args_preview: None,
            prompt: None,
            started_at: None,
            diffs: None,
        }
    }

    fn form_elicitation(tool_call_id: &str) -> Event {
        Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce("e-1".into()),
                message: "Pick one".into(),
                title: None,
                description: None,
                tool_call_id: Some(tool_call_id.into()),
                kind: ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: Timestamp::default(),
                resolved: None,
            },
        }
    }

    fn agent_message(text: &str, id: Option<&str>) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        }
    }

    fn agent_thought(text: &str, id: Option<&str>) -> Event {
        Event::AgentThoughtChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        }
    }

    fn progress(run_id: &str, completed: u64) -> Event {
        Event::WorkflowRunProgress {
            run_id: run_id.into(),
            progress: WorkflowProgress {
                label: None,
                completed: Some(completed),
                total: None,
            },
        }
    }

    fn numbered(log: Vec<Event>) -> Vec<(u64, Event)> {
        (1..).zip(log).collect()
    }

    fn state_with_log(log: &[(u64, Event)]) -> (Arc<AppState>, String) {
        let inst = crate::session::Instance::new("t", "/tmp");
        let id = inst.id.clone();
        let store = Arc::new(
            crate::acp::event_store::EventStore::temporary_for_test(0).expect("event store"),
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
                .record(&id, *seq, event)
                .expect("record");
        }
        (state, id)
    }

    fn set_stored_groupings(state: &AppState, sql: &str) {
        state
            .acp_event_store
            .hold_writer()
            .execute(sql, [])
            .unwrap();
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

    fn sampled(lo: u64, hi: u64) -> Vec<u64> {
        let span = hi - lo;
        (0..=span)
            .filter(|i| {
                span <= 14
                    || *i < 7
                    || *i + 3 > span
                    || [span / 4, span / 2, span / 2 + 1, 3 * span / 4].contains(i)
            })
            .map(|i| lo + i)
            .collect()
    }

    fn page_requests(len: u64) -> Vec<(Cursor, Option<u64>)> {
        let since = sampled(0, len - 1).into_iter().flat_map(|since| {
            [
                (Cursor::Since(since), Some(1)),
                (Cursor::Since(since), None),
            ]
        });
        let before = sampled(2, len + 1).into_iter().flat_map(|before| {
            [
                (Cursor::Before(before), Some(1)),
                (Cursor::Before(before), Some(3)),
            ]
        });
        since.chain(before).collect()
    }

    fn without_clock(rows: &[TranscriptRow]) -> Vec<TranscriptRow> {
        rows.iter()
            .cloned()
            .map(|mut row| {
                row.at = crate::time::Timestamp::default();
                row
            })
            .collect()
    }

    fn without_grouping(rows: &[TranscriptRow]) -> Vec<TranscriptRow> {
        without_clock(rows)
            .into_iter()
            .map(|mut row| {
                row.group_id.clear();
                row.message_start = false;
                row
            })
            .collect()
    }

    fn empty_output_ids(rows: &[TranscriptRow]) -> Vec<String> {
        rows.iter()
            .filter(|r| r.kind == TranscriptRowKind::EmptyOutput)
            .map(|r| r.id.clone())
            .collect()
    }

    fn without_empty_output(rows: &[TranscriptRow]) -> Vec<TranscriptRow> {
        rows.iter()
            .filter(|r| r.kind != TranscriptRowKind::EmptyOutput)
            .cloned()
            .collect()
    }

    fn page_seqs(state: &AppState, id: &str, cursor: Cursor, limit: Option<u64>) -> Vec<u64> {
        let limit = Some(limit.map_or(DEFAULT_REPLAY_PAGE, |l| l as usize));
        let page = match cursor {
            Cursor::Since(since) => state.acp_event_store.replay_page(id, since, limit),
            Cursor::Before(before) => state.acp_event_store.replay_page_before(id, before, limit),
        };
        page.events.iter().map(|(seq, _)| *seq).collect()
    }

    fn assert_follows_fold(rows: &[TranscriptRow], fold: &TranscriptModel, context: &str) {
        for row in rows {
            let want = fold
                .rows()
                .iter()
                .find(|r| r.id == row.id)
                .unwrap_or_else(|| panic!("{context}: the fold has no row {}", row.id));
            assert_eq!(
                (&row.group_id, row.message_start),
                (&want.group_id, want.message_start),
                "{context}: {}",
                row.id
            );
        }
    }

    #[derive(Clone, Copy)]
    enum Stored {
        Indexed,
        Corrupt,
    }

    /// A rows page starting inside a message or thought gives its rows the
    /// group and start a fold of the whole log gives them, and every other
    /// field the rows a page folded from the log below gives them. A page
    /// with no usable stored state gets those rows whole.
    #[tokio::test]
    async fn acp_replay_view_rows_keeps_the_group_a_page_continues() {
        let (a, b) = (Some("m-a"), Some("m-b"));
        let long_run = std::iter::once(prompt("long"))
            .chain(std::iter::repeat_n(agent_message("x", None), 270))
            .chain([Event::ThinkingStarted])
            .chain(std::iter::repeat_n(agent_message("y", None), 20))
            .chain(std::iter::repeat_n(agent_message("z", a), 3))
            .chain(std::iter::repeat_n(agent_message("w", b), 3))
            .collect();
        let cases: Vec<(&str, Vec<Event>, Stored)> = vec![
            (
                "one message id",
                vec![
                    agent_message("x", a),
                    agent_message("y", a),
                    agent_message("z", a),
                ],
                Stored::Indexed,
            ),
            (
                "id-less message",
                vec![
                    agent_message("x", None),
                    agent_message("y", None),
                    agent_message("z", None),
                ],
                Stored::Indexed,
            ),
            (
                "message id change",
                vec![
                    agent_message("x", a),
                    agent_message("y", b),
                    agent_message("z", b),
                ],
                Stored::Indexed,
            ),
            (
                "invisible event inside a message",
                vec![
                    agent_message("x", None),
                    Event::ThinkingStarted,
                    agent_message("y", None),
                ],
                Stored::Indexed,
            ),
            (
                "blank thought chunk",
                vec![
                    agent_thought("w", Some("t-a")),
                    agent_thought("x", Some("t-a")),
                    agent_thought(" ", Some("t-b")),
                    agent_thought("y", Some("t-b")),
                    agent_thought("z", Some("t-b")),
                ],
                Stored::Indexed,
            ),
            (
                "several turns",
                vec![
                    prompt("one"),
                    agent_message("x", a),
                    agent_message("y", a),
                    agent_thought("p", Some("t-a")),
                    agent_thought("q", Some("t-a")),
                    stopped("end_turn"),
                    prompt("two"),
                    agent_thought(" ", Some("t-b")),
                    agent_thought("r", Some("t-b")),
                    agent_message("s", None),
                    agent_message("t", None),
                    Event::ThinkingStarted,
                    agent_message("u", None),
                    stopped("end_turn"),
                    prompt("three"),
                    agent_message("v", Some("m-c")),
                    agent_message("w", Some("m-d")),
                    agent_message("x", Some("m-d")),
                    stopped("end_turn"),
                ],
                Stored::Indexed,
            ),
            (
                "prompt-only turns between answered ones",
                vec![
                    prompt("one"),
                    stopped("end_turn"),
                    prompt("two"),
                    agent_message("x", a),
                    stopped("end_turn"),
                    prompt("three"),
                    stopped("end_turn"),
                    agent_message("y", b),
                ],
                Stored::Indexed,
            ),
            (
                "run longer than a lookback batch",
                long_run,
                Stored::Indexed,
            ),
            (
                "quota notice after earlier agent text in the turn",
                vec![
                    prompt("go"),
                    agent_message("Working on it.", None),
                    Event::ThinkingStarted,
                    agent_message("", None),
                    agent_message("You've hit your session limit", None),
                    agent_message("tail", None),
                    stopped("end_turn"),
                ],
                Stored::Indexed,
            ),
            (
                "thought id change across an invisible event",
                vec![
                    prompt("go"),
                    agent_thought("a", Some("t-a")),
                    Event::ThinkingStarted,
                    agent_thought("b", Some("t-b")),
                    agent_thought("c", Some("t-b")),
                    stopped("end_turn"),
                ],
                Stored::Indexed,
            ),
            (
                "stored state that does not decode",
                vec![
                    prompt("go"),
                    agent_message("x", a),
                    agent_message("y", a),
                    agent_message("z", a),
                ],
                Stored::Corrupt,
            ),
        ];
        for (label, log, stored) in cases {
            let log = numbered(log);
            let len = log.len() as u64;
            let fold = folded(&log);
            let (state, id) = state_with_log(&log);
            let (today, today_id) = state_with_log(&log);
            set_stored_groupings(&today, "UPDATE acp_events SET transcript_grouping = NULL");
            if matches!(stored, Stored::Corrupt) {
                set_stored_groupings(
                    &state,
                    "UPDATE acp_events SET transcript_grouping = 'not json'
                     WHERE transcript_grouping IS NOT NULL",
                );
            }
            for (cursor, limit) in page_requests(len) {
                let context = format!("{label}: {cursor:?} limit {limit:?}");
                let rows = rows_page(&state, &id, cursor, limit).await;
                let expected = rows_page(&today, &today_id, cursor, limit).await;
                match stored {
                    Stored::Indexed => {
                        assert_follows_fold(&rows, &fold, &context);
                        assert_eq!(
                            without_grouping(&without_empty_output(&rows)),
                            without_grouping(&without_empty_output(&expected)),
                            "{context}"
                        );
                        let seqs = page_seqs(&state, &id, cursor, limit);
                        let fold_empty_outputs: Vec<String> = empty_output_ids(fold.rows())
                            .into_iter()
                            .filter(|id| {
                                id.strip_prefix("empty-")
                                    .and_then(|seq| seq.parse::<u64>().ok())
                                    .is_some_and(|seq| seqs.contains(&seq))
                            })
                            .collect();
                        assert_eq!(empty_output_ids(&rows), fold_empty_outputs, "{context}");
                        for row in rows
                            .iter()
                            .filter(|r| r.kind == TranscriptRowKind::EmptyOutput)
                        {
                            let want =
                                fold.rows()
                                    .iter()
                                    .find(|r| r.id == row.id)
                                    .unwrap_or_else(|| {
                                        panic!("{context}: the fold has no row {}", row.id)
                                    });
                            assert_eq!(
                                without_clock(std::slice::from_ref(row)),
                                without_clock(std::slice::from_ref(want)),
                                "{context}: {}",
                                row.id
                            );
                        }
                    }
                    Stored::Corrupt => {
                        assert_eq!(without_clock(&rows), without_clock(&expected), "{context}")
                    }
                }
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

    async fn assert_progress_replacement_keeps_pages_bounded(
        log: Vec<Event>,
        deleted_seq: u64,
        shallow_since: u64,
        deep_since: u64,
    ) {
        let log = numbered(log);
        let head = log.len() as u64;
        let retained: Vec<_> = log
            .iter()
            .filter(|(seq, _)| *seq != deleted_seq)
            .cloned()
            .collect();
        let fold = folded(&retained);
        let (state, id) = state_with_log(&log);
        let (today, today_id) = state_with_log(&log);
        set_stored_groupings(&today, "UPDATE acp_events SET transcript_grouping = NULL");
        assert!(
            state
                .acp_event_store
                .replay_page(&id, 0, None)
                .events
                .iter()
                .all(|(seq, _)| *seq != deleted_seq),
            "the later progress row deletes seq {deleted_seq}"
        );
        for (cursor, limit) in page_requests(head) {
            let context = format!("{cursor:?} limit {limit:?}");
            let rows = rows_page(&state, &id, cursor, limit).await;
            let expected = rows_page(&today, &today_id, cursor, limit).await;
            assert_follows_fold(&rows, &fold, &context);
            assert_eq!(
                without_grouping(&rows),
                without_grouping(&expected),
                "{context}"
            );
        }
        let (_, shallow) =
            rows_page_and_rows_read(&state, &id, Cursor::Since(shallow_since), Some(1)).await;
        let (_, deep) =
            rows_page_and_rows_read(&state, &id, Cursor::Since(deep_since), Some(1)).await;
        assert_eq!(
            deep, shallow,
            "a page at the end of the run reads as many rows as one near its start"
        );
    }

    #[tokio::test]
    async fn a_progress_row_replaced_between_two_chunks_leaves_pages_after_the_next_prompt_bounded()
    {
        let log = std::iter::once(prompt("one"))
            .chain([agent_message("a", None), progress("run", 1)])
            .chain(std::iter::repeat_n(agent_message("b", None), 5))
            .chain([progress("run", 2), prompt("two")])
            .chain(std::iter::repeat_n(agent_message("c", None), 300))
            .collect();
        assert_progress_replacement_keeps_pages_bounded(log, 3, 15, 308).await;
    }

    #[tokio::test]
    async fn a_progress_row_replaced_between_a_chunk_and_another_event_leaves_every_page_bounded() {
        let log = [
            prompt("one"),
            agent_message("a", None),
            progress("run", 1),
            Event::ThinkingStarted,
        ]
        .into_iter()
        .chain(std::iter::repeat_n(agent_message("b", None), 300))
        .chain([progress("run", 2)])
        .collect();
        assert_progress_replacement_keeps_pages_bounded(log, 3, 10, 303).await;
    }

    #[tokio::test]
    async fn a_page_starting_at_stopped_shows_the_empty_output_row_when_a_full_fold_does() {
        let caps = |steering| Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering,
        };
        let cases: Vec<(&str, Vec<Event>, bool, bool)> = vec![
            (
                "stopped then an id-bearing chunk",
                vec![
                    prompt("go"),
                    stopped("end_turn"),
                    agent_message("done", Some("m-1")),
                ],
                true,
                true,
            ),
            (
                "stopped then an id-less chunk",
                vec![
                    prompt("go"),
                    stopped("end_turn"),
                    agent_message("done", None),
                ],
                true,
                true,
            ),
            (
                "stopped with nothing after",
                vec![prompt("go"), stopped("end_turn")],
                true,
                true,
            ),
            (
                "stopped after a message",
                vec![
                    prompt("go"),
                    agent_message("done", Some("m-1")),
                    stopped("end_turn"),
                ],
                false,
                false,
            ),
            (
                "stopped after a steered prompt that kept the output",
                vec![
                    prompt("go"),
                    caps(true),
                    prompt("again"),
                    agent_message("done", Some("m-1")),
                    prompt("steer"),
                    stopped("end_turn"),
                ],
                false,
                false,
            ),
            (
                "stopped after a prompt that reset the output",
                vec![
                    prompt("go"),
                    caps(false),
                    prompt("again"),
                    agent_message("done", Some("m-1")),
                    prompt("again"),
                    stopped("end_turn"),
                ],
                true,
                true,
            ),
            (
                "tool updated after a start from before the prompt",
                vec![
                    tool_started("t-1"),
                    prompt("go"),
                    tool_updated("t-1"),
                    stopped("end_turn"),
                ],
                true,
                false,
            ),
            (
                "tool started after its form elicitation",
                vec![
                    prompt("go"),
                    form_elicitation("t-1"),
                    tool_started("t-1"),
                    stopped("end_turn"),
                ],
                true,
                false,
            ),
        ];
        for (label, events, fold_shows_row, page_shows_row) in cases {
            let log = numbered(events);
            let fold = folded(&log);
            let stopped_seq = log
                .iter()
                .find(|(_, e)| matches!(e, Event::Stopped { .. }))
                .map(|(seq, _)| *seq)
                .expect("a stopped event");
            let row_ids = |shown: bool| {
                if shown {
                    vec![format!("empty-{stopped_seq}")]
                } else {
                    Vec::new()
                }
            };
            let fold_ids = row_ids(fold_shows_row);
            let want = row_ids(page_shows_row);
            assert_eq!(
                empty_output_ids(fold.rows()),
                fold_ids,
                "{label}: the fold of the whole log"
            );
            let (state, id) = state_with_log(&log);
            let requests = [Some(1), Some(2), None]
                .into_iter()
                .map(|limit| (Cursor::Since(stopped_seq - 1), limit))
                .chain([(Cursor::Before(stopped_seq + 1), Some(1))]);
            for (cursor, limit) in requests {
                let context = format!("{label}: {cursor:?} limit {limit:?}");
                let rows = rows_page(&state, &id, cursor, limit).await;
                assert!(
                    page_seqs(&state, &id, cursor, limit).contains(&stopped_seq),
                    "{context}"
                );
                assert_eq!(empty_output_ids(&rows), want, "{context}");
                assert!(
                    empty_output_ids(&rows)
                        .iter()
                        .all(|id| fold_ids.contains(id)),
                    "{context}: the page has an empty-output row the fold lacks"
                );
                assert_follows_fold(&rows, &fold, &context);
            }
        }
    }

    #[test]
    fn rows_page_reads_prior_history_only_before_an_identified_chunk() {
        let identified = Event::AgentMessageChunk {
            text: "identified".into(),
            message_id: Some("m-b".into()),
        };
        let idless = Event::AgentMessageChunk {
            text: "id-less".into(),
            message_id: None,
        };
        let prompt = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "go".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let diff_prompt = Event::UserDiffCommentsPrompt {
            intro: String::new(),
            outro: String::new(),
            is_multi_repo: false,
            comments: Vec::new(),
            assembled_markdown: "review".into(),
        };
        for (label, events, reads) in [
            ("empty", vec![], 0),
            ("id-less", vec![idless.clone()], 0),
            ("invisible", vec![Event::ThinkingStarted], 0),
            ("new turn", vec![prompt.clone(), identified.clone()], 0),
            ("diff turn", vec![diff_prompt, identified.clone()], 0),
            (
                "id-less then identified",
                vec![idless.clone(), identified.clone()],
                1,
            ),
            (
                "invisible then identified",
                vec![Event::ThinkingStarted, identified.clone()],
                1,
            ),
            ("identified before reset", vec![identified, prompt], 1),
        ] {
            let page: Vec<_> = events
                .into_iter()
                .enumerate()
                .map(|(i, e)| (i as u64 + 20, e))
                .collect();
            let mut calls = 0;
            let prior = prior_message_marker_for_page(&page, |before| {
                calls += 1;
                assert_eq!(before, 20, "{label}");
                Some((
                    19,
                    Event::AgentMessageChunk {
                        text: "earlier".into(),
                        message_id: Some("m-a".into()),
                    },
                ))
            });
            assert_eq!(calls, reads, "{label}");
            assert_eq!(prior.is_some(), reads == 1, "{label}");
        }
    }

    /// The marker search walks back batch by batch past invisible events, and
    /// stops at a user turn.
    #[test]
    fn prior_message_marker_walks_back_through_batches() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::acp::event_store::EventStore::open(&dir.path().join("e.db"), 1000)
            .expect("event store");
        let chunk = Event::AgentMessageChunk {
            text: "A".into(),
            message_id: Some("m-a".into()),
        };
        let prompt = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "go".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        for (session, head) in [("s-chunk", &chunk), ("s-prompt", &prompt)] {
            let events =
                std::iter::once(head).chain(std::iter::repeat_n(&Event::ThinkingStarted, 70));
            for (i, event) in events.enumerate() {
                store.record(session, i as u64 + 1, event).expect("record");
            }
        }
        assert!(matches!(
            prior_message_marker(&store, "s-chunk", 72, 8),
            Some((1, Event::AgentMessageChunk { message_id: Some(id), .. })) if id == "m-a"
        ));
        assert!(matches!(
            prior_message_marker(&store, "s-prompt", 72, 8),
            Some((1, Event::UserPromptSent { .. }))
        ));
        assert!(prior_message_marker(&store, "s-none", 72, 8).is_none());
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
                .record(&id, i as u64 + 1, ev)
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
                .record("s-1", seq, &Event::ThinkingStarted)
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
            .record("s-1", 1, &Event::ThinkingStarted)
            .unwrap();
        state.acp_event_store.test_set_unavailable(true);
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: None,
            view: None,
            history_identity: None,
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
    async fn acp_replay_before_fails_when_the_event_table_cannot_be_read() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state
            .acp_event_store
            .record("s-1", 1, &Event::ThinkingStarted)
            .unwrap();
        state.acp_event_store.test_set_unavailable(true);
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: Some(u64::MAX),
            view: None,
            history_identity: None,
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
    async fn acp_replay_fails_when_the_replay_floor_cannot_be_read() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        state
            .acp_event_store
            .record("s-1", 1, &Event::ThinkingStarted)
            .unwrap();
        state.acp_event_store.test_fail_floor_reads();
        let q = ReplayQuery {
            since: 0,
            limit: None,
            before: None,
            view: None,
            history_identity: None,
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
