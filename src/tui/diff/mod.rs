//! Diff view - view changes against a base branch

mod input;
mod render;
mod split;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use crate::git::diff::{
    check_merge_base_status, compute_changed_files, compute_file_contents, compute_file_diff,
    get_default_base_ref, list_branches, DiffFile, FileContents, FileDiff, FileStatus,
};
use crate::session::config::{update_app_state, update_config};
use crate::session::{resolve_config_or_warn, update_profile_config, Config};
use crate::tui::dialogs::InfoDialog;
use crate::tui::worker::spawn_once;

pub use input::DiffAction;

// Background reads are waited on this long, so a fast one draws only once.
const LOAD_WAIT: Duration = Duration::from_millis(25);

/// State for branch selection dialog
#[derive(Debug, Clone, Default)]
pub struct BranchSelectState {
    pub branches: Vec<String>,
    pub selected: usize,
}

/// The branch picker's click targets from the last frame.
#[derive(Default)]
pub(crate) struct BranchPickerMouse {
    pub(crate) dialog: ratatui::layout::Rect,
    /// `(branch index, rect)` per drawn branch row.
    pub(crate) rows: Vec<(usize, ratatui::layout::Rect)>,
    /// The `[N more above]` / `[N more below]` rows, zero-sized when absent.
    pub(crate) more_above: ratatui::layout::Rect,
    pub(crate) more_below: ratatui::layout::Rect,
    /// Visual only: the list's scroll follows the selection, so moving it
    /// on hover would slide rows out from under the pointer.
    pub(crate) hover: crate::tui::components::hover::HoverState,
}

impl BranchPickerMouse {
    pub(crate) fn rects(&self) -> Vec<ratatui::layout::Rect> {
        let mut rects = crate::tui::dialogs::target_rects(&self.rows);
        rects.extend([self.more_above, self.more_below]);
        rects
    }
}

pub(crate) struct ScanResult {
    pub(crate) base: String,
    pub(crate) warning: Option<String>,
    pub(crate) files: Vec<DiffFile>,
    selected: usize,
}

/// One file's diff and, for Markdown, its bodies, read together off the UI thread.
pub(crate) struct LoadedFile {
    pub(crate) diff: FileDiff,
    pub(crate) contents: Option<Result<FileContents, String>>,
}

pub(crate) struct FileLoad {
    pub(crate) path: PathBuf,
    /// A newer scan superseded this read, so its result is dropped.
    pub(crate) stale: bool,
    pub(crate) result: mpsc::Receiver<Result<LoadedFile, String>>,
}

fn scan_changes(
    repo_path: &Path,
    base: Option<String>,
    check_base: bool,
    selected_path: Option<PathBuf>,
    selected: usize,
) -> Result<ScanResult, String> {
    let base = base
        .or_else(|| get_default_base_ref(repo_path).ok())
        .unwrap_or_else(|| "main".to_string());
    let warning = check_base
        .then(|| check_merge_base_status(repo_path, &base))
        .flatten();
    let files = compute_changed_files(repo_path, &base).map_err(|error| {
        tracing::warn!(target: "tui.diff", %error, base, "could not list changes");
        format!("Could not compare with {base}. Press r to try again, or b to pick another base.")
    })?;
    let selected = reselect(&files, selected_path.as_deref(), selected);
    Ok(ScanResult {
        base,
        warning,
        files,
        selected,
    })
}

fn load_file(repo_path: &Path, file: &DiffFile, base: &str, context_lines: usize) -> LoadedFile {
    let diff = diff_or_placeholder(repo_path, file, base, context_lines);
    // An oversized or failed diff must not be re-read as Markdown.
    let contents =
        (diff.placeholder.is_none() && DiffView::is_markdown_path(&file.path)).then(|| {
            compute_file_contents(repo_path, &file.path, base).map_err(|error| error.to_string())
        });
    LoadedFile { diff, contents }
}

fn reselect(files: &[DiffFile], path: Option<&Path>, index: usize) -> usize {
    path.and_then(|path| files.iter().position(|file| file.path == path))
        .unwrap_or_else(|| index.min(files.len().saturating_sub(1)))
}

fn diff_or_placeholder(
    repo_path: &Path,
    file: &DiffFile,
    base: &str,
    context_lines: usize,
) -> FileDiff {
    let started = std::time::Instant::now();
    let result = compute_file_diff(repo_path, &file.path, base, context_lines);
    tracing::debug!(
        target: "tui.diff",
        elapsed_ms = started.elapsed().as_millis() as u64,
        "computed file diff"
    );
    result.unwrap_or_else(|e| FileDiff {
        file: file.clone(),
        hunks: Vec::new(),
        is_binary: false,
        placeholder: Some(format!("Failed to compute diff: {}", e)),
    })
}

pub struct DiffView {
    pub(crate) repo_path: PathBuf,

    /// Session id this diff view belongs to. Without one, the
    /// per-session base-branch override is not persisted.
    pub(crate) session_id: Option<String>,

    /// Profile the session belongs to, used to look up `Storage` when
    /// persisting the base-branch override.
    pub(crate) profile: String,

    pub(crate) base_branch: String,

    pub(crate) files: Vec<DiffFile>,

    pub(crate) selected_file: usize,

    pub(crate) diff_cache: HashMap<PathBuf, FileDiff>,

    /// Cached old/new file bodies used by rendered Markdown mode.
    pub(crate) file_contents_cache: HashMap<PathBuf, FileContents>,

    /// Show Markdown files as rendered prose instead of their raw diff.
    pub(crate) markdown_rendered: bool,

    pub(crate) scroll_offset: u16,

    /// Number of visible lines (set during render)
    pub(crate) visible_lines: u16,

    pub(crate) total_lines: u16,

    pub(crate) branch_select: Option<BranchSelectState>,

    pub(crate) branch_mouse: BranchPickerMouse,

    pub(crate) error_message: Option<String>,

    pub(crate) success_message: Option<String>,
    pending_path_copy: Option<(u64, String)>,

    pub(crate) context_lines: usize,

    /// Render the selected file's diff side-by-side instead of unified.
    pub(crate) split_view: bool,

    pub(crate) show_help: bool,

    /// Width of the file list panel (resizable with h/l)
    pub(crate) file_list_width: u16,

    /// Warning dialog shown when merge-base can't be computed
    pub(crate) warning_dialog: Option<InfoDialog>,

    /// Staged for HomeView to submit through the runtime after keyboard or mouse input.
    pub(crate) pending_override: Option<(String, Option<String>)>,
    pub(crate) saved_base_branch: String,
    pub(crate) base_save_epoch: Option<String>,
    pub(crate) base_save_branch: Option<String>,
    pub(crate) base_save: Option<
        tokio::sync::oneshot::Receiver<
            Result<crate::daemon::RuntimeCursor, crate::tui::session_feed::CommandFailure>,
        >,
    >,
    pub(crate) base_unsaved: bool,

    /// Inner rect of the file-list panel, captured during `render`.
    /// Lets a click on a file row select it and a hover highlight it
    /// the same way `j`/`k` would.
    pub(crate) file_list_inner: ratatui::layout::Rect,

    /// First file index currently rendered in the file-list panel.
    /// Keeps keyboard selection and mouse clicks aligned when the file list is
    /// taller than the visible panel.
    pub(crate) file_list_scroll_offset: usize,

    pub(crate) scan: Option<mpsc::Receiver<Result<ScanResult, String>>>,
    pub(crate) rescan: bool,
    pub(crate) scan_failed: bool,
    /// The one per-file read in flight.
    pub(crate) loading: Option<FileLoad>,
}

impl DiffView {
    /// Create a diff view bound to a session. `base_override` (the
    /// session's persisted `base_branch_override`) wins over the
    /// worktree's recorded base branch (`worktree_base`), which wins
    /// over the profile default and auto-detection. A later
    /// `select_branch` stages the new ref for the owner to persist.
    pub fn new_for_session(
        repo_path: PathBuf,
        session_id: Option<String>,
        profile: String,
        base_override: Option<String>,
        worktree_base: Option<String>,
    ) -> Self {
        // Use the profile-merged config so a per-profile Diff override (e.g.
        // split_view) is honored on open. The session-agnostic path (empty
        // profile) falls back to the global config.
        let config = if profile.is_empty() {
            Config::load_or_warn()
        } else {
            resolve_config_or_warn(&profile)
        };

        let base_branch = base_override
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| {
                worktree_base
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| config.diff.default_branch.clone())
            .unwrap_or_default();

        let context_lines = config.diff.context_lines;
        let split_view = config.diff.split_view;

        let mut view = Self {
            repo_path,
            session_id,
            profile,
            base_branch: base_branch.clone(),
            files: Vec::new(),
            selected_file: 0,
            diff_cache: HashMap::new(),
            file_contents_cache: HashMap::new(),
            markdown_rendered: true,
            scroll_offset: 0,
            visible_lines: 20,
            total_lines: 0,
            branch_select: None,
            branch_mouse: BranchPickerMouse::default(),
            error_message: None,
            success_message: None,
            pending_path_copy: None,
            context_lines,
            split_view,
            show_help: false,
            file_list_width: config.app_state.diff_file_list_width.unwrap_or(35),
            warning_dialog: None,
            pending_override: None,
            saved_base_branch: base_branch,
            base_save_epoch: None,
            base_save_branch: None,
            base_save: None,
            base_unsaved: false,
            file_list_inner: ratatui::layout::Rect::default(),
            file_list_scroll_offset: 0,
            scan: None,
            rescan: false,
            scan_failed: false,
            loading: None,
        };

        view.start_scan(true);
        view.wait_for_initial_selection();
        view
    }

    pub fn refresh_files(&mut self) {
        self.scroll_offset = 0;
        self.supersede_load();
        if self.scan.is_some() {
            self.rescan = true;
        } else {
            self.start_scan(self.scan_failed);
        }
    }

    fn start_scan(&mut self, check_base: bool) {
        let repo_path = self.repo_path.clone();
        let base = (!self.base_branch.is_empty()).then(|| self.base_branch.clone());
        let selected_path = self.selected_file().map(|file| file.path.clone());
        let selected = self.selected_file;
        self.error_message = None;
        self.scan_failed = false;
        self.scan = Some(spawn_once("aoe-diff-scan", move || {
            scan_changes(&repo_path, base, check_base, selected_path, selected)
        }));
    }

    fn wait_for_initial_selection(&mut self) {
        let started = std::time::Instant::now();
        if self.land_scan(LOAD_WAIT) && self.list_ready() {
            self.load_selected_with_wait(LOAD_WAIT.saturating_sub(started.elapsed()));
        }
    }

    /// Applies a finished scan, waiting at most `wait`. True means redraw.
    pub(crate) fn land_scan(&mut self, wait: Duration) -> bool {
        let Some(scan) = &self.scan else {
            return false;
        };
        let result = match scan.recv_timeout(wait) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => return false,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("Listing the changes stopped early. Press r to try again.".to_string())
            }
        };
        self.scan = None;
        match result {
            Ok(result) => self.apply_scan(result),
            Err(error) => {
                self.scan_failed = true;
                self.error_message = Some(error);
            }
        }
        if std::mem::take(&mut self.rescan) {
            self.start_scan(self.scan_failed);
        }
        true
    }

    fn apply_scan(&mut self, scan: ScanResult) {
        if self.base_branch.is_empty() {
            self.base_branch = scan.base.clone();
            self.saved_base_branch = scan.base;
        }
        let selected = self.selected_file().map_or(scan.selected, |file| {
            reselect(&scan.files, Some(&file.path), self.selected_file)
        });
        if self.selected_file().map(|file| &file.path)
            != scan.files.get(selected).map(|file| &file.path)
        {
            self.scroll_offset = 0;
        }
        self.files = scan.files;
        self.selected_file = selected;
        self.file_list_scroll_offset = self
            .file_list_scroll_offset
            .min(self.files.len().saturating_sub(1));
        self.supersede_load();
        self.diff_cache.clear();
        self.file_contents_cache.clear();
        if self.warning_dialog.is_none() {
            self.warning_dialog = scan.warning.map(|msg| InfoDialog::new("Warning", &msg));
        }
    }

    pub(crate) fn list_ready(&self) -> bool {
        self.scan.is_none() && !self.scan_failed
    }

    pub fn selected_file(&self) -> Option<&DiffFile> {
        self.files.get(self.selected_file)
    }

    /// Repo-relative path of the selected file as a string, if any.
    pub(crate) fn selected_path_string(&self) -> Option<String> {
        self.selected_file()
            .map(|f| f.path.to_string_lossy().to_string())
    }

    /// Copy the selected file's repo-relative path to the system clipboard and
    /// surface a confirmation in the footer.
    pub(crate) fn copy_selected_path(&mut self) {
        if let Some(path) = self.selected_path_string() {
            let (message, ticket) = crate::tui::clipboard::copy_to_clipboard_with_ticket(&path);
            self.success_message = Some(format!("{path}: {message}"));
            self.pending_path_copy = ticket.map(|ticket| (ticket, path));
        }
    }

    pub(in crate::tui) fn finish_path_copy(&mut self, ticket: u64, message: &str) -> bool {
        let Some((_, path)) = self
            .pending_path_copy
            .take_if(|pending| pending.0 == ticket)
        else {
            return false;
        };
        self.success_message = Some(format!("{path}: {message}"));
        true
    }

    pub(in crate::tui) fn cancel_superseded_path_copy(&mut self, ticket: u64) -> bool {
        let Some((_, path)) = self.pending_path_copy.take_if(|pending| pending.0 < ticket) else {
            return false;
        };
        self.success_message = Some(format!("{path}: Copy superseded by a newer request"));
        true
    }

    pub(in crate::tui) fn reconcile_superseded_path_copy(&mut self) -> bool {
        let Some((ticket, _)) = self.pending_path_copy else {
            return false;
        };
        if crate::tui::clipboard::is_latest_ticket(ticket) {
            return false;
        }
        let Some((_, path)) = self.pending_path_copy.take() else {
            return false;
        };
        self.success_message = Some(format!("{path}: Copy superseded by a newer request"));
        true
    }

    /// Starts reading the selected file on a worker if it isn't cached. Only
    /// one read runs at a time, so passing over files doesn't pile up threads.
    pub(crate) fn load_selected(&mut self) {
        self.load_selected_with_wait(LOAD_WAIT);
    }

    fn load_selected_with_wait(&mut self, wait: Duration) {
        // Refresh can list files while a read finishes, but all content reads share this slot.
        if self.scan.is_some() || self.loading.is_some() {
            return;
        }
        let Some(file) = self.selected_file() else {
            return;
        };
        if self.diff_cache.contains_key(&file.path) {
            return;
        }
        let file = file.clone();
        let path = file.path.clone();
        let repo_path = self.repo_path.clone();
        let base = self.base_branch.clone();
        let context_lines = self.context_lines;
        let result = spawn_once("aoe-diff-file", move || {
            Ok(load_file(&repo_path, &file, &base, context_lines))
        });
        self.loading = Some(FileLoad {
            path,
            stale: false,
            result,
        });
        self.land_file(wait);
    }

    /// Applies a finished read, waiting at most `wait`. True means redraw.
    pub(crate) fn land_file(&mut self, wait: Duration) -> bool {
        let Some(load) = self.loading.take() else {
            return false;
        };
        let loaded = match load.result.recv_timeout(wait) {
            Ok(loaded) => loaded.ok(),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.loading = Some(load);
                return false;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        };
        // A read for a file the user has left is dropped; the redraw starts the next.
        let Some(file) = self
            .selected_file()
            .filter(|file| !load.stale && file.path == load.path)
        else {
            return true;
        };
        let loaded = loaded.unwrap_or_else(|| LoadedFile {
            diff: FileDiff {
                file: file.clone(),
                hunks: Vec::new(),
                is_binary: false,
                placeholder: Some("Could not load this diff. Press r to try again.".to_string()),
            },
            contents: None,
        });
        self.store(load.path, loaded);
        true
    }

    fn supersede_load(&mut self) {
        if let Some(load) = &mut self.loading {
            load.stale = true;
        }
    }

    fn store(&mut self, path: PathBuf, loaded: LoadedFile) {
        match loaded.contents {
            Some(Ok(contents)) => {
                self.file_contents_cache.insert(path.clone(), contents);
            }
            Some(Err(e)) => {
                // Not cached, so an error nobody saw is read again on selection.
                if self.selected_file().is_none_or(|file| file.path != path) {
                    return;
                }
                self.error_message = Some(format!("Failed to read file contents: {e}"));
            }
            None => {}
        }
        self.diff_cache.insert(path, loaded.diff);
    }

    pub(crate) fn markdown_available(&self) -> bool {
        let Some(file) = self.selected_file() else {
            return false;
        };
        Self::is_markdown_path(&file.path)
            && self
                .file_contents_cache
                .get(&file.path)
                .is_some_and(|contents| !contents.is_binary)
    }

    pub(crate) fn current_markdown_source(&self) -> Option<&str> {
        if !self.markdown_rendered || !self.markdown_available() {
            return None;
        }
        let file = self.selected_file()?;
        let contents = self.file_contents_cache.get(&file.path)?;
        Some(if contents.status == FileStatus::Deleted {
            contents.old_content.as_str()
        } else {
            contents.new_content.as_str()
        })
    }

    pub(crate) fn toggle_markdown_rendering(&mut self) {
        if self.markdown_available() {
            self.markdown_rendered = !self.markdown_rendered;
            self.scroll_offset = 0;
        }
    }

    fn is_markdown_path(path: &std::path::Path) -> bool {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
            })
    }

    pub fn open_branch_select(&mut self) {
        match list_branches(&self.repo_path) {
            Ok(branches) => {
                let selected = branches
                    .iter()
                    .position(|b| b == &self.base_branch)
                    .unwrap_or(0);
                self.branch_select = Some(BranchSelectState { branches, selected });
            }
            Err(e) => {
                self.error_message = Some(format!("Failed to list branches: {}", e));
            }
        }
    }

    /// Select a branch and refresh. When the view is bound to a
    /// session, the choice is persisted as `base_branch_override` on
    /// the session record so the next launch comes back to the same
    /// comparison. Persistence failures only surface as a soft error
    /// message; the in-memory switch still applies. See #970.
    pub fn select_branch(&mut self, branch: String) {
        self.base_unsaved = self.session_id.is_some();
        self.base_branch = branch;
        self.branch_select = None;
        self.warning_dialog = None;
        self.scroll_offset = 0;
        self.rescan = false;
        self.start_scan(true);
        self.files.clear();
        if let Err(e) = self.stage_base_override() {
            self.error_message = Some(format!("Failed to stage base branch: {e}"));
        }
        self.wait_for_initial_selection();
    }

    /// Stage a base branch for HomeView; this view never writes session storage.
    fn stage_base_override(&mut self) -> anyhow::Result<()> {
        let Some(session_id) = self.session_id.clone() else {
            return Ok(());
        };
        self.pending_override = Some((session_id, Some(self.base_branch.clone())));
        Ok(())
    }

    /// Consume the staged override exactly once for runtime submission.
    pub fn take_pending_override(&mut self) -> Option<(String, Option<String>)> {
        self.pending_override.take()
    }
    pub(crate) fn base_not_saved(&mut self, message: &str) {
        self.base_unsaved = true;
        self.warning_dialog = Some(InfoDialog::sized_to_fit(
            "Diff Base Not Saved",
            &format!("{message}\n\nComparison remains an unsaved draft. Choose the branch again to save after resolving the refusal."),
        ));
    }

    pub(crate) fn poll_base_save(
        &mut self,
        epoch: Option<&str>,
        canonical_base: Option<&str>,
    ) -> bool {
        let Some(receiver) = &mut self.base_save else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return false,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Err(
                crate::tui::session_feed::CommandFailure::Unknown("Save interrupted; outcome unknown. Resolve the row quarantine before submitting again.".into()),
            ),
        };
        self.base_save = None;
        match result {
            Ok(cursor)
                if self.base_save_epoch.as_deref() == Some(cursor.epoch.as_str())
                    && epoch == Some(cursor.epoch.as_str()) =>
            {
                if let Some(branch) = self.base_save_branch.take() {
                    self.saved_base_branch = branch;
                }
                self.base_unsaved = self.base_branch != self.saved_base_branch
                    || canonical_base != Some(self.saved_base_branch.as_str());
            }
            Ok(_) => {
                self.base_not_saved("Runtime epoch changed; save confirmation cannot be used.")
            }
            Err(
                crate::tui::session_feed::CommandFailure::Rejected(message)
                | crate::tui::session_feed::CommandFailure::RejectedWithReason(message)
                | crate::tui::session_feed::CommandFailure::CreateHookFailed(message),
            ) => self.base_not_saved(&message),
            Err(crate::tui::session_feed::CommandFailure::Unknown(message)) => {
                self.base_not_saved(&format!("Outcome unknown: {message}"))
            }
        }
        self.base_save_epoch = None;
        self.base_save_branch = None;
        true
    }

    pub fn next_file(&mut self) {
        if self.selected_file < self.files.len().saturating_sub(1) {
            self.selected_file += 1;
            self.scroll_offset = 0;
        }
    }

    pub fn prev_file(&mut self) {
        if self.selected_file > 0 {
            self.selected_file -= 1;
            self.scroll_offset = 0;
        }
    }

    /// Keep the selected file within the visible file-list rows.
    pub(crate) fn ensure_selected_file_visible_in_list(&mut self, visible_rows: usize) {
        if self.files.is_empty() || visible_rows == 0 {
            self.file_list_scroll_offset = 0;
            return;
        }

        let selected = self.selected_file.min(self.files.len().saturating_sub(1));
        let max_offset = self.files.len().saturating_sub(visible_rows);
        self.file_list_scroll_offset = self.file_list_scroll_offset.min(max_offset);

        if selected < self.file_list_scroll_offset {
            self.file_list_scroll_offset = selected;
        } else if selected >= self.file_list_scroll_offset + visible_rows {
            self.file_list_scroll_offset = selected + 1 - visible_rows;
        }

        self.file_list_scroll_offset = self.file_list_scroll_offset.min(max_offset);
    }

    pub fn scroll_down(&mut self, amount: u16) {
        // While the file loads, `total_lines` still counts the one before it.
        if self
            .selected_file()
            .is_some_and(|file| !self.diff_cache.contains_key(&file.path))
        {
            return;
        }
        let max_scroll = self.total_lines.saturating_sub(self.visible_lines);
        self.scroll_offset = self.scroll_offset.saturating_add(amount).min(max_scroll);
    }

    pub fn scroll_up(&mut self, amount: u16) {
        self.scroll_offset = self.scroll_offset.saturating_sub(amount);
    }

    pub fn page_down(&mut self) {
        self.scroll_down(self.visible_lines.saturating_sub(2));
    }

    pub fn page_up(&mut self) {
        self.scroll_up(self.visible_lines.saturating_sub(2));
    }

    pub fn half_page_down(&mut self) {
        self.scroll_down(self.visible_lines / 2);
    }

    pub fn half_page_up(&mut self) {
        self.scroll_up(self.visible_lines / 2);
    }

    pub fn shrink_file_list(&mut self) {
        self.file_list_width = self.file_list_width.saturating_sub(5).max(5);
        self.save_file_list_width();
    }

    pub fn grow_file_list(&mut self) {
        self.file_list_width = (self.file_list_width + 5).min(80);
        self.save_file_list_width();
    }

    fn save_file_list_width(&self) {
        // The in-memory width already changed. Persist it when the state file is writable.
        _ = update_app_state(|state| {
            state.diff_file_list_width = Some(self.file_list_width);
        });
    }

    /// Persist the current `split_view` choice so it survives restarts and
    /// stays in sync with the settings TUI. A profile-scoped session writes the
    /// choice to that profile's override; a session-agnostic view writes the
    /// global default.
    pub(crate) fn persist_split_view(&self) {
        if self.profile.is_empty() {
            let split_view = self.split_view;
            if let Err(e) = update_config(|config| {
                config.diff.split_view = split_view;
            }) {
                tracing::warn!("failed to persist diff split_view: {e}");
            }
            return;
        }
        let split_view = self.split_view;
        let saved = update_profile_config(&self.profile, |profile_config| {
            // Overrides are sparse JSON (#1692): set diff.split_view in the
            // generic override map rather than a typed DiffConfigOverride.
            let diff = profile_config
                .overrides
                .entry("diff".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(obj) = diff.as_object_mut() {
                obj.insert("split_view".to_string(), serde_json::json!(split_view));
            }
            Ok(())
        });
        if let Err(e) = saved {
            tracing::warn!(
                "failed to persist diff split_view for profile {}: {e}",
                self.profile
            );
        }
    }

    /// Minimal DiffView for unit tests. Centralised so new fields only need
    /// a default value in one place.
    #[cfg(test)]
    pub(crate) fn test_default() -> Self {
        Self {
            repo_path: std::path::PathBuf::from("/tmp/fake"),
            session_id: None,
            profile: String::new(),
            base_branch: "main".to_string(),
            files: Vec::new(),
            selected_file: 0,
            diff_cache: HashMap::new(),
            file_contents_cache: HashMap::new(),
            markdown_rendered: true,
            scroll_offset: 0,
            visible_lines: 20,
            total_lines: 0,
            branch_select: None,
            branch_mouse: BranchPickerMouse::default(),
            error_message: None,
            success_message: None,
            pending_path_copy: None,
            context_lines: 3,
            split_view: false,
            show_help: false,
            file_list_width: 35,
            warning_dialog: None,
            pending_override: None,
            saved_base_branch: "main".to_string(),
            base_save_epoch: None,
            base_save_branch: None,
            base_save: None,
            base_unsaved: false,
            file_list_inner: ratatui::layout::Rect::default(),
            file_list_scroll_offset: 0,
            scan: None,
            rescan: false,
            scan_failed: false,
            loading: None,
        }
    }
}

#[cfg(test)]
fn test_file(path: &str) -> DiffFile {
    DiffFile {
        path: path.into(),
        old_path: None,
        status: FileStatus::Modified,
        additions: 0,
        deletions: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_render::{draw, text};
    use crossterm::event::KeyCode;

    fn pending_scan(view: &mut DiffView) -> mpsc::Sender<Result<ScanResult, String>> {
        let (tx, rx) = mpsc::channel();
        view.scan = Some(rx);
        tx
    }

    fn scanned(base: &str, paths: &[&str]) -> ScanResult {
        ScanResult {
            base: base.to_string(),
            warning: None,
            files: paths.iter().map(|path| test_file(path)).collect(),
            selected: 0,
        }
    }

    fn pending_load(view: &mut DiffView, path: &str) -> mpsc::Sender<Result<LoadedFile, String>> {
        let (tx, result) = mpsc::channel();
        view.loading = Some(FileLoad {
            path: path.into(),
            stale: false,
            result,
        });
        tx
    }

    fn loaded(path: &str, contents: Option<Result<FileContents, String>>) -> LoadedFile {
        let diff = FileDiff {
            file: test_file(path),
            hunks: Vec::new(),
            is_binary: false,
            placeholder: None,
        };
        LoadedFile { diff, contents }
    }

    fn screen(view: &mut DiffView) -> String {
        text(&draw(100, 30, |f, theme| view.render(f, f.area(), theme)))
    }

    fn paths(view: &DiffView) -> Vec<&str> {
        view.files.iter().filter_map(|f| f.path.to_str()).collect()
    }

    #[test]
    fn scan_lands_without_blocking_and_keeps_the_selected_file() {
        let mut view = DiffView::test_default();
        view.base_branch.clear();
        view.saved_base_branch.clear();
        let tx = pending_scan(&mut view);

        let shown = screen(&mut view);
        assert!(shown.contains("Scanning for changes..."), "{shown}");
        assert!(!shown.contains("No changes"), "{shown}");
        view.handle_key(KeyCode::Char('?').into());
        assert!(view.show_help);
        view.handle_key(KeyCode::Esc.into());

        tx.send(Ok(scanned("develop", &["b.txt", "c.txt"])))
            .unwrap();
        assert!(view.land_scan(Duration::ZERO));
        let shown = screen(&mut view);
        assert!(shown.contains("vs develop"), "{shown}");
        assert!(
            shown.contains("b.txt") && shown.contains("c.txt"),
            "{shown}"
        );
        assert_eq!(view.saved_base_branch, "develop");

        let tx = pending_scan(&mut view);
        let shown = screen(&mut view);
        assert!(shown.contains("b.txt"), "{shown}");
        assert!(shown.contains("scanning"), "{shown}");
        assert!(!shown.contains("Scanning for changes..."), "{shown}");
        view.handle_key(KeyCode::Char('j').into());
        assert_eq!(view.selected_path_string().as_deref(), Some("c.txt"));
        view.handle_key(KeyCode::Char('r').into());
        view.scroll_offset = 3;

        let mut landed = scanned("develop", &["a.txt", "b.txt", "c.txt"]);
        landed.warning = Some("unrelated histories".into());
        tx.send(Ok(landed)).unwrap();
        assert!(view.land_scan(Duration::ZERO));
        assert_eq!(view.scroll_offset, 3);
        assert!(view.scan.is_some(), "the refresh asked for meanwhile runs");
        assert!(view.warning_dialog.is_some());
        assert_eq!(paths(&view), ["a.txt", "b.txt", "c.txt"]);
        assert_eq!(view.selected_path_string().as_deref(), Some("c.txt"));
    }

    #[test]
    fn picking_a_base_drops_the_running_scan() {
        let (dir, repo) = crate::git::test_support::init_repo();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("review", &head, false).unwrap();
        for file in ["another.txt", "real.md"] {
            std::fs::write(dir.path().join(file), "new\n").unwrap();
        }
        let mut view = DiffView::test_default();
        view.repo_path = dir.path().to_path_buf();
        view.files = vec![test_file("real.md"), test_file("old.txt")];
        let tx = pending_scan(&mut view);
        tx.send(Ok(scanned("main", &["stale.txt"]))).unwrap();
        let read = pending_load(&mut view, "real.md");

        view.select_branch("review".into());
        assert!(!paths(&view).contains(&"stale.txt"));
        assert!(!paths(&view).contains(&"old.txt"));
        view.land_scan(Duration::from_secs(10));

        assert!(view.scan.is_none(), "the old base's scan is still pending");
        assert_eq!(paths(&view), ["another.txt", "real.md"]);
        assert_eq!(view.selected_path_string().as_deref(), Some("real.md"));
        assert_eq!(view.base_branch, "review");

        let mut old_base = loaded("real.md", None);
        old_base.diff.placeholder = Some("old base".into());
        read.send(Ok(old_base)).unwrap();
        assert!(view.land_file(Duration::ZERO));
        assert!(!view.diff_cache.contains_key(Path::new("real.md")));

        view.load_selected_with_wait(Duration::from_secs(10));
        assert_eq!(view.diff_cache[Path::new("real.md")].placeholder, None);
        assert!(view.file_contents_cache.contains_key(Path::new("real.md")));
    }

    #[test]
    fn refresh_lists_changes_before_the_previous_read_releases_the_slot() {
        let (dir, repo) = crate::git::test_support::init_repo();
        let base = repo.head().unwrap().shorthand().unwrap().to_owned();
        std::fs::write(dir.path().join("notes.md"), "# Fresh\n").unwrap();
        let mut view = DiffView::test_default();
        view.repo_path = dir.path().to_path_buf();
        view.base_branch = base;
        view.files = vec![test_file("notes.md")];
        let path = Path::new("notes.md");
        let old_read = pending_load(&mut view, "notes.md");

        view.refresh_files();
        assert!(view.land_scan(Duration::from_secs(10)));
        assert!(view.list_ready());
        assert_eq!(view.selected_path_string().as_deref(), Some("notes.md"));
        view.load_selected();
        assert!(view.loading.is_some());
        assert!(
            !view.diff_cache.contains_key(path),
            "refresh prefetched into an occupied slot"
        );

        old_read.send(Ok(loaded("notes.md", None))).unwrap();
        assert!(view.land_file(Duration::ZERO));
        assert!(
            !view.diff_cache.contains_key(path),
            "refresh accepted a stale read"
        );
        view.load_selected();
        view.land_file(Duration::from_secs(10));
        assert!(!view.diff_cache[path].hunks.is_empty());
        assert_eq!(view.file_contents_cache[path].new_content, "# Fresh\n");
    }

    #[test]
    fn a_failed_scan_says_so_and_r_scans_again() {
        for (case, failure) in [("failed scan", Some("boom")), ("dead thread", None)] {
            let mut view = DiffView::test_default();
            let tx = pending_scan(&mut view);
            if let Some(failure) = failure {
                tx.send(Err(failure.to_string())).unwrap();
            }
            drop(tx);

            assert!(view.land_scan(Duration::ZERO), "{case}");
            assert!(view.scan.is_none(), "{case}");
            assert!(view.scan_failed, "{case}");
            assert!(view.error_message.is_some(), "{case}");
            let shown = screen(&mut view);
            assert!(
                !shown.to_lowercase().contains("scanning"),
                "{case}: {shown}"
            );
            assert!(shown.contains("Could not list changes"), "{case}: {shown}");

            view.handle_key(KeyCode::Char('r').into());
            assert!(view.scan.is_some(), "{case}");
            assert!(view.error_message.is_none(), "{case}");
        }
    }

    #[test]
    fn a_failed_diff_is_cached_and_never_read_as_markdown() {
        let mut view = DiffView::test_default();
        view.repo_path = std::path::PathBuf::from("/nonexistent/aoe-diff-test");
        view.files.push(test_file("a.md"));

        view.load_selected();
        view.land_file(Duration::from_secs(10));
        assert!(view.diff_cache[Path::new("a.md")].placeholder.is_some());
        assert!(view.file_contents_cache.is_empty());
        assert!(view.error_message.is_none());

        let cached = view.diff_cache.get_mut(Path::new("a.md")).unwrap();
        cached.placeholder = Some("cached".into());
        view.load_selected();
        assert!(view.loading.is_none(), "a cached failure starts no read");
        let kept = view.diff_cache[Path::new("a.md")].placeholder.as_deref();
        assert_eq!(kept, Some("cached"), "a cached failure is not read again");

        view.store("b.md".into(), loaded("b.md", Some(Err("gone".into()))));
        assert!(!view.diff_cache.contains_key(Path::new("b.md")));
    }

    #[test]
    fn a_late_read_is_only_kept_for_the_file_still_waiting_on_it() {
        for (case, moves, rescanned, replies, kept) in [
            ("still selected", 0, false, true, true),
            ("left the file", 2, false, true, false),
            ("refreshed", 0, true, true, false),
            ("worker died", 0, false, false, true),
        ] {
            let mut view = DiffView::test_default();
            view.files = ["a.txt", "b.txt", "c.txt"].map(test_file).to_vec();
            let tx = pending_load(&mut view, "a.txt");
            for _ in 0..moves {
                view.next_file();
                view.load_selected();
            }
            assert_eq!(view.loading.as_ref().unwrap().path, Path::new("a.txt"));
            assert!(screen(&mut view).contains("Loading diff..."), "{case}");
            (view.total_lines, view.scroll_offset) = (500, 30);
            view.handle_key(KeyCode::End.into());
            view.handle_key(KeyCode::PageDown.into());
            assert_eq!(view.scroll_offset, 30, "{case}");
            if rescanned {
                view.refresh_files();
            }
            if replies {
                tx.send(Ok(loaded("a.txt", None))).unwrap();
            }
            drop(tx);

            assert!(view.land_file(Duration::ZERO), "{case}");
            assert!(view.loading.is_none(), "{case}");
            assert_eq!(
                view.diff_cache.contains_key(Path::new("a.txt")),
                kept,
                "{case}"
            );
            if moves > 0 {
                view.load_selected();
                let started = view.loading.as_ref().map(|load| load.path.as_path());
                let current = Path::new("c.txt");
                assert!(started == Some(current) || view.diff_cache.contains_key(current));
            }
        }
    }

    #[test]
    fn scroll_down_saturates_near_u16_max() {
        let mut view = DiffView::test_default();
        view.total_lines = u16::MAX;
        view.visible_lines = 16;
        view.scroll_offset = u16::MAX - 16;
        view.scroll_down(24);
        assert_eq!(view.scroll_offset, u16::MAX - 16);
    }
}
