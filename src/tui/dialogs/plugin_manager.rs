//! Plugin manager: list plugins with their trust and enabled state, toggle
//! them (reconciling a running daemon's workers live), inspect a plugin's full
//! disclosure, and run the external-plugin lifecycle in-TUI (install from
//! GitHub discovery, update, re-approve a stale grant, uninstall), each behind
//! the consent popup the CLI and web modals render. The twin of `aoe plugin`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;
use tokio::sync::oneshot;

use super::{centered_rect, DialogResult};
use crate::acp::client::{HttpClient, HttpError};
use crate::plugin::changelog::{ChangelogEntry, UpdateChangelog};
use crate::plugin::discover::{DiscoveryBadge, DiscoveryResult};
use crate::plugin::install::{
    capability_note, InstallConsent, LiveRestart, LiveToggle, ReapproveConsent, UpdateConsent,
    UpdatePreview,
};
use crate::plugin::update_check::UpdateStatus;
use crate::tui::components::hint_buttons::ListMouse;
use crate::tui::components::text::wrapped_line_count;
use crate::tui::styles::Theme;

/// An open update review popup. Every update shows its changelog; `consent` is
/// `Some` only when it also expands access, adding the disclosures and Decline.
struct Review {
    id: String,
    from_version: String,
    to_version: String,
    fingerprint: String,
    changelog: UpdateChangelog,
    consent: Option<UpdateConsent>,
    notice: String,
}

/// Installed-plugin details, captured from the registry when opened so the
/// popup never re-reads a registry that may reload underneath it.
struct Details {
    view: crate::plugin::PluginView,
    commands: Vec<String>,
    keybinds: Vec<String>,
    runtime: Option<String>,
    settings: Vec<String>,
    dir: Option<String>,
}

/// A lifecycle operation whose log file the popup tails.
struct Progress {
    title: String,
    log_path: PathBuf,
    daemon_job: Option<String>,
    daemon_log: Option<std::sync::Arc<crate::daemon::PluginJobLog>>,
    /// `None` while running; the final outcome line once done.
    done: Option<Result<String, String>>,
}

/// A scrollable body over a pinned footer, and whether the body follows its
/// tail as it grows.
struct PopupContent<'a> {
    body: Vec<Line<'a>>,
    footer: Vec<Line<'a>>,
    follow_tail: bool,
    title: &'a str,
}

/// The floating popup owning the keyboard; at most one at a time.
enum Popup {
    Review(Box<Review>),
    Install(Box<InstallConsent>),
    Reapprove(ReapproveConsent),
    ConfirmUninstall { id: String },
    Details(Box<Details>),
    Progress(Progress),
}

/// The installed list, or GitHub discovery results.
#[derive(PartialEq, Eq)]
enum Mode {
    Browse,
    Discover,
}

/// A network task polled by [`PluginManagerDialog::tick`], spawned so a dead
/// remote cannot freeze the UI.
enum Pending {
    Updates(oneshot::Receiver<Result<CheckedUpdates, String>>),
    Discover(oneshot::Receiver<Result<Vec<DiscoveryResult>, String>>),
    Preview(oneshot::Receiver<Result<(crate::acp::client::HttpClient, UpdatePreview), String>>),
    Apply(tokio::sync::watch::Receiver<UpdateObservation>),
    /// A plugin change and its daemon reconciliation result.
    Mutation(oneshot::Receiver<Result<String, String>>),
    InstallPreview(oneshot::Receiver<Result<InstallConsent, String>>),
    InstallApply(oneshot::Receiver<Result<String, String>>),
    Uninstall(oneshot::Receiver<Result<String, String>>),
}

#[derive(Debug)]
struct CheckedUpdates {
    statuses: Vec<UpdateStatus>,
    saved: bool,
    shared: Option<Result<Vec<UpdateStatus>, HttpError>>,
}

// Independent of the task that owns the UI for an explicit action.
enum InitialUpdateCache {
    NotRequested,
    Reading(oneshot::Receiver<Result<Vec<UpdateStatus>, HttpError>>),
    Unavailable(&'static str),
    Done,
}

#[derive(Clone, Default)]
struct UpdateObservation {
    accepted: Option<String>,
    log: Option<std::sync::Arc<crate::daemon::PluginJobLog>>,
    finished: Option<Result<String, String>>,
}

/// Submit exactly once, then observe on the client that produced consent.
async fn observe_update(
    client: &crate::acp::client::HttpClient,
    id: &str,
    fingerprint: Option<String>,
    events: &tokio::sync::watch::Sender<UpdateObservation>,
) -> Result<String, String> {
    use crate::acp::client::HttpError;
    let accepted = match client
        .update_plugin(
            id,
            &crate::daemon::ApplyUpdateBody {
                expected_fingerprint: fingerprint,
            },
        )
        .await
    {
        Ok(accepted) => accepted,
        Err(error) => {
            let refused = matches!(
                &error,
                HttpError::Unauthorized
                    | HttpError::ReadOnly
                    | HttpError::LocalPluginSourceRequired
                    | HttpError::PluginJobActive
                    | HttpError::PluginAlreadyInstalled
                    | HttpError::Daemon(crate::daemon::DaemonClientError::InvalidPathSegment)
            ) || matches!(&error, HttpError::Server { status, .. }
                if status.is_client_error() && *status != reqwest::StatusCode::REQUEST_TIMEOUT);
            return Err(if refused {
                format!("Update refused: {error}")
            } else {
                format!("Update outcome unknown: {error}. Inspect the same local Daemon; no operation was resubmitted.")
            });
        }
    };
    let job = accepted.job_id;
    events.send_modify(|state| state.accepted = Some(job.clone()));
    loop {
        let response = tokio::select! {
            _ = events.closed() => return Err(format!("Observation stopped; Daemon job {job} continues.")),
            response = client.plugin_job(&job) => response,
        }.map_err(|error| format!(
            "Job {job} outcome unknown: {error}. Run `env -u AOE_DAEMON_URL aoe plugin job {job}` on the same local Daemon host; no operation was resubmitted."
        ))?;
        let log = std::sync::Arc::new(response.log);
        let finished = match response.job.status {
            crate::daemon::PluginJobStatus::Running => None,
            crate::daemon::PluginJobStatus::Succeeded => Some(Ok(format!(
                "Updated {id}; Daemon job {job} finished. Worker restart requested; readiness is not implied."
            ))),
            crate::daemon::PluginJobStatus::Failed { error } =>
                Some(Err(format!("Daemon job {job} failed: {error}"))),
        };
        events.send_modify(|state| {
            state.log = Some(log);
            state.finished = finished.clone();
        });
        if let Some(result) = finished {
            return result;
        }
        tokio::select! {
            _ = events.closed() => return Err(format!("Observation stopped; Daemon job {job} continues.")),
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
        }
    }
}

pub struct PluginManagerDialog {
    /// The shared view-model the web dashboard also renders from, built off
    /// the registry so the TUI re-derives no plugin fields.
    rows: Vec<crate::plugin::PluginView>,
    load_errors: Vec<String>,
    selected: usize,
    error: Option<String>,
    info: Option<String>,
    /// Set when on-disk plugin config changes, for an embedding surface to
    /// pick up with [`Self::take_mutated`].
    mutated: bool,
    /// Hosted inside the settings screen, so Esc returns to the categories.
    embedded: bool,
    mode: Mode,
    pending: Option<Pending>,
    #[cfg(test)]
    observation_finished: Option<oneshot::Receiver<()>>,
    loading: Option<&'static str>,
    /// Update statuses from the last check, driving the per-row marker.
    updates: HashMap<String, UpdateStatus>,
    /// Successful verdicts not yet confirmed by the shared cache.
    unsaved_updates: HashSet<String>,
    check_errors: Vec<String>,
    /// Source and installation identity of each row when the list was loaded.
    installations: HashMap<String, (String, String)>,
    initial_update_cache: InitialUpdateCache,
    discover_rows: Vec<DiscoveryResult>,
    discover_selected: usize,
    discover_query: String,
    query_editing: bool,
    /// The plugin a preview or apply is running for, so `tick` can place it.
    pending_plugin: Option<String>,
    popup: Option<Popup>,
    update_client: Option<crate::acp::client::HttpClient>,
    /// Scroll offset into the popup body. A `Cell` so render can clamp it to
    /// the content height only render knows.
    popup_scroll: Cell<u16>,
    /// Once the user scrolls, a following popup stops chasing its tail.
    popup_user_scrolled: bool,
    /// Recorded through a `RefCell`: the settings screen renders by `&self`.
    mouse: RefCell<ListMouse>,
}

impl Default for PluginManagerDialog {
    fn default() -> Self {
        Self::new()
    }
}

/// Changelog lines the review popup renders before linking out for the rest.
const MAX_CHANGELOG_LINES: usize = 60;

/// How many trailing log lines the progress popup tails.
const PROGRESS_TAIL_LINES: usize = 30;

/// How far back the tail reads; build output can grow to megabytes.
const PROGRESS_TAIL_BYTES: u64 = 16 * 1024;

/// Append the changelog: release notes, commit subjects, or a single
/// "unavailable" line. Capped at [`MAX_CHANGELOG_LINES`], with `more_url` for
/// the rest.
fn push_changelog_lines(lines: &mut Vec<Line>, changelog: &UpdateChangelog, theme: &Theme) {
    if let Some(reason) = &changelog.unavailable_reason {
        lines.push(Line::from(Span::styled(
            reason.clone(),
            Style::default().fg(theme.dimmed),
        )));
        return;
    }
    if changelog.entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "No changelog available.",
            Style::default().fg(theme.dimmed),
        )));
        return;
    }
    lines.push(Line::from(Span::styled(
        "What's new:",
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
    )));
    let mut remaining = MAX_CHANGELOG_LINES;
    let mut clipped = false;
    'entries: for entry in &changelog.entries {
        match entry {
            ChangelogEntry::Release { tag, body, .. } => {
                if remaining == 0 {
                    clipped = true;
                    break;
                }
                lines.push(Line::from(Span::styled(
                    tag.clone(),
                    Style::default().fg(theme.text),
                )));
                remaining -= 1;
                if let Some(body) = body {
                    for line in body.lines() {
                        if remaining == 0 {
                            clipped = true;
                            break 'entries;
                        }
                        lines.push(Line::from(Span::styled(
                            format!("  {line}"),
                            Style::default().fg(theme.dimmed),
                        )));
                        remaining -= 1;
                    }
                }
            }
            ChangelogEntry::Commit { sha, subject, .. } => {
                if remaining == 0 {
                    clipped = true;
                    break;
                }
                let short: String = sha.chars().take(7).collect();
                lines.push(Line::from(Span::styled(
                    format!("  {short} {subject}"),
                    Style::default().fg(theme.dimmed),
                )));
                remaining -= 1;
            }
        }
    }
    // Link the full history when clipped here or upstream.
    if clipped || changelog.truncated {
        let marker = match &changelog.more_url {
            Some(url) => format!("  ... full changelog: {url}"),
            None => "  ... older history on GitHub".to_string(),
        };
        lines.push(Line::from(Span::styled(
            marker,
            Style::default().fg(theme.dimmed),
        )));
    }
}

/// Where a TUI-run lifecycle operation writes build output, beside the
/// dashboard's job logs.
fn tui_job_log(op: &str, id: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::plugin::plugins_dir()?
        .join("jobs")
        .join(format!("tui-{op}-{id}.log")))
}

/// Last `max_lines` lines of a log file, reading at most
/// [`PROGRESS_TAIL_BYTES`] from its end; empty while the file is absent.
fn read_log_tail(path: &Path, max_lines: usize) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let seeked = len > PROGRESS_TAIL_BYTES;
    if seeked
        && file
            .seek(SeekFrom::End(-(PROGRESS_TAIL_BYTES as i64)))
            .is_err()
    {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    // A mid-file seek almost certainly landed inside a line; drop the partial.
    if seeked && !lines.is_empty() {
        lines.remove(0);
    }
    lines
        .into_iter()
        .rev()
        .take(max_lines)
        .rev()
        .map(str::to_string)
        .collect()
}

/// Split `line` into rows of at most `width` columns, keeping every character
/// and each span's style. A wide glyph moves whole to the next row.
fn split_line_by_width(line: Line<'_>, width: u16) -> Vec<Line<'_>> {
    use unicode_width::UnicodeWidthChar;
    let width = usize::from(width);
    let mut rows: Vec<Vec<Span>> = vec![Vec::new()];
    let mut used = 0;
    for span in line.spans {
        let mut piece = String::new();
        for c in span.content.chars() {
            let w = c.width().unwrap_or(0);
            if used > 0 && used + w > width {
                if !piece.is_empty() {
                    let text = std::mem::take(&mut piece);
                    rows.last_mut()
                        .unwrap()
                        .push(Span::styled(text, span.style));
                }
                rows.push(Vec::new());
                used = 0;
            }
            piece.push(c);
            used += w;
        }
        if !piece.is_empty() {
            rows.last_mut()
                .unwrap()
                .push(Span::styled(piece, span.style));
        }
    }
    rows.into_iter()
        .map(|spans| Line {
            spans,
            style: line.style,
            alignment: line.alignment,
        })
        .collect()
}

fn wrapped_rows_total(lines: &[Line], width: u16) -> u16 {
    let rows: usize = lines.iter().map(|l| wrapped_line_count(l, width)).sum();
    u16::try_from(rows).unwrap_or(u16::MAX)
}

fn setting_type_label(t: aoe_plugin_api::SettingType) -> &'static str {
    match t {
        aoe_plugin_api::SettingType::String => "string",
        aoe_plugin_api::SettingType::Bool => "bool",
        aoe_plugin_api::SettingType::Integer => "integer",
        aoe_plugin_api::SettingType::Select => "select",
        aoe_plugin_api::SettingType::DynamicSelect => "dynamic_select",
        aoe_plugin_api::SettingType::ObjectList => "object_list",
        aoe_plugin_api::SettingType::Cron => "cron",
        aoe_plugin_api::SettingType::StringList => "string_list",
    }
}

fn capability_lines(capabilities: &[String], theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for cap in capabilities {
        lines.push(Line::from(Span::styled(
            format!("  {cap}"),
            Style::default().fg(theme.text),
        )));
        lines.extend(capability_notes(std::slice::from_ref(cap), theme));
    }
    lines
}

fn capability_notes(capabilities: &[String], theme: &Theme) -> Vec<Line<'static>> {
    capabilities
        .iter()
        .filter_map(|cap| capability_note(cap))
        .map(|note| {
            Line::from(Span::styled(
                format!("    {note}"),
                Style::default().fg(theme.dimmed),
            ))
        })
        .collect()
}

/// What a consent popup says about a plugin's UI: its slots, and the commands its pages run in the terminal.
fn ui_lines(ui: &[crate::plugin::install::UiView], theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut slots: Vec<&str> = ui.iter().map(|u| u.slot.as_str()).collect();
    let mut seen = std::collections::HashSet::new();
    slots.retain(|slot| seen.insert(*slot));
    if !slots.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("UI slots: {}", slots.join(", ")),
            Style::default().fg(theme.dimmed),
        )));
    }
    let commands: Vec<&str> = ui.iter().filter_map(|u| u.terminal.as_deref()).collect();
    if !commands.is_empty() {
        lines.push(Line::from(Span::styled(
            "Terminal views (run as you, unsandboxed, when opened):",
            Style::default().fg(theme.waiting),
        )));
        lines.extend(commands.iter().map(|command| {
            Line::from(Span::styled(
                format!("  $ {command}"),
                Style::default().fg(theme.dimmed),
            ))
        }));
    }
    lines
}

impl PluginManagerDialog {
    pub fn new() -> Self {
        let mut dialog = Self {
            rows: Vec::new(),
            load_errors: Vec::new(),
            selected: 0,
            error: None,
            info: None,
            mutated: false,
            embedded: false,
            mode: Mode::Browse,
            pending: None,
            #[cfg(test)]
            observation_finished: None,
            loading: None,
            updates: HashMap::new(),
            unsaved_updates: HashSet::new(),
            check_errors: Vec::new(),
            installations: HashMap::new(),
            initial_update_cache: InitialUpdateCache::NotRequested,
            discover_rows: Vec::new(),
            discover_selected: 0,
            discover_query: String::new(),
            query_editing: false,
            pending_plugin: None,
            popup: None,
            update_client: None,
            popup_scroll: Cell::new(0),
            popup_user_scrolled: false,
            mouse: RefCell::default(),
        };
        dialog.reload();
        dialog.mutated = false; // Initial load is not a user mutation.
        dialog
    }

    /// A manager hosted inside the settings screen; only the footer differs.
    pub fn embedded() -> Self {
        let mut dialog = Self::new();
        dialog.embedded = true;
        dialog
    }

    /// Take and clear the "config mutated" flag.
    pub fn take_mutated(&mut self) -> bool {
        std::mem::take(&mut self.mutated)
    }

    /// Whether the dialog owns every key (an open popup, or discover mode).
    /// The settings host checks it before intercepting Space.
    pub fn captures_input(&self) -> bool {
        self.popup.is_some() || self.discovering()
    }

    /// Whether the list shows plugins to install, which it needs the whole pane for.
    pub fn discovering(&self) -> bool {
        self.mode == Mode::Discover
    }

    /// The installed plugin `id`, whichever row is selected.
    pub fn plugin(&self, id: &str) -> Option<&crate::plugin::PluginView> {
        self.rows.iter().find(|row| row.id == id)
    }

    /// Back on the list, select `id`'s row, if it is installed.
    pub fn select_plugin(&mut self, id: &str) {
        self.mode = Mode::Browse;
        self.query_editing = false;
        if let Some(at) = self.rows.iter().position(|row| row.id == id) {
            self.selected = at;
        }
    }

    fn reload(&mut self) {
        // Only a config-mutating action reloads, so flag the mutation here.
        self.mutated = true;
        let registry = crate::plugin::reload_registry();
        // Unreadable: no row has an identity, and a check reports why.
        let lock = crate::plugin::lockfile::Lockfile::load().unwrap_or_default();
        self.rows = registry
            .all()
            .iter()
            .map(|p| p.locked_view(&lock))
            .collect();
        self.load_errors = registry.load_errors().to_vec();
        self.installations = self
            .rows
            .iter()
            .filter_map(|row| {
                Some((
                    row.id.clone(),
                    (row.source.clone()?, row.installation_id.clone()?),
                ))
            })
            .collect();
        self.updates.clear();
        self.unsaved_updates.clear();
        self.check_errors.clear();
        self.initial_update_cache = InitialUpdateCache::NotRequested;
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn open_popup(&mut self, popup: Popup) {
        self.popup = Some(popup);
        self.popup_scroll.set(0);
        self.popup_user_scrolled = false;
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<KeyEvent> {
        if let Some(key) = self.mouse.get_mut().hint_at(col, row) {
            return Some(key);
        }
        if self.popup.is_some() || self.query_editing {
            return None;
        }
        let len = self.list_len();
        let selected = if self.mode == Mode::Discover {
            &mut self.discover_selected
        } else {
            &mut self.selected
        };
        self.mouse.get_mut().click_row(col, row, len, selected)
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let (len, rows_live) = (self.list_len(), self.popup.is_none());
        self.mouse.get_mut().handle_hover(col, row, len, rows_live)
    }

    fn list_len(&self) -> usize {
        if self.mode == Mode::Discover {
            self.discover_rows.len()
        } else {
            self.rows.len()
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        self.info = None;
        // An open popup owns the keyboard until the user decides.
        if self.popup.is_some() {
            return self.handle_popup_key(key);
        }
        if self.mode == Mode::Discover {
            return self.handle_discover_key(key);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => DialogResult::Cancel,
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.rows.is_empty() {
                    self.selected = (self.selected + 1).min(self.rows.len() - 1);
                }
                DialogResult::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                DialogResult::Continue
            }
            KeyCode::Char(' ') => {
                self.start_toggle();
                DialogResult::Continue
            }
            KeyCode::Enter | KeyCode::Char('i') => {
                self.open_details();
                DialogResult::Continue
            }
            // Re-approve a plugin whose grant no longer covers its manifest.
            KeyCode::Char('a') => {
                self.open_reapprove();
                DialogResult::Continue
            }
            // On-demand network actions; a second press while one is in
            // flight is ignored.
            KeyCode::Char('c') => {
                self.start_update_check();
                DialogResult::Continue
            }
            KeyCode::Char('d') => {
                self.start_discover();
                DialogResult::Continue
            }
            // Only when the last `c` check found an update available.
            KeyCode::Char('u') => {
                if let Some(row) = self.rows.get(self.selected) {
                    if self.updates.get(&row.id).is_some_and(|u| u.needs_update) {
                        self.start_preview(row.id.clone());
                    }
                }
                DialogResult::Continue
            }
            KeyCode::Char('x') => {
                if let Some(row) = self.rows.get(self.selected) {
                    if row.builtin {
                        self.info = Some(format!("{} is builtin; disable it instead.", row.id));
                    } else {
                        self.open_popup(Popup::ConfirmUninstall { id: row.id.clone() });
                    }
                }
                DialogResult::Continue
            }
            // An external `aoe plugin` may have changed it meanwhile.
            KeyCode::Char('r') => {
                if !matches!(self.pending, Some(Pending::Updates(_))) {
                    self.reload();
                    self.info = Some("Refreshed.".to_string());
                }
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    fn handle_popup_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        // Every popup body scrolls with the same keys.
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                self.popup_scroll
                    .set(self.popup_scroll.get().saturating_add(1));
                self.popup_user_scrolled = true;
                return DialogResult::Continue;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.popup_scroll
                    .set(self.popup_scroll.get().saturating_sub(1));
                self.popup_user_scrolled = true;
                return DialogResult::Continue;
            }
            _ => {}
        }
        let Some(popup) = self.popup.take() else {
            return DialogResult::Continue;
        };
        match popup {
            Popup::Review(review) => self.handle_review_key(key, *review),
            Popup::Install(consent) => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.start_install_apply(*consent);
                    DialogResult::Continue
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {
                    self.info = Some("Install cancelled.".to_string());
                    DialogResult::Continue
                }
                _ => {
                    self.popup = Some(Popup::Install(consent));
                    DialogResult::Continue
                }
            },
            Popup::Reapprove(consent) => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.start_reapproval(consent);
                    DialogResult::Continue
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => DialogResult::Continue,
                _ => {
                    self.popup = Some(Popup::Reapprove(consent));
                    DialogResult::Continue
                }
            },
            Popup::ConfirmUninstall { id } => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.start_uninstall(id);
                    DialogResult::Continue
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => DialogResult::Continue,
                _ => {
                    self.popup = Some(Popup::ConfirmUninstall { id });
                    DialogResult::Continue
                }
            },
            Popup::Details(details) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => DialogResult::Continue,
                _ => {
                    self.popup = Some(Popup::Details(details));
                    DialogResult::Continue
                }
            },
            Popup::Progress(progress) => {
                // Once done any decision key dismisses it. While it runs, Esc
                // hides the popup without cancelling, so a hung fetch cannot
                // trap the keyboard; the result then lands in the footer.
                let dismiss = if progress.done.is_some() {
                    matches!(key.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter)
                } else {
                    key.code == KeyCode::Esc
                };
                if !dismiss {
                    self.popup = Some(Popup::Progress(progress));
                }
                DialogResult::Continue
            }
        }
    }

    /// Keys for the update review popup. The caller took it out of
    /// `self.popup`; put it back unless the key decided it.
    fn handle_review_key(&mut self, key: KeyEvent, review: Review) -> DialogResult<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => {
                self.start_apply(review.id, Some(review.fingerprint));
                DialogResult::Continue
            }
            // Decline records the dismissal and keeps the active version. A
            // safe update has nothing to dismiss, so `n` just closes.
            KeyCode::Char('n') => {
                if review.consent.is_some() {
                    match crate::plugin::install::dismiss_update(&review.id, &review.fingerprint) {
                        Ok(()) => {
                            // Flag the config write so an embedding surface
                            // resyncs and cannot clobber the dismissal.
                            self.mutated = true;
                            self.info = Some(format!("Declined update for {}.", review.id));
                            // The Daemon that previewed it, not whatever the environment names.
                            if let (Some(consent), Some(client)) =
                                (&review.consent, self.update_client.clone())
                            {
                                let notice = crate::plugin::update_check::PendingUpdate {
                                    id: review.id.clone(),
                                    version: consent.notice_version.clone(),
                                    source: consent.notice_source.clone(),
                                };
                                tokio::spawn(async move {
                                    if client.dismiss_plugin_updates(&[notice]).await.is_err() {
                                        tracing::warn!(target: "plugin.host", "a declined update's notice stays");
                                    }
                                });
                            }
                        }
                        Err(e) => self.error = Some(format!("{e:#}")),
                    }
                }
                DialogResult::Continue
            }
            // Close without deciding.
            KeyCode::Esc | KeyCode::Char('q') => DialogResult::Continue,
            _ => {
                self.popup = Some(Popup::Review(Box::new(review)));
                DialogResult::Continue
            }
        }
    }

    fn handle_discover_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        if self.query_editing {
            match key.code {
                KeyCode::Esc => self.query_editing = false,
                KeyCode::Enter => {
                    self.query_editing = false;
                    self.start_discover();
                }
                KeyCode::Backspace => {
                    self.discover_query.pop();
                }
                KeyCode::Char(c) => self.discover_query.push(c),
                _ => {}
            }
            return DialogResult::Continue;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = Mode::Browse;
                DialogResult::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.discover_rows.is_empty() {
                    self.discover_selected =
                        (self.discover_selected + 1).min(self.discover_rows.len() - 1);
                }
                DialogResult::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.discover_selected = self.discover_selected.saturating_sub(1);
                DialogResult::Continue
            }
            // Install the selected result: fetch its consent disclosure, then
            // approve in the same popup the CLI prompt and web modal render.
            KeyCode::Enter => {
                self.start_install_preview();
                DialogResult::Continue
            }
            KeyCode::Char('/') => {
                self.query_editing = true;
                DialogResult::Continue
            }
            KeyCode::Char('d') => {
                self.start_discover();
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    /// Keep displayed enable-state unchanged until the operation succeeds.
    /// An RPC error can leave the remote outcome unknown.
    fn start_toggle(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let id = row.id.clone();
        let target = !row.enabled;
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let verb = if target { "Enabled" } else { "Disabled" };
            let message = match crate::plugin::install::set_enabled_live(&id, target).await {
                Ok(LiveToggle::Daemon) => {
                    Ok(format!("{verb} {id}; the daemon reconciled its workers."))
                }
                Ok(LiveToggle::Local) => Ok(format!("{verb} {id}.")),
                Ok(LiveToggle::LocalDaemonStale { reason }) => Ok(format!(
                    "{verb} {id}. Daemon not updated ({reason}); restart it or toggle from the dashboard."
                )),
                Err(e) => Err(format!("{e:#}")),
            };
            _ = tx.send(message);
        });
        self.pending = Some(Pending::Mutation(rx));
        self.loading = Some("Applying…");
        self.error = None;
    }

    fn start_reapproval(&mut self, consent: ReapproveConsent) {
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let ReapproveConsent {
                id,
                fingerprint,
                adapter_digests,
                ..
            } = consent;
            let approval = tokio::task::spawn_blocking({
                let id = id.clone();
                move || {
                    crate::plugin::install::approve_installed(&id, &fingerprint, &adapter_digests)
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| format!("{error:#}")));
            let result = match approval {
                Err(error) => Err(error),
                Ok(()) => Ok(match crate::plugin::install::restart_worker_live(&id).await {
                    LiveRestart::Daemon => format!("Approved {id}; daemon refreshed."),
                    LiveRestart::NoDaemon => {
                        format!("Approved {id} locally; restart a running daemon to apply it.")
                    }
                    LiveRestart::ReadOnlyDaemon => format!(
                        "Approved {id} locally. The read-only daemon still shows it as inactive; restart it."
                    ),
                    LiveRestart::DaemonStale { reason } => format!(
                        "Approved {id} locally. Daemon not refreshed ({reason}); restart it before launching affected sessions."
                    ),
                }),
            };
            _ = tx.send(result);
        });
        self.pending = Some(Pending::Mutation(rx));
        self.loading = Some("Applying…");
        self.error = None;
    }

    /// Open the full disclosure for the selected row.
    fn open_details(&mut self) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let registry = crate::plugin::registry();
        let Some(plugin) = registry.get(&row.id) else {
            return;
        };
        let m = &plugin.manifest;
        let commands = m
            .commands
            .iter()
            .map(|c| {
                let title = if c.title.is_empty() {
                    c.id.clone()
                } else {
                    format!("{} ({})", c.title, c.id)
                };
                if c.description.is_empty() {
                    title
                } else {
                    format!("{title}: {}", c.description)
                }
            })
            .collect();
        let keybinds = m
            .keybinds
            .iter()
            .map(|kb| {
                let note = match crate::tui::home::bindings::parse_chord(&kb.key) {
                    Some(c) if crate::tui::home::bindings::core_shadows(&c) => {
                        " (shadowed by core)"
                    }
                    Some(_) => "",
                    None => " (invalid key, ignored)",
                };
                format!("{} -> {}{note}", kb.key, kb.command)
            })
            .collect();
        let runtime = m.runtime.as_ref().map(|r| match r {
            aoe_plugin_api::RuntimeSpec::Command {
                command,
                system,
                build,
            } => {
                let mut s = format!("command: {}", command.join(" "));
                if *system {
                    s.push_str(" (resolved on the daemon's PATH)");
                }
                if !build.is_empty() {
                    s.push_str(&format!(
                        "; {} build step(s) at install/update",
                        build.len()
                    ));
                }
                s
            }
            aoe_plugin_api::RuntimeSpec::ReleaseBinary { asset, .. } => {
                format!("release binary: {asset}")
            }
        });
        let settings = m
            .settings
            .iter()
            .map(|s| {
                let label = if s.label.is_empty() {
                    s.key.clone()
                } else {
                    format!("{} ({})", s.label, s.key)
                };
                format!("{label}: {}", setting_type_label(s.value_type))
            })
            .collect();
        let details = Details {
            view: row.clone(),
            commands,
            keybinds,
            runtime,
            settings,
            dir: plugin.dir.as_ref().map(|d| d.display().to_string()),
        };
        self.open_popup(Popup::Details(Box::new(details)));
    }

    /// Re-approval consent for a grant that no longer covers the manifest.
    fn open_reapprove(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if !row.needs_reapproval {
            self.info = Some(format!("{} does not need approval.", row.id));
            return;
        }
        match crate::plugin::install::reapprove_consent(&row.id) {
            Ok(consent) => self.open_popup(Popup::Reapprove(consent)),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn start_update_check(&mut self) {
        if self.pending.is_some() {
            return;
        }
        self.initial_update_cache = InitialUpdateCache::Done;
        self.info = None;
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = async {
                let endpoint = crate::cli::daemon_start::require_local_read_daemon()
                    .await
                    .map_err(|e| format!("Update check failed: {e}"))?;
                let client = crate::acp::client::HttpClient::new(endpoint)
                    .map_err(|e| format!("Update check failed: {e}"))?;
                let (statuses, saved) = client
                    .check_plugin_updates()
                    .await
                    .map_err(|e| format!("Update check failed: {e}"))?;
                let shared = if saved || statuses.iter().any(|status| status.error.is_some()) {
                    Some(client.cached_plugin_update_statuses().await)
                } else {
                    None
                };
                Ok(CheckedUpdates {
                    statuses,
                    saved,
                    shared,
                })
            }
            .await;
            _ = tx.send(result);
        });
        self.pending = Some(Pending::Updates(rx));
        self.loading = Some("Checking for updates…");
        self.error = None;
        self.check_errors.clear();
    }

    fn start_preview(&mut self, id: String) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        let preview_id = id.clone();
        tokio::spawn(async move {
            let result = async {
                let endpoint = crate::cli::daemon_start::require_local_read_daemon()
                    .await
                    .map_err(|e| format!("Update refused: {e}"))?;
                let client = crate::acp::client::HttpClient::new(endpoint)
                    .map_err(|e| format!("Update refused: {e}"))?;
                let preview = client
                    .preview_plugin_update(&preview_id)
                    .await
                    .map_err(|e| format!("Update preview refused: {e}"))?;
                Ok((client, preview))
            }
            .await;
            _ = tx.send(result);
        });
        self.pending_plugin = Some(id);
        self.pending = Some(Pending::Preview(rx));
        self.loading = Some("Checking update…");
        self.error = None;
    }

    fn start_apply(&mut self, id: String, fingerprint: Option<String>) {
        if self.pending.is_some() {
            return;
        }
        let Some(client) = self.update_client.clone() else {
            self.error = Some("Update refused: review it again on the local Daemon.".into());
            return;
        };
        let (tx, rx) = tokio::sync::watch::channel(UpdateObservation::default());
        #[cfg(test)]
        let stopped = {
            let (stopped, finished) = oneshot::channel();
            self.observation_finished = Some(finished);
            stopped
        };
        let apply_id = id.clone();
        tokio::spawn(async move {
            let result = observe_update(&client, &apply_id, fingerprint, &tx).await;
            tx.send_if_modified(|state| {
                if state.finished.is_some() {
                    false
                } else {
                    state.finished = Some(result);
                    true
                }
            });
            #[cfg(test)]
            {
                _ = stopped.send(());
            }
        });
        self.pending_plugin = Some(id.clone());
        self.pending = Some(Pending::Apply(rx));
        self.open_popup(Popup::Progress(Progress {
            title: format!(" Updating {id} "),
            log_path: PathBuf::new(),
            daemon_job: None,
            daemon_log: None,
            done: None,
        }));
        self.loading = Some("Updating…");
        self.error = None;
    }

    fn start_discover(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let query = {
            let trimmed = self.discover_query.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = crate::plugin::discover::discover(query.as_deref())
                .await
                .map_err(|e| format!("{e:#}"));
            _ = tx.send(result);
        });
        self.pending = Some(Pending::Discover(rx));
        self.loading = Some("Searching GitHub…");
        self.error = None;
    }

    /// Probe the selected discovery result for its consent disclosure.
    fn start_install_preview(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some(result) = self.discover_rows.get(self.discover_selected) else {
            return;
        };
        if result.badge == DiscoveryBadge::Installed {
            self.info = Some(format!("{} is already installed.", result.slug));
            return;
        }
        let source = result.slug.clone();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            _ = tx.send(
                crate::plugin::install::preview_install(&source, false)
                    .await
                    .map_err(|e| format!("{e:#}")),
            );
        });
        self.pending = Some(Pending::InstallPreview(rx));
        self.loading = Some("Fetching plugin…");
        self.error = None;
    }

    /// Apply an approved install, pinned to the fingerprint the popup showed.
    fn start_install_apply(&mut self, consent: InstallConsent) {
        if self.pending.is_some() {
            return;
        }
        let log_path = match tui_job_log("install", &consent.id) {
            Ok(path) => path,
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                return;
            }
        };
        if let Err(error) = std::fs::remove_file(&log_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    target: "plugin.install",
                    path = %log_path.display(),
                    %error,
                    "could not clear previous install log"
                );
                self.error = Some(
                    "Install did not start. See `aoe logs` for the path. Move the old log aside and retry."
                        .into(),
                );
                return;
            }
        }
        let (tx, rx) = oneshot::channel();
        let source = consent.source.clone();
        let fingerprint = consent.fingerprint.clone();
        let task_log = log_path.clone();
        tokio::spawn(async move {
            let result = async {
                let log = crate::plugin::install::OperationLog::file(&task_log)
                    .map_err(|e| format!("{e:#}"))?;
                crate::plugin::install::apply_install(&source, &fingerprint, false, log)
                    .await
                    .map(|report| format!("Installed {} {}.", report.id, report.version))
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            _ = tx.send(result);
        });
        self.pending_plugin = Some(consent.id.clone());
        self.pending = Some(Pending::InstallApply(rx));
        self.open_popup(Popup::Progress(Progress {
            title: format!(" Installing {} ", consent.id),
            log_path,
            daemon_job: None,
            daemon_log: None,
            done: None,
        }));
        self.loading = Some("Installing…");
        self.error = None;
    }

    fn start_uninstall(&mut self, id: String) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        let task_id = id.clone();
        tokio::spawn(async move {
            let blocking_id = task_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::plugin::install::uninstall(&blocking_id).map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
            .map(|()| format!("Uninstalled {task_id}."));
            _ = tx.send(result);
        });
        self.pending_plugin = Some(id);
        self.pending = Some(Pending::Uninstall(rx));
        self.loading = Some("Uninstalling…");
        self.error = None;
    }

    /// Land a finished task in the open progress popup, or the footer.
    fn finish_operation(&mut self, result: Result<String, String>) {
        let ok = result.is_ok();
        if ok {
            self.reload();
        }
        match &mut self.popup {
            Some(Popup::Progress(progress)) => progress.done = Some(result),
            _ => match result {
                Ok(message) => self.info = Some(message),
                Err(message) => self.error = Some(message),
            },
        }
    }

    /// Drops what a Daemon that is gone said; the next tick reads the current one.
    pub fn forget_updates(&mut self) {
        if matches!(self.pending, Some(Pending::Updates(_))) {
            self.pending = None;
            self.loading = None;
            self.error = Some("Lost the Daemon during the check. Press c to check again.".into());
        }
        self.info = None;
        self.updates.clear();
        self.unsaved_updates.clear();
        self.check_errors.clear();
        self.initial_update_cache = InitialUpdateCache::NotRequested;
    }

    fn matches_installation(&self, status: &UpdateStatus) -> bool {
        self.installations
            .get(&status.id)
            .is_some_and(|(source, id)| {
                status.source == *source && status.installation_id.as_deref() == Some(id.as_str())
            })
    }

    fn finish_update_check(&mut self, checked: CheckedUpdates) {
        let CheckedUpdates {
            mut statuses,
            saved,
            shared,
        } = checked;
        let checked_any = !statuses.is_empty();
        let has_visible_lock_error = |dialog: &Self, status: &UpdateStatus| {
            status.installation_id.is_none()
                && status.error.is_some()
                && (dialog
                    .installations
                    .get(&status.id)
                    .is_some_and(|(source, _)| source == &status.source)
                    || dialog
                        .plugin(&status.id)
                        .and_then(|row| row.source.as_deref())
                        == Some(status.source.as_str()))
        };
        // A non-null verdict can signal a replacement only if we know what it replaced.
        statuses.retain(|status| {
            if status.installation_id.is_some() {
                self.installations.contains_key(&status.id)
            } else {
                has_visible_lock_error(self, status)
            }
        });
        let shared_unavailable = matches!(&shared, Some(Err(_)));
        let shared_available = matches!(&shared, Some(Ok(_)));
        let changed = statuses
            .iter()
            .any(|status| status.installation_id.is_some() && !self.matches_installation(status));
        let mut unsaved_known = HashMap::new();
        for status in &statuses {
            if status.error.is_some()
                && self.unsaved_updates.contains(&status.id)
                && self.matches_installation(status)
            {
                if let Some(known) = self.updates.remove(&status.id).filter(|known| {
                    known.source == status.source && known.installation_id == status.installation_id
                }) {
                    unsaved_known.insert(status.id.clone(), known);
                }
            }
        }
        let mut shared_lock_errors = Vec::new();
        if let Some(shared) = shared {
            match shared {
                Ok(mut statuses) => {
                    // Visible lock errors cannot be bound to a verdict in `updates`.
                    shared_lock_errors
                        .extend(statuses.extract_if(.., |s| has_visible_lock_error(self, s)));
                    self.updates = statuses
                        .into_iter()
                        .filter(|s| self.matches_installation(s))
                        .map(|s| (s.id.clone(), s))
                        .collect();
                    self.unsaved_updates.clear();
                }
                Err(_) => {
                    if saved {
                        for status in &statuses {
                            if status.error.is_none() || !self.matches_installation(status) {
                                self.updates.remove(&status.id);
                                self.unsaved_updates.remove(&status.id);
                            }
                        }
                    }
                }
            }
        }
        // A failed first check has no cache entry to confirm.
        let unconfirmed = saved
            && shared_available
            && statuses.iter().any(|status| {
                status.error.is_none()
                    && self.matches_installation(status)
                    && !self.updates.contains_key(&status.id)
            });
        // Only successful checks date verdicts. A saved failure may leave no shared verdict.
        let prefer_unsaved = |known: &UpdateStatus, shared: &UpdateStatus| match (
            known.checked_at,
            shared.checked_at,
        ) {
            (Some(known), Some(shared)) => known > shared,
            _ => !saved,
        };
        for (id, known) in unsaved_known {
            if !shared_available
                || self
                    .updates
                    .get(&id)
                    .is_none_or(|shared| prefer_unsaved(&known, shared))
            {
                self.unsaved_updates.insert(id.clone());
                self.updates.insert(id, known);
            }
        }
        if !saved {
            // A completed check enumerates installed targets. Omission retires
            // even a stale shared badge; an explicit failure is still a target.
            let returned: HashSet<_> = statuses.iter().map(|status| status.id.as_str()).collect();
            self.updates.retain(|id, _| returned.contains(id.as_str()));
            self.unsaved_updates
                .retain(|id| self.updates.contains_key(id));
            shared_lock_errors.retain(|s| returned.contains(s.id.as_str()));
        }
        let mut check_errors = Vec::new();
        let mut error_ids = HashSet::new();
        let mut report_error = |s: &UpdateStatus| {
            let Some(error) = &s.error else { return };
            if !error_ids.insert(s.id.clone()) {
                return;
            }
            let detail = if s.installation_id.is_some() {
                "Update check failed. Press c to try again."
            } else if error.starts_with("no lockfile entry for ") {
                "No lockfile entry; reinstall the plugin to record one."
            } else {
                "Could not read the installation lock. Repair plugins.lock or reinstall the plugin, then check again."
            };
            check_errors.push(format!("{}: {detail}", s.id));
        };
        for mut status in statuses {
            if status.installation_id.is_none() {
                report_error(&status);
                continue;
            }
            if !self.matches_installation(&status) {
                if !saved {
                    self.updates.remove(&status.id);
                    self.unsaved_updates.remove(&status.id);
                }
                continue;
            }
            if status.error.is_some() {
                report_error(&status);
                if let Some(known) = self.updates.get_mut(&status.id).filter(|known| {
                    known.source == status.source && known.installation_id == status.installation_id
                }) {
                    known.error = status.error;
                } else if !saved {
                    self.unsaved_updates.remove(&status.id);
                    status.checked_at = None;
                    self.updates.insert(status.id.clone(), status);
                }
            } else if !saved
                && (!shared_available
                    || self
                        .updates
                        .get(&status.id)
                        .is_none_or(|shared| prefer_unsaved(&status, shared)))
            {
                self.unsaved_updates.insert(status.id.clone());
                self.updates.insert(status.id.clone(), status);
            }
        }
        // The shared read can contain failures superseded by a newer successful
        // verdict, or stale rows omitted by an unsaved check. Report only the
        // reconciled failures, after the explicit failures from this check.
        if shared_available {
            let mut shared_errors: Vec<_> = self
                .updates
                .values()
                .filter(|s| s.error.is_some() && self.matches_installation(s))
                .chain(&shared_lock_errors)
                .collect();
            shared_errors.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            for status in shared_errors {
                report_error(status);
            }
        }
        let errors = check_errors.len();
        if shared_unavailable {
            check_errors
                .push("Could not reload shared plugin updates. Press c to check again.".into());
        }
        self.check_errors = check_errors;
        let outdated = self
            .updates
            .values()
            .filter(|status| status.needs_update && self.matches_installation(status))
            .count();
        self.info = Some(if changed {
            "Plugins changed during the check. Press r to refresh, then c to check again.".into()
        } else if shared_unavailable || unconfirmed {
            if errors == 0 {
                "Could not confirm shared plugin updates. Press c to check again.".into()
            } else {
                format!("Could not confirm shared plugin updates; {errors} check error(s). Press c to check again.")
            }
        } else if outdated == 0
            && errors == 0
            && !self
                .updates
                .values()
                .any(|status| status.error.is_none() && self.matches_installation(status))
        {
            if !checked_any
                && self.installations.is_empty()
                && self.rows.iter().all(|row| row.builtin)
            {
                "No external plugins installed.".into()
            } else {
                "No update results for the listed plugins.".into()
            }
        } else {
            match (outdated, errors) {
                (0, 0) => "All plugins up to date.".into(),
                (n, 0) => format!("{n} plugin(s) have updates available."),
                (n, e) => format!("{n} update(s) available, {e} check error(s)."),
            }
        });
    }

    fn poll_initial_update_cache(&mut self) -> bool {
        use oneshot::error::TryRecvError;
        let answer = match &mut self.initial_update_cache {
            InitialUpdateCache::NotRequested => {
                let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                    return false;
                };
                let (tx, rx) = oneshot::channel();
                runtime.spawn(async move {
                    let answer = match HttpClient::local() {
                        Ok(client) => client.cached_plugin_update_statuses().await,
                        Err(error) => Err(error),
                    };
                    _ = tx.send(answer);
                });
                self.initial_update_cache = InitialUpdateCache::Reading(rx);
                return true;
            }
            InitialUpdateCache::Reading(rx) => rx.try_recv(),
            _ => return false,
        };
        self.initial_update_cache = match answer {
            Ok(Ok(statuses)) => {
                self.updates = statuses
                    .into_iter()
                    .filter(|s| self.matches_installation(s))
                    .map(|s| (s.id.clone(), s))
                    .collect();
                InitialUpdateCache::Done
            }
            Ok(Err(HttpError::PluginUpdatesCityhall)) => InitialUpdateCache::Unavailable(
                "Cached plugin updates are unavailable in CityHall mode.",
            ),
            Ok(Err(HttpError::Unauthorized | HttpError::ReadOnly))
            | Ok(Err(HttpError::Server {
                status: reqwest::StatusCode::FORBIDDEN,
                ..
            })) => {
                InitialUpdateCache::Unavailable("The local Daemon refused cached plugin updates.")
            }
            Err(TryRecvError::Empty) => return false,
            _ => InitialUpdateCache::Unavailable(
                "Could not load cached plugin updates. Press c to check.",
            ),
        };
        true
    }

    /// Poll the initial cache and any user action independently.
    pub fn tick(&mut self) -> bool {
        self.poll_initial_update_cache() | self.poll_pending()
    }

    fn poll_pending(&mut self) -> bool {
        use oneshot::error::TryRecvError;
        let Some(pending) = &mut self.pending else {
            return false;
        };
        match pending {
            Pending::Updates(rx) => match rx.try_recv() {
                Ok(Err(message)) => {
                    self.error = Some(message);
                    self.pending = None;
                    self.loading = None;
                    true
                }
                Ok(Ok(checked)) => {
                    self.finish_update_check(checked);
                    self.pending = None;
                    self.loading = None;
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.error = Some("Update check failed.".to_string());
                    self.pending = None;
                    self.loading = None;
                    true
                }
            },
            Pending::Discover(rx) => match rx.try_recv() {
                Ok(Ok(results)) => {
                    self.discover_rows = results;
                    self.discover_selected = 0;
                    self.mode = Mode::Discover;
                    self.pending = None;
                    self.loading = None;
                    true
                }
                Ok(Err(message)) => {
                    self.error = Some(message);
                    self.pending = None;
                    self.loading = None;
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.error = Some("Discovery failed.".to_string());
                    self.pending = None;
                    self.loading = None;
                    true
                }
            },
            Pending::Preview(rx) => match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.loading = None;
                    let result = result.map(|(client, preview)| {
                        self.update_client = Some(client);
                        preview
                    });
                    match result {
                        Ok(UpdatePreview::NoUpdate { .. }) => {
                            self.info = Some("Already up to date.".to_string());
                        }
                        Ok(UpdatePreview::SafeUpdate {
                            to_version,
                            fingerprint,
                            changelog,
                            notice,
                        }) => {
                            if let Some(id) = self.pending_plugin.clone() {
                                let from_version = self
                                    .rows
                                    .iter()
                                    .find(|r| r.id == id)
                                    .map(|r| r.version.clone())
                                    .unwrap_or_default();
                                self.open_popup(Popup::Review(Box::new(Review {
                                    id,
                                    from_version,
                                    to_version,
                                    fingerprint,
                                    changelog,
                                    consent: None,
                                    notice,
                                })));
                            }
                        }
                        // A dismissed version resurfaces only when a newer
                        // one appears.
                        Ok(UpdatePreview::ConsentRequired {
                            consent,
                            dismissed,
                            notice,
                        }) => {
                            if dismissed {
                                self.info = Some(format!(
                                    "Update for {} was already declined.",
                                    consent.id
                                ));
                            } else {
                                self.open_popup(Popup::Review(Box::new(Review {
                                    id: consent.id.clone(),
                                    from_version: consent.from_version.clone(),
                                    to_version: consent.to_version.clone(),
                                    fingerprint: consent.fingerprint.clone(),
                                    changelog: consent.changelog.clone(),
                                    consent: Some(*consent),
                                    notice,
                                })));
                            }
                        }
                        Err(message) => self.error = Some(message),
                    }
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.error = Some("Update check failed.".to_string());
                    self.pending = None;
                    self.loading = None;
                    true
                }
            },
            Pending::Apply(rx) => {
                if matches!(rx.has_changed(), Ok(false)) {
                    return false;
                }
                let closed = rx.has_changed().is_err();
                let snapshot = rx.borrow_and_update().clone();
                if let Some(id) = snapshot.accepted {
                    self.info = Some(format!("Accepted job {id}; observe with `env -u AOE_DAEMON_URL aoe plugin job {id}` on the local host."));
                    if let Some(Popup::Progress(progress)) = &mut self.popup {
                        progress.daemon_job = Some(id);
                    }
                }
                if let Some(Popup::Progress(progress)) = &mut self.popup {
                    if let Some(log) = snapshot.log {
                        progress.log_path = PathBuf::from(&log.path);
                        progress.daemon_log = Some(log);
                    }
                }
                if let Some(result) = snapshot.finished {
                    self.pending = None;
                    self.loading = None;
                    if result.is_ok() {
                        if let Some(id) = self.pending_plugin.take() {
                            self.updates.remove(&id);
                        }
                    }
                    self.finish_operation(result);
                } else if closed {
                    self.pending = None;
                    self.loading = None;
                    self.finish_operation(Err("Update outcome unknown; inspect jobs on the same local Daemon. No operation was resubmitted.".to_string()));
                }
                true
            }
            Pending::Mutation(rx) => match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.loading = None;
                    match result {
                        Ok(message) => {
                            self.info = Some(message);
                            self.error = None;
                            self.reload();
                        }
                        Err(message) => self.error = Some(message),
                    }
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.error = Some("Plugin change interrupted.".to_string());
                    self.pending = None;
                    self.loading = None;
                    true
                }
            },
            Pending::InstallPreview(rx) => match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.loading = None;
                    match result {
                        Ok(consent) => self.open_popup(Popup::Install(Box::new(consent))),
                        Err(message) => self.error = Some(message),
                    }
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.error = Some("Install preview failed.".to_string());
                    self.pending = None;
                    self.loading = None;
                    true
                }
            },
            Pending::InstallApply(rx) => match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.loading = None;
                    self.pending_plugin = None;
                    self.finish_operation(result);
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.pending = None;
                    self.loading = None;
                    self.finish_operation(Err("Install failed.".to_string()));
                    true
                }
            },
            Pending::Uninstall(rx) => match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.loading = None;
                    self.pending_plugin = None;
                    match result {
                        Ok(message) => {
                            self.info = Some(message);
                            self.error = None;
                            self.reload();
                        }
                        Err(message) => self.error = Some(message),
                    }
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Closed) => {
                    self.error = Some("Uninstall failed.".to_string());
                    self.pending = None;
                    self.loading = None;
                    true
                }
            },
        }
    }

    /// The selected plugin row, for an embedding surface to read.
    pub fn selected(&self) -> Option<&crate::plugin::PluginView> {
        self.rows.get(self.selected)
    }

    /// Show a staged enable/disable without touching disk: the settings host
    /// persists it on save, so the row can reflect it at once.
    pub fn set_row_enabled(&mut self, id: &str, enabled: bool) {
        if let Some(row) = self.rows.iter_mut().find(|r| r.id == id) {
            row.enabled = enabled;
        }
    }

    /// Render as a centered modal into a cleared, clamped sub-rect.
    pub fn render(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let width = area.width.clamp(40, 100);
        let height = area.height.clamp(12, 28);
        let rect = centered_rect(area, width, height);
        f.render_widget(Clear, rect);
        self.render_into(f, rect, theme, true);
    }

    /// Render into `area` without centering or clearing, for the settings
    /// Plugins category. `focused` mirrors the fields-pane focus.
    pub fn render_inline(&self, f: &mut Frame, area: Rect, theme: &Theme, focused: bool) {
        self.render_into(f, area, theme, focused);
    }

    fn render_into(&self, f: &mut Frame, rect: Rect, theme: &Theme, focused: bool) {
        let border_color = if focused { theme.accent } else { theme.border };
        let block = Block::default()
            .title(" Plugins ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .padding(Padding::horizontal(1));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        self.mouse.borrow_mut().reset();
        self.render_browse(f, inner, theme);
        self.render_popup(f, rect, theme);
        self.mouse
            .borrow()
            .paint_hover(f, theme, self.list_len(), self.popup.is_none());
    }

    /// Render only the open popup, over a plugin's settings.
    pub fn render_popup_over(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        self.mouse.borrow_mut().reset();
        self.render_popup(f, area, theme);
    }

    fn render_popup(&self, f: &mut Frame, rect: Rect, theme: &Theme) {
        match &self.popup {
            Some(Popup::Review(review)) => self.render_review(f, rect, theme, review),
            Some(Popup::Install(consent)) => self.render_install_consent(f, rect, theme, consent),
            Some(Popup::Reapprove(consent)) => self.render_reapprove(f, rect, theme, consent),
            Some(Popup::ConfirmUninstall { id }) => {
                self.render_confirm_uninstall(f, rect, theme, id)
            }
            Some(Popup::Details(details)) => self.render_details(f, rect, theme, details),
            Some(Popup::Progress(progress)) => self.render_progress(f, rect, theme, progress),
            None => {}
        }
    }

    fn render_review(&self, f: &mut Frame, area: Rect, theme: &Theme, review: &Review) {
        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            format!(
                "Update {}? v{} -> v{}",
                review.id, review.from_version, review.to_version
            ),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ))];
        if !review.notice.is_empty() {
            lines.push(Line::from(Span::styled(
                review.notice.as_str(),
                Style::default().fg(theme.waiting),
            )));
        }
        if review.consent.is_some() {
            lines.push(Line::from(Span::styled(
                "This update expands what the plugin can do.",
                Style::default().fg(theme.dimmed),
            )));
        }
        lines.push(Line::from(""));

        // Changelog, shown for every update.
        push_changelog_lines(&mut lines, &review.changelog, theme);
        lines.push(Line::from(""));

        let Some(consent) = &review.consent else {
            let footer = vec![Line::from(Span::styled(
                "enter update · esc cancel · j/k scroll",
                Style::default().fg(theme.dimmed),
            ))];
            self.draw_popup(
                f,
                area,
                theme,
                PopupContent {
                    body: lines,
                    footer,
                    follow_tail: false,
                    title: " Update plugin ",
                },
            );
            return;
        };

        if !consent.added_capabilities.is_empty() {
            lines.push(Line::from(Span::styled(
                format!(
                    "New capabilities: {}",
                    consent.added_capabilities.join(", ")
                ),
                Style::default().fg(theme.waiting),
            )));
            lines.extend(capability_notes(&consent.added_capabilities, theme));
        }
        if !consent.removed_capabilities.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("Removed: {}", consent.removed_capabilities.join(", ")),
                Style::default().fg(theme.dimmed),
            )));
        }
        if let Some(change) = &consent.runtime_change {
            lines.push(Line::from(Span::styled(
                format!("Runtime: {change}"),
                Style::default().fg(theme.waiting),
            )));
        }
        if !consent.replaced_files.is_empty() {
            lines.push(Line::from(Span::styled(
                format!(
                    "Changed on disk, will be replaced from the source: {}",
                    consent.replaced_files.join(", ")
                ),
                Style::default().fg(theme.waiting),
            )));
        }
        if consent.trust_downgrade {
            lines.push(Line::from(Span::styled(
                "No longer a verified featured plugin (community trust).",
                Style::default().fg(theme.waiting),
            )));
        }
        if !consent.build_steps.is_empty() {
            lines.push(Line::from(Span::styled(
                "Build commands (run as you, unsandboxed):",
                Style::default().fg(theme.waiting),
            )));
            for step in &consent.build_steps {
                lines.push(Line::from(Span::styled(
                    format!("  $ {step}"),
                    Style::default().fg(theme.dimmed),
                )));
            }
        }
        if !consent.agent_integrations.is_empty() {
            lines.push(Line::from(Span::styled(
                "Agent declarations (commands run as you when launched):",
                Style::default().fg(theme.waiting),
            )));
            for agent in &consent.agent_integrations {
                for line in crate::plugin::agent_integration::consent_lines_with_report_eligibility(
                    &consent.id,
                    agent,
                    consent
                        .sandbox_report_tools
                        .as_ref()
                        .map(|tools| tools.contains(&agent.tool)),
                ) {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(theme.dimmed),
                    )));
                }
            }
        }
        lines.extend(ui_lines(&consent.ui, theme));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Approving trusts this plugin; workers, agent commands and build steps run without OS sandboxing.",
            Style::default().fg(theme.dimmed),
        )));
        let footer = vec![Line::from(Span::styled(
            "y approve · n decline · esc close · j/k scroll",
            Style::default().fg(theme.dimmed),
        ))];
        self.draw_popup(
            f,
            area,
            theme,
            PopupContent {
                body: lines,
                footer,
                follow_tail: false,
                title: " Approve update ",
            },
        );
    }

    fn render_install_consent(
        &self,
        f: &mut Frame,
        area: Rect,
        theme: &Theme,
        consent: &InstallConsent,
    ) {
        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            format!("Install {} v{}?", consent.id, consent.version),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ))];
        lines.push(Line::from(Span::styled(
            consent.notice.clone(),
            Style::default().fg(theme.dimmed),
        )));
        lines.push(Line::from(Span::styled(
            format!("Source: {} ({})", consent.source, consent.validation),
            Style::default().fg(theme.dimmed),
        )));
        if consent.unverified {
            lines.push(Line::from(Span::styled(
                "Unverified source: an explicit ref or the default branch.",
                Style::default().fg(theme.waiting),
            )));
        }
        lines.push(Line::from(""));
        if consent.capabilities.is_empty() {
            lines.push(Line::from(Span::styled(
                "No capabilities requested.",
                Style::default().fg(theme.dimmed),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "Capabilities:",
                Style::default().fg(theme.waiting),
            )));
            lines.extend(capability_lines(&consent.capabilities, theme));
        }
        if !consent.build_steps.is_empty() {
            lines.push(Line::from(Span::styled(
                "Build commands (run as you, unsandboxed):",
                Style::default().fg(theme.waiting),
            )));
            for step in &consent.build_steps {
                lines.push(Line::from(Span::styled(
                    format!("  $ {step}"),
                    Style::default().fg(theme.dimmed),
                )));
            }
        }
        lines.extend(ui_lines(&consent.ui, theme));
        if !consent.agent_integrations.is_empty() {
            lines.push(Line::from(Span::styled(
                "Agent declarations (commands run as you when launched):",
                Style::default().fg(theme.waiting),
            )));
            for agent in &consent.agent_integrations {
                for line in crate::plugin::agent_integration::consent_lines_with_report_eligibility(
                    &consent.id,
                    agent,
                    consent
                        .sandbox_report_tools
                        .as_ref()
                        .map(|tools| tools.contains(&agent.tool)),
                ) {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(theme.dimmed),
                    )));
                }
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Installing trusts this plugin; workers, agent commands and build steps run without OS sandboxing.",
            Style::default().fg(theme.dimmed),
        )));
        let footer = vec![Line::from(Span::styled(
            "y install · n cancel · j/k scroll",
            Style::default().fg(theme.dimmed),
        ))];
        self.draw_popup(
            f,
            area,
            theme,
            PopupContent {
                body: lines,
                footer,
                follow_tail: false,
                title: " Approve install ",
            },
        );
    }

    fn render_reapprove(
        &self,
        f: &mut Frame,
        area: Rect,
        theme: &Theme,
        consent: &ReapproveConsent,
    ) {
        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            format!("Re-approve {} v{}?", consent.id, consent.version),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ))];
        lines.push(Line::from(Span::styled(
            "Changed since the last approval; inactive until re-approved.",
            Style::default().fg(theme.dimmed),
        )));
        if !consent.changed_files.is_empty() {
            lines.push(Line::from(Span::styled(
                format!(
                    "Changed files it runs: {}",
                    consent.changed_files.join(", ")
                ),
                Style::default().fg(theme.waiting),
            )));
        }
        lines.push(Line::from(Span::styled(
            format!("Validation: {}", consent.validation),
            Style::default().fg(theme.dimmed),
        )));
        lines.push(Line::from(""));
        if consent.capabilities.is_empty() {
            lines.push(Line::from(Span::styled(
                "No capabilities requested.",
                Style::default().fg(theme.dimmed),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "Capabilities:",
                Style::default().fg(theme.waiting),
            )));
            lines.extend(capability_lines(&consent.capabilities, theme));
        }
        lines.extend(ui_lines(&consent.ui, theme));
        if !consent.agent_integrations.is_empty() {
            lines.push(Line::from(Span::styled(
                "Agent declarations (commands run as you when launched):",
                Style::default().fg(theme.waiting),
            )));
            for agent in &consent.agent_integrations {
                for line in crate::plugin::agent_integration::consent_lines_with_report_eligibility(
                    &consent.id,
                    agent,
                    consent
                        .sandbox_report_tools
                        .as_ref()
                        .map(|tools| tools.contains(&agent.tool)),
                ) {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(theme.dimmed),
                    )));
                }
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "No build steps run; this only re-grants the already-installed version.",
            Style::default().fg(theme.dimmed),
        )));
        let footer = vec![Line::from(Span::styled(
            "y approve · esc cancel · j/k scroll",
            Style::default().fg(theme.dimmed),
        ))];
        self.draw_popup(
            f,
            area,
            theme,
            PopupContent {
                body: lines,
                footer,
                follow_tail: false,
                title: " Approve plugin ",
            },
        );
    }

    fn render_confirm_uninstall(&self, f: &mut Frame, area: Rect, theme: &Theme, id: &str) {
        let lines: Vec<Line> = vec![
            Line::from(Span::styled(
                format!("Uninstall {id}?"),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Removes its files, configuration, and lockfile entry. Per-session plugin data is kept.",
                Style::default().fg(theme.dimmed),
            )),
        ];
        let footer = vec![Line::from(Span::styled(
            "y uninstall · esc cancel",
            Style::default().fg(theme.dimmed),
        ))];
        self.draw_popup(
            f,
            area,
            theme,
            PopupContent {
                body: lines,
                footer,
                follow_tail: false,
                title: " Uninstall plugin ",
            },
        );
    }

    fn render_details(&self, f: &mut Frame, area: Rect, theme: &Theme, details: &Details) {
        let view = &details.view;
        let state = if !view.enabled {
            "disabled"
        } else if view.needs_reapproval {
            "needs approval"
        } else {
            "enabled"
        };
        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            format!("{} v{} ({})", view.name, view.version, view.id),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ))];
        if !view.description.is_empty() {
            lines.push(Line::from(Span::styled(
                view.description.clone(),
                Style::default().fg(theme.dimmed),
            )));
        }
        lines.push(Line::from(Span::styled(
            format!("Validation: {} · State: {state}", view.validation),
            Style::default().fg(theme.dimmed),
        )));
        match &view.source {
            Some(source) => lines.push(Line::from(Span::styled(
                format!("Source: {source}"),
                Style::default().fg(theme.dimmed),
            ))),
            None => lines.push(Line::from(Span::styled(
                "Builtin plugin (compiled into aoe).",
                Style::default().fg(theme.dimmed),
            ))),
        }
        if let Some(dir) = &details.dir {
            lines.push(Line::from(Span::styled(
                format!("Install dir: {dir}"),
                Style::default().fg(theme.dimmed),
            )));
        }
        lines.push(Line::from(""));
        if view.capabilities.is_empty() {
            lines.push(Line::from(Span::styled(
                "No capabilities requested.",
                Style::default().fg(theme.dimmed),
            )));
        } else {
            let granted = if view.granted {
                "Capabilities (granted):"
            } else {
                "Capabilities (NOT granted):"
            };
            lines.push(Line::from(Span::styled(
                granted,
                Style::default().fg(if view.granted {
                    theme.running
                } else {
                    theme.waiting
                }),
            )));
            lines.extend(capability_lines(&view.capabilities, theme));
        }
        if !view.ui_contributions.is_empty() {
            lines.push(Line::from(Span::styled(
                "UI slots:",
                Style::default().fg(theme.dimmed),
            )));
            for u in &view.ui_contributions {
                lines.push(Line::from(Span::styled(
                    format!("  {} ({})", u.slot, u.id),
                    Style::default().fg(theme.text),
                )));
            }
        }
        if !details.commands.is_empty() {
            lines.push(Line::from(Span::styled(
                "Commands:",
                Style::default().fg(theme.dimmed),
            )));
            for command in &details.commands {
                lines.push(Line::from(Span::styled(
                    format!("  {command}"),
                    Style::default().fg(theme.text),
                )));
            }
        }
        if !details.keybinds.is_empty() {
            lines.push(Line::from(Span::styled(
                "Keybinds:",
                Style::default().fg(theme.dimmed),
            )));
            for keybind in &details.keybinds {
                lines.push(Line::from(Span::styled(
                    format!("  {keybind}"),
                    Style::default().fg(theme.text),
                )));
            }
        }
        match &details.runtime {
            Some(runtime) => lines.push(Line::from(Span::styled(
                format!("Runtime: {runtime}"),
                Style::default().fg(theme.dimmed),
            ))),
            None => lines.push(Line::from(Span::styled(
                "Runtime: none (no worker).",
                Style::default().fg(theme.dimmed),
            ))),
        }
        if !details.settings.is_empty() {
            lines.push(Line::from(Span::styled(
                "Settings:",
                Style::default().fg(theme.dimmed),
            )));
            for setting in &details.settings {
                lines.push(Line::from(Span::styled(
                    format!("  {setting}"),
                    Style::default().fg(theme.text),
                )));
            }
        }
        let footer = vec![Line::from(Span::styled(
            "j/k scroll · esc close",
            Style::default().fg(theme.dimmed),
        ))];
        self.draw_popup(
            f,
            area,
            theme,
            PopupContent {
                body: lines,
                footer,
                follow_tail: false,
                title: " Plugin details ",
            },
        );
    }

    fn render_progress(&self, f: &mut Frame, area: Rect, theme: &Theme, progress: &Progress) {
        let mut lines: Vec<Line> = Vec::new();
        if let Some(id) = &progress.daemon_job {
            lines.push(Line::from(format!(
                "Accepted job {id}; `env -u AOE_DAEMON_URL aoe plugin job {id}`"
            )));
        }
        let log_style = Style::default().fg(theme.dimmed);
        if let Some(log) = &progress.daemon_log {
            for line in log.tail.lines() {
                lines.push(Line::from(Span::styled(line, log_style)));
            }
        } else if progress.daemon_job.is_none() {
            for line in read_log_tail(&progress.log_path, PROGRESS_TAIL_LINES) {
                lines.push(Line::from(Span::styled(line, log_style)));
            }
        }
        // Pinned, so a long log tail cannot push them off screen.
        let mut footer: Vec<Line> = Vec::new();
        match &progress.done {
            None => {
                footer.push(Line::from(Span::styled(
                    "Working…",
                    Style::default().fg(theme.waiting),
                )));
                footer.push(Line::from(Span::styled(
                    if progress.daemon_job.is_some() {
                        if progress.log_path.as_os_str().is_empty() {
                            "esc hide (keeps running) · log path unavailable from this Daemon"
                                .to_owned()
                        } else {
                            format!(
                                "esc hide (keeps running) · log on Daemon host: {}",
                                progress.log_path.display()
                            )
                        }
                    } else {
                        format!(
                            "esc hide (keeps running) · log: {}",
                            progress.log_path.display()
                        )
                    },
                    Style::default().fg(theme.dimmed),
                )));
            }
            Some(Ok(message)) => {
                footer.push(Line::from(Span::styled(
                    message.clone(),
                    Style::default().fg(theme.running),
                )));
                if progress.daemon_job.is_some() && !progress.log_path.as_os_str().is_empty() {
                    footer.push(Line::from(Span::styled(
                        format!("Full log on Daemon host: {}", progress.log_path.display()),
                        Style::default().fg(theme.dimmed),
                    )));
                }
                footer.push(Line::from(Span::styled(
                    "esc close",
                    Style::default().fg(theme.dimmed),
                )));
            }
            Some(Err(message)) => {
                footer.push(Line::from(Span::styled(
                    message.clone(),
                    Style::default().fg(theme.error),
                )));
                footer.push(Line::from(Span::styled(
                    if progress.daemon_job.is_some() {
                        if progress.log_path.as_os_str().is_empty() {
                            "Full log path unavailable; resume job observation on the Daemon host."
                                .to_owned()
                        } else {
                            format!("Full log on Daemon host: {}", progress.log_path.display())
                        }
                    } else {
                        format!("Full log: {}", progress.log_path.display())
                    },
                    Style::default().fg(theme.dimmed),
                )));
                footer.push(Line::from(Span::styled(
                    "esc close",
                    Style::default().fg(theme.dimmed),
                )));
            }
        }
        // Follow the newest rows while it runs, unless the user scrolled away.
        let follow = progress.done.is_none() && !self.popup_user_scrolled;
        self.draw_popup(
            f,
            area,
            theme,
            PopupContent {
                body: lines,
                footer,
                follow_tail: follow,
                title: &progress.title,
            },
        );
    }

    /// Draw a scrollable body above a pinned footer, both word-wrapped, in a
    /// clamped centered sub-rect. Sizing and the scroll bound count wrapped
    /// rows, so the footer stays on screen and every body row is reachable.
    fn draw_popup(&self, f: &mut Frame, area: Rect, theme: &Theme, content: PopupContent) {
        let PopupContent {
            body,
            footer,
            follow_tail,
            title,
        } = content;
        // A tiny terminal can be smaller than the preferred size, and a max
        // below the min panics.
        if area.width == 0 || area.height == 0 {
            return;
        }
        let width = area.width.clamp(1, 72);
        let block = Block::default()
            .title(title.to_string())
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .padding(Padding::horizontal(1));
        let text_width = block.inner(Rect { width, ..area }).width.max(1);
        // ratatui's word wrap drops spaces at a row boundary even with
        // `trim: false`, which would change a quoted value the user is
        // approving. Pre-wrap by column so every character is drawn.
        let body: Vec<Line> = body
            .into_iter()
            .flat_map(|line| split_line_by_width(line, text_width))
            .collect();
        let body_rows = u16::try_from(body.len()).unwrap_or(u16::MAX);
        // The footer is pinned in full but never starves the body.
        let footer_rows =
            wrapped_rows_total(&footer, text_width).min((area.height.saturating_sub(2) / 2).max(1));
        let height = body_rows
            .saturating_add(footer_rows)
            .saturating_add(2)
            .clamp(1, area.height);
        let rect = centered_rect(area, width, height);
        f.render_widget(Clear, rect);
        // The popup owns the keyboard, so only its own hints are clickable.
        self.mouse.borrow_mut().clear_hints();
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let footer_rows = if footer.is_empty() {
            0
        } else {
            footer_rows.min(inner.height)
        };
        let body_height = inner.height.saturating_sub(footer_rows);
        let max_scroll = body_rows.saturating_sub(body_height);
        // A following popup pins to the newest rows, and writing that back
        // means a later `k` scrolls up from the bottom.
        if follow_tail {
            self.popup_scroll.set(max_scroll);
        }
        if self.popup_scroll.get() > max_scroll {
            self.popup_scroll.set(max_scroll);
        }
        if body_height > 0 {
            let body_area = Rect {
                height: body_height,
                ..inner
            };
            let body = Paragraph::new(body).scroll((self.popup_scroll.get(), 0));
            f.render_widget(body, body_area);
        }
        if footer_rows > 0 {
            let footer_area = Rect {
                y: inner.y + body_height,
                height: footer_rows,
                ..inner
            };
            f.render_widget(
                Paragraph::new(footer).wrap(Wrap { trim: true }),
                footer_area,
            );
            self.mouse
                .borrow_mut()
                .record_hints(f.buffer_mut(), footer_area);
        }
    }

    fn render_browse(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let cache_message = match (&self.mode, &self.initial_update_cache) {
            (Mode::Browse, InitialUpdateCache::NotRequested | InitialUpdateCache::Reading(_)) => {
                Some(("Loading cached plugin updates…", theme.waiting))
            }
            (Mode::Browse, InitialUpdateCache::Unavailable(message)) => {
                Some((*message, theme.error))
            }
            _ => None,
        };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3),
                Constraint::Length(
                    if self.load_errors.is_empty() && self.check_errors.is_empty() {
                        0
                    } else {
                        3
                    },
                ),
                // The settings screen shows the key hints in its own footer.
                Constraint::Length(if self.embedded && self.shows_hints() {
                    0
                } else {
                    2
                }),
                Constraint::Length(if cache_message.is_some() { 2 } else { 0 }),
            ])
            .split(area);

        if self.mode == Mode::Discover {
            self.render_discover_list(f, chunks[0], theme);
            self.render_footer(f, chunks[2], theme);
            return;
        }

        let items: Vec<ListItem> = self
            .rows
            .iter()
            .map(|row| {
                let state = if !row.enabled {
                    ("disabled", theme.dimmed)
                } else if row.needs_reapproval {
                    // Waiting on re-approval, not failed.
                    ("needs approval", theme.waiting)
                } else {
                    ("enabled", theme.running)
                };
                let mut spans = vec![
                    Span::styled(
                        format!("{:<28}", format!("{} v{}", row.name, row.version)),
                        Style::default().fg(theme.text),
                    ),
                    Span::styled(
                        format!("{:<10}", row.validation),
                        Style::default().fg(if row.validation == "dev" {
                            theme.waiting
                        } else {
                            theme.dimmed
                        }),
                    ),
                    Span::styled(format!("{:<14}", state.0), Style::default().fg(state.1)),
                ];
                // Mark a row whose last `c` check found a newer version.
                if self.updates.get(&row.id).is_some_and(|u| u.needs_update) {
                    spans.push(Span::styled("update! ", Style::default().fg(theme.accent)));
                }
                // Distinct slot names only; ids are in the details popup.
                if !row.ui_contributions.is_empty() {
                    let mut slots: Vec<&str> = Vec::new();
                    for u in &row.ui_contributions {
                        if !slots.contains(&u.slot.as_str()) {
                            slots.push(u.slot.as_str());
                        }
                    }
                    spans.push(Span::styled(
                        format!("ui: {}", slots.join(", ")),
                        Style::default().fg(theme.dimmed),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(theme.selection)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        let mut state = ListState::default();
        state.select(if self.rows.is_empty() {
            None
        } else {
            Some(self.selected)
        });
        f.render_stateful_widget(list, chunks[0], &mut state);
        self.record_list(chunks[0], state.offset());

        if !self.load_errors.is_empty() || !self.check_errors.is_empty() {
            let errors = Paragraph::new(
                self.load_errors
                    .iter()
                    .chain(&self.check_errors)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("; "),
            )
            .style(Style::default().fg(theme.error))
            .wrap(Wrap { trim: true });
            f.render_widget(errors, chunks[1]);
        }

        self.render_footer(f, chunks[2], theme);
        if let Some((message, color)) = cache_message {
            f.render_widget(
                Paragraph::new(message)
                    .style(Style::default().fg(color))
                    .wrap(Wrap { trim: true }),
                chunks[3],
            );
        }
    }

    fn render_discover_list(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let show_query = self.query_editing || !self.discover_query.is_empty();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(if show_query { 1 } else { 0 }),
                Constraint::Min(1),
            ])
            .split(area);
        if show_query {
            let (text, color) = if self.query_editing {
                (format!("Search: {}▌", self.discover_query), theme.accent)
            } else {
                (format!("Search: {}", self.discover_query), theme.dimmed)
            };
            f.render_widget(
                Paragraph::new(text).style(Style::default().fg(color)),
                chunks[0],
            );
        }
        let list_area = chunks[1];
        if self.discover_rows.is_empty() {
            let empty = Paragraph::new("No plugins found on the aoe-plugin topic.")
                .style(Style::default().fg(theme.dimmed));
            f.render_widget(empty, list_area);
            return;
        }
        let items: Vec<ListItem> = self
            .discover_rows
            .iter()
            .map(|r| {
                let mut spans = vec![
                    Span::styled(
                        format!("{:<10}", r.badge.as_str()),
                        Style::default().fg(theme.accent),
                    ),
                    Span::styled(
                        format!("{:<6}", format!("★{}", r.stars)),
                        Style::default().fg(theme.dimmed),
                    ),
                    Span::styled(format!("{:<30}", r.slug), Style::default().fg(theme.text)),
                ];
                spans.push(Span::styled(
                    format!("{:<14}", if r.suggestions { "✦ Suggestions" } else { "" }),
                    Style::default().fg(theme.accent),
                ));
                spans.push(Span::styled(
                    r.description.clone().unwrap_or_default(),
                    Style::default().fg(theme.dimmed),
                ));
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(theme.selection)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        let mut state = ListState::default();
        state.select(Some(self.discover_selected));
        f.render_stateful_widget(list, list_area, &mut state);
        self.record_list(list_area, state.offset());
    }

    fn record_list(&self, area: Rect, offset: usize) {
        self.mouse.borrow_mut().record_list(area, offset);
    }

    /// A running task or a message takes the hints' place.
    fn shows_hints(&self) -> bool {
        self.loading.is_none() && self.error.is_none() && self.info.is_none()
    }

    /// The keys that act now, each as "key action".
    pub fn key_hints(&self) -> Vec<&'static str> {
        // A popup draws its own.
        if self.embedded && self.popup.is_some() {
            return Vec::new();
        }
        if self.mode == Mode::Discover {
            return if self.query_editing {
                vec!["type query", "enter search", "esc cancel"]
            } else {
                vec!["enter install", "/ search", "d re-search", "esc back"]
            };
        }
        let mut hints = if self.embedded {
            vec!["enter open", "space toggle", "i details"]
        } else {
            vec!["space toggle", "enter details"]
        };
        // Update / approve / uninstall only apply to some rows.
        if let Some(row) = self.rows.get(self.selected) {
            if self.updates.get(&row.id).is_some_and(|u| u.needs_update) {
                hints.push("u update");
            }
            if row.needs_reapproval {
                hints.push("a approve");
            }
            if !row.builtin {
                hints.push("x uninstall");
            }
        }
        hints.extend(["d discover", "c updates", "r refresh"]);
        hints.push(if self.embedded {
            "esc back"
        } else {
            "esc close"
        });
        hints
    }

    fn render_footer(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let showing_hints = self.shows_hints();
        let (text, color) = if let Some(loading) = self.loading {
            (loading.to_string(), theme.waiting)
        } else if let Some(e) = self.error.as_deref() {
            (e.to_string(), theme.error)
        } else if let Some(i) = self.info.as_deref() {
            (i.to_string(), theme.running)
        } else {
            (self.key_hints().join(" · "), theme.dimmed)
        };
        let footer = Paragraph::new(text)
            .style(Style::default().fg(color))
            .wrap(Wrap { trim: true });
        f.render_widget(footer, area);
        if showing_hints {
            self.mouse.borrow_mut().record_hints(f.buffer_mut(), area);
        }
    }
}

#[cfg(test)]
mod cached_updates_tests {
    use super::*;
    use crate::server::test_support::{
        build_router_for_test, build_test_app_state_with_policy_configured,
        serve_owner_router_for_test,
    };
    use crate::session::test_support::{isolate_app_dir, EnvGuard};
    use crate::tui::dialogs::test_render::{draw, find};
    use std::time::Duration;

    async fn seed_cached_update() -> tempfile::TempDir {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = 'acme.demo'\nname = 'Demo'\nversion = '1.0.0'\napi_version = 2\n",
        )
        .unwrap();
        crate::plugin::install::install(source.path().to_str().unwrap(), true, false)
            .await
            .unwrap();
        std::fs::write(source.path().join("changed"), "new").unwrap();
        let (updates, saved) = crate::plugin::update_check::check_now(
            &tokio_util::sync::CancellationToken::new(),
            true,
        )
        .await
        .unwrap();
        assert!(
            saved
                && updates
                    .iter()
                    .any(|u| u.id == "acme.demo" && u.needs_update)
        );
        source
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn manager_only_shows_cached_updates_accepted_by_the_local_daemon() {
        let _home = isolate_app_dir();
        let _override = EnvGuard::set(&[("AOE_DAEMON_URL", "http://127.0.0.1:0")]);
        let _source = seed_cached_update().await;
        let socket = crate::daemon::host_transport::local_socket_path().unwrap();
        for (cityhall, message) in [
            (Some(false), None),
            (Some(true), Some("CityHall mode")),
            (None, Some("Could not load cached plugin updates")),
        ] {
            let server = if let Some(cityhall) = cityhall {
                let state = build_test_app_state_with_policy_configured(
                    Vec::new(),
                    vec!["localhost".into()],
                    Vec::new(),
                    None,
                    |state| state.cityhall_mode = cityhall,
                );
                Some(serve_owner_router_for_test(&socket, build_router_for_test(state)).await)
            } else {
                None
            };
            for mut dialog in [PluginManagerDialog::new(), PluginManagerDialog::embedded()] {
                assert!(dialog.updates.is_empty());
                dialog.tick();
                assert!(dialog.pending.is_none());
                tokio::time::timeout(Duration::from_secs(8), async {
                    while !dialog.tick() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("cached read must finish");
                if let Some(message) = message {
                    assert!(dialog.updates.is_empty());
                    let buffer = draw(80, 20, |f, theme| {
                        if dialog.embedded {
                            dialog.render_inline(f, f.area(), theme, true);
                        } else {
                            dialog.render(f, f.area(), theme);
                        }
                    });
                    find(&buffer, message);
                } else {
                    assert!(
                        matches!(dialog.initial_update_cache, InitialUpdateCache::Done),
                        "cache read should succeed on a writable Daemon"
                    );
                    assert!(dialog.updates["acme.demo"].needs_update);
                    dialog.reload();
                    assert!(dialog.updates.is_empty());
                    assert!(matches!(
                        dialog.initial_update_cache,
                        InitialUpdateCache::NotRequested
                    ));
                }
            }
            if let Some(server) = server {
                server.abort();
                assert!(server.await.unwrap_err().is_cancelled());
            }
        }
        assert!(!socket.exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn starting_a_manual_check_discards_the_queued_initial_cache() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        let (tx, rx) = oneshot::channel();
        dialog.initial_update_cache = InitialUpdateCache::Reading(rx);
        tx.send(Err(HttpError::PluginUpdatesCityhall)).unwrap();

        // This current-thread runtime has not polled the spawned request yet.
        dialog.start_update_check();
        let (tx, rx) = oneshot::channel();
        dialog.pending = Some(Pending::Updates(rx));
        dialog.handle_key(KeyEvent::new(
            KeyCode::Char('r'),
            crossterm::event::KeyModifiers::NONE,
        ));
        tx.send(Ok(CheckedUpdates {
            statuses: Vec::new(),
            saved: false,
            shared: None,
        }))
        .unwrap();
        dialog.tick();

        assert!(matches!(
            dialog.initial_update_cache,
            InitialUpdateCache::Done
        ));
        assert_eq!(
            dialog.info.as_deref(),
            Some("No external plugins installed.")
        );
    }

    fn known_update() -> UpdateStatus {
        UpdateStatus {
            id: "acme.demo".into(),
            source: "gh:acme/demo".into(),
            installation_id: Some("installation-a".into()),
            checked_at: None,
            current: "1.0.0".into(),
            available: Some("1.1.0".into()),
            needs_update: true,
            error: None,
        }
    }

    fn unbound_row(id: &str) -> crate::plugin::PluginView {
        crate::plugin::PluginView {
            id: id.into(),
            name: id.into(),
            version: "1.0.0".into(),
            description: String::new(),
            icon: None,
            icon_asset_url: None,
            enabled: true,
            builtin: false,
            validation: "valid".into(),
            source: Some("gh:acme/demo".into()),
            capabilities: Vec::new(),
            ui_contributions: Vec::new(),
            granted: true,
            needs_reapproval: false,
            revision: None,
            installation_id: None,
        }
    }

    #[test]
    fn mixed_update_results_only_report_verdicts_for_bound_plugins() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        dialog.rows.push(unbound_row("acme.unbound"));
        dialog.installations.insert(
            "acme.demo".into(),
            ("gh:acme/demo".into(), "installation-a".into()),
        );
        let skipped = vec![
            UpdateStatus {
                id: "acme.unlisted".into(),
                ..known_update()
            },
            UpdateStatus {
                id: "acme.unlisted-error".into(),
                installation_id: None,
                error: Some("no lockfile entry for acme.unlisted-error".into()),
                ..known_update()
            },
            UpdateStatus {
                id: "acme.unbound".into(),
                ..known_update()
            },
        ];
        let mut mixed = skipped.clone();
        mixed.push(known_update());
        dialog.finish_update_check(CheckedUpdates {
            statuses: mixed.clone(),
            saved: true,
            shared: Some(Ok(mixed)),
        });
        assert_eq!(
            dialog.info.as_deref(),
            Some("1 plugin(s) have updates available.")
        );
        assert!(dialog.check_errors.is_empty());
        assert_eq!(dialog.updates.len(), 1);
        assert!(dialog.updates["acme.demo"].needs_update);

        dialog.finish_update_check(CheckedUpdates {
            statuses: skipped.clone(),
            saved: true,
            shared: Some(Ok(skipped.clone())),
        });
        assert!(dialog.updates.is_empty());
        assert!(dialog.check_errors.is_empty());
        assert_eq!(
            dialog.info.as_deref(),
            Some("No update results for the listed plugins.")
        );

        let mut replaced = skipped;
        replaced.push(UpdateStatus {
            installation_id: Some("installation-b".into()),
            ..known_update()
        });
        dialog.finish_update_check(CheckedUpdates {
            statuses: replaced,
            saved: false,
            shared: None,
        });
        assert!(dialog.updates.is_empty());
        assert!(dialog
            .info
            .as_deref()
            .unwrap()
            .starts_with("Plugins changed"));
    }

    #[test]
    fn a_failed_check_keeps_only_the_same_installations_known_badge() {
        let _home = isolate_app_dir();
        for (installation, source, keep) in [
            ("installation-a", "gh:acme/demo", true),
            ("installation-b", "gh:acme/demo", false),
            ("installation-a", "gh:acme/other", false),
        ] {
            let mut dialog = PluginManagerDialog::new();
            dialog
                .installations
                .insert("acme.demo".into(), (source.into(), installation.into()));
            dialog.updates.insert("acme.demo".into(), known_update());
            let (tx, rx) = oneshot::channel();
            dialog.pending = Some(Pending::Updates(rx));
            let failed = UpdateStatus {
                source: source.into(),
                installation_id: Some(installation.into()),
                available: None,
                needs_update: false,
                error: Some("offline".into()),
                ..known_update()
            };
            assert!(tx
                .send(Ok(CheckedUpdates {
                    statuses: vec![failed],
                    saved: false,
                    shared: None,
                }))
                .is_ok());

            dialog.tick();

            assert_eq!(dialog.updates["acme.demo"].needs_update, keep);
            assert_eq!(
                dialog.updates["acme.demo"].error.as_deref(),
                Some("offline")
            );
        }
    }

    #[tokio::test]
    async fn failed_unsaved_check_recovers_known_badge_while_initial_read_is_pending() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        dialog.installations.insert(
            "acme.demo".into(),
            ("gh:acme/demo".into(), "installation-a".into()),
        );
        let (initial, rx) = oneshot::channel();
        dialog.initial_update_cache = InitialUpdateCache::Reading(rx);
        dialog.start_update_check();
        assert!(initial.send(Ok(vec![known_update()])).is_err());
        let (tx, rx) = oneshot::channel();
        dialog.pending = Some(Pending::Updates(rx));
        tx.send(Ok(CheckedUpdates {
            statuses: vec![UpdateStatus {
                available: None,
                needs_update: false,
                error: Some("offline".into()),
                ..known_update()
            }],
            saved: false,
            shared: Some(Ok(vec![known_update()])),
        }))
        .unwrap();

        dialog.tick();

        assert!(dialog.updates["acme.demo"].needs_update);
        assert_eq!(
            dialog.updates["acme.demo"].error.as_deref(),
            Some("offline")
        );
        assert_eq!(dialog.check_errors.len(), 1);
    }

    #[test]
    fn saved_check_uses_newer_shared_verdicts_and_absence_without_manual_resurrection() {
        let _home = isolate_app_dir();
        for (manual, shared) in [
            (vec![known_update()], Vec::new()),
            (
                vec![known_update()],
                vec![UpdateStatus {
                    available: None,
                    needs_update: false,
                    ..known_update()
                }],
            ),
            (Vec::new(), vec![known_update()]),
            (
                vec![known_update()],
                vec![UpdateStatus {
                    available: None,
                    needs_update: false,
                    error: Some("concurrent failure".into()),
                    ..known_update()
                }],
            ),
        ] {
            let mut dialog = PluginManagerDialog::new();
            dialog.installations.insert(
                "acme.demo".into(),
                ("gh:acme/demo".into(), "installation-a".into()),
            );
            dialog.updates.insert("acme.demo".into(), known_update());
            dialog.unsaved_updates.insert("acme.demo".into());
            let expected = shared.first().map(|status| status.needs_update);
            let unconfirmed = !manual.is_empty() && shared.is_empty();
            let shared_failed = shared.iter().any(|status| status.error.is_some());
            dialog.finish_update_check(CheckedUpdates {
                statuses: manual,
                saved: true,
                shared: Some(Ok(shared)),
            });
            assert_eq!(
                dialog.updates.get("acme.demo").map(|s| s.needs_update),
                expected
            );
            assert!(dialog.unsaved_updates.is_empty());
            if unconfirmed {
                assert!(dialog
                    .info
                    .as_deref()
                    .unwrap()
                    .contains("Could not confirm"));
            }
            if shared_failed {
                assert!(dialog.info.as_deref().unwrap().contains("1 check error"));
                assert!(dialog.check_errors[0].contains("Update check failed"));
            }
        }
    }

    #[test]
    fn saved_check_with_unavailable_shared_results_does_not_claim_success() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        dialog.installations.insert(
            "acme.demo".into(),
            ("gh:acme/demo".into(), "installation-a".into()),
        );
        dialog.updates.insert("acme.demo".into(), known_update());
        dialog.unsaved_updates.insert("acme.demo".into());
        dialog.finish_update_check(CheckedUpdates {
            statuses: vec![UpdateStatus {
                available: None,
                needs_update: false,
                ..known_update()
            }],
            saved: true,
            shared: Some(Err(HttpError::Unauthorized)),
        });
        assert!(dialog.updates.is_empty());
        assert!(dialog.unsaved_updates.is_empty());
        assert!(dialog
            .info
            .as_deref()
            .unwrap()
            .contains("Could not confirm"));
        let buffer = draw(100, 20, |f, theme| dialog.render(f, f.area(), theme));
        find(&buffer, "Could not reload shared plugin updates");
    }

    #[test]
    fn unsaved_check_of_replacement_removes_the_previous_installations_badge() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        dialog.installations.insert(
            "acme.demo".into(),
            ("gh:acme/demo".into(), "installation-a".into()),
        );
        dialog.updates.insert("acme.demo".into(), known_update());
        dialog.finish_update_check(CheckedUpdates {
            statuses: vec![UpdateStatus {
                installation_id: Some("installation-b".into()),
                ..known_update()
            }],
            saved: false,
            shared: None,
        });
        assert!(dialog.updates.is_empty());
        assert!(dialog.info.as_deref().unwrap().contains("Plugins changed"));
    }

    #[test]
    fn successful_unsaved_verdict_survives_failed_checks_with_stale_shared_results() {
        let _home = isolate_app_dir();
        let at = crate::time::Timestamp::parse_rfc3339("2026-12-30T12:00:00Z").unwrap();
        // Equal instants with different offsets must compare as timestamps.
        let equal = crate::time::Timestamp::parse_rfc3339("2026-12-30T13:00:00+01:00").unwrap();
        for saved in [false, true] {
            for needs_update in [false, true] {
                for (known_at, shared_at, keep_unsaved) in [
                    (Some(at), Some(at - crate::time::Duration::seconds(1)), true),
                    (Some(at), Some(equal), false),
                    (
                        Some(at),
                        Some(at + crate::time::Duration::seconds(1)),
                        false,
                    ),
                    (None, None, !saved),
                    (Some(at), None, !saved),
                    (None, Some(at), !saved),
                ] {
                    let mut dialog = PluginManagerDialog::new();
                    dialog.installations.insert(
                        "acme.demo".into(),
                        ("gh:acme/demo".into(), "installation-a".into()),
                    );
                    dialog.finish_update_check(CheckedUpdates {
                        statuses: vec![UpdateStatus {
                            checked_at: known_at,
                            needs_update,
                            available: needs_update.then(|| "1.1.0".into()),
                            ..known_update()
                        }],
                        saved: false,
                        shared: Some(Ok(vec![UpdateStatus {
                            checked_at: Some(at - crate::time::Duration::hours(1)),
                            needs_update: !needs_update,
                            available: (!needs_update).then(|| "1.1.0".into()),
                            ..known_update()
                        }])),
                    });
                    assert_eq!(dialog.updates["acme.demo"].needs_update, needs_update);
                    let shared = UpdateStatus {
                        checked_at: shared_at,
                        needs_update: !needs_update,
                        available: (!needs_update).then(|| "1.1.0".into()),
                        ..known_update()
                    };
                    for _ in 0..2 {
                        dialog.finish_update_check(CheckedUpdates {
                            statuses: vec![UpdateStatus {
                                checked_at: Some(at + crate::time::Duration::hours(1)),
                                available: None,
                                needs_update: false,
                                error: Some("offline".into()),
                                ..known_update()
                            }],
                            saved,
                            shared: Some(Ok(vec![shared.clone()])),
                        });
                        let retained = &dialog.updates["acme.demo"];
                        assert_eq!(
                            retained.needs_update,
                            if keep_unsaved {
                                needs_update
                            } else {
                                !needs_update
                            }
                        );
                        assert_eq!(retained.error.as_deref(), Some("offline"));
                        assert_eq!(
                            retained.checked_at,
                            if keep_unsaved { known_at } else { shared_at }
                        );
                        assert_eq!(dialog.unsaved_updates.contains("acme.demo"), keep_unsaved);
                        assert_eq!(dialog.check_errors.len(), 1);
                        assert!(dialog.check_errors[0].contains("Update check failed"));
                        assert!(dialog.info.as_deref().unwrap().contains("1 check error(s)"));
                    }
                }
            }
        }
    }

    #[test]
    fn saved_failure_with_empty_shared_cache_keeps_unsaved_verdict() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        let known = UpdateStatus {
            checked_at: Some(
                crate::time::Timestamp::parse_rfc3339("2026-12-30T12:00:00Z").unwrap(),
            ),
            ..known_update()
        };
        dialog.installations.insert(
            known.id.clone(),
            (known.source.clone(), known.installation_id.clone().unwrap()),
        );
        dialog.finish_update_check(CheckedUpdates {
            statuses: vec![known.clone()],
            saved: false,
            shared: Some(Ok(Vec::new())),
        });
        dialog.finish_update_check(CheckedUpdates {
            statuses: vec![UpdateStatus {
                checked_at: known
                    .checked_at
                    .map(|at| at + crate::time::Duration::hours(1)),
                available: None,
                needs_update: false,
                error: Some("offline".into()),
                ..known.clone()
            }],
            saved: true,
            shared: Some(Ok(Vec::new())),
        });

        let retained = &dialog.updates[&known.id];
        assert!(retained.needs_update);
        assert_eq!(retained.available, known.available);
        assert_eq!(retained.checked_at, known.checked_at);
        assert_eq!(retained.error.as_deref(), Some("offline"));
        assert!(dialog.unsaved_updates.contains(&known.id));
        assert_eq!(dialog.check_errors.len(), 1);
        assert!(dialog.check_errors[0].contains("Update check failed"));
        assert_eq!(
            dialog.info.as_deref(),
            Some("1 update(s) available, 1 check error(s).")
        );
    }

    #[test]
    fn mixed_unsaved_check_reports_only_failures_that_survive_reconciliation() {
        let _home = isolate_app_dir();
        let at = crate::time::Timestamp::parse_rfc3339("2026-12-30T12:00:00Z").unwrap();
        for (saved, shared_offset, cached_failure_is_current) in
            [(false, -1, false), (false, 1, true), (true, -1, true)]
        {
            let mut dialog = PluginManagerDialog::new();
            dialog.initial_update_cache = InitialUpdateCache::Done;
            for id in ["acme.demo", "acme.failed", "acme.omitted"] {
                let mut row = unbound_row(id);
                row.installation_id = Some("installation-a".into());
                dialog.rows.push(row);
                dialog
                    .installations
                    .insert(id.into(), ("gh:acme/demo".into(), "installation-a".into()));
            }
            let success = UpdateStatus {
                checked_at: Some(at),
                available: None,
                needs_update: false,
                ..known_update()
            };
            let cached_failure = UpdateStatus {
                checked_at: Some(at + crate::time::Duration::seconds(shared_offset)),
                error: Some("cached failure".into()),
                ..success.clone()
            };
            let mut shared = vec![cached_failure.clone()];
            if !saved {
                shared.push(UpdateStatus {
                    id: "acme.omitted".into(),
                    ..cached_failure
                });
            }
            let (tx, rx) = oneshot::channel();
            dialog.pending = Some(Pending::Updates(rx));
            tx.send(Ok(CheckedUpdates {
                statuses: vec![
                    success.clone(),
                    UpdateStatus {
                        id: "acme.failed".into(),
                        error: Some("offline".into()),
                        ..success
                    },
                ],
                saved,
                shared: Some(Ok(shared)),
            }))
            .unwrap();

            assert!(dialog.tick());

            let buffer = draw(100, 20, |f, theme| dialog.render(f, f.area(), theme));
            find(&buffer, "acme.failed: Update check failed");
            if cached_failure_is_current {
                find(&buffer, "0 update(s) available, 2 check error(s).");
                find(&buffer, "acme.demo: Update check failed");
            } else {
                find(&buffer, "0 update(s) available, 1 check error(s).");
                assert!(!dialog
                    .check_errors
                    .iter()
                    .any(|e| e.starts_with("acme.demo:")));
            }
            assert!(!dialog
                .check_errors
                .iter()
                .any(|e| e.starts_with("acme.omitted:")));
        }
    }

    #[test]
    fn completed_unsaved_check_retires_omitted_badges_but_keeps_explicit_failed_evidence() {
        let _home = isolate_app_dir();
        let at = crate::time::Timestamp::parse_rfc3339("2026-12-30T12:00:00Z").unwrap();
        for stale_shared in [false, true] {
            let mut dialog = PluginManagerDialog::new();
            dialog.initial_update_cache = InitialUpdateCache::Done;
            let statuses: Vec<_> = ["acme.demo", "acme.failed"]
                .into_iter()
                .map(|id| {
                    let mut row = unbound_row(id);
                    row.installation_id = Some("installation-a".into());
                    dialog.rows.push(row);
                    dialog
                        .installations
                        .insert(id.into(), ("gh:acme/demo".into(), "installation-a".into()));
                    UpdateStatus {
                        id: id.into(),
                        checked_at: Some(at),
                        ..known_update()
                    }
                })
                .collect();
            dialog.finish_update_check(CheckedUpdates {
                statuses: statuses.clone(),
                saved: false,
                shared: None,
            });
            let (tx, rx) = oneshot::channel();
            dialog.pending = Some(Pending::Updates(rx));
            tx.send(Ok(CheckedUpdates {
                // The first plugin was uninstalled externally. The second was
                // checked but failed, so it still has known update evidence.
                statuses: vec![UpdateStatus {
                    id: "acme.failed".into(),
                    checked_at: Some(at + crate::time::Duration::hours(1)),
                    available: None,
                    needs_update: false,
                    error: Some("offline".into()),
                    ..known_update()
                }],
                saved: false,
                shared: stale_shared.then(|| {
                    Ok(statuses
                        .into_iter()
                        .map(|status| UpdateStatus {
                            checked_at: Some(at - crate::time::Duration::hours(1)),
                            ..status
                        })
                        .collect())
                }),
            }))
            .unwrap();

            assert!(dialog.tick());

            assert!(!dialog.updates.contains_key("acme.demo"));
            assert!(!dialog.unsaved_updates.contains("acme.demo"));
            let retained = &dialog.updates["acme.failed"];
            assert!(retained.needs_update);
            assert_eq!(retained.checked_at, Some(at));
            assert_eq!(retained.error.as_deref(), Some("offline"));
            assert!(dialog.unsaved_updates.contains("acme.failed"));
            assert_eq!(dialog.check_errors.len(), 1);
            assert_eq!(
                dialog.info.as_deref(),
                Some("1 update(s) available, 1 check error(s).")
            );
            let buffer = draw(100, 20, |f, theme| dialog.render(f, f.area(), theme));
            find(&buffer, "1 update(s) available, 1 check error(s).");
            find(&buffer, "Update check failed");
            for (id, badge) in [("acme.demo", false), ("acme.failed", true)] {
                let rendered = (0..buffer.area.height)
                    .map(|y| {
                        (0..buffer.area.width)
                            .map(|x| buffer[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .find(|line| line.contains(&format!("{id} v1.0.0")))
                    .expect("installed row remains visible until refresh");
                assert_eq!(rendered.contains("update!"), badge);
            }
        }
    }

    #[test]
    fn failed_check_errors_remain_visible_when_shared_cache_cannot_bind_them() {
        let _home = isolate_app_dir();
        for (identity, error, expected, saved) in [
            (
                None,
                "no lockfile entry for acme.demo; reinstall to record one",
                "reinstall",
                false,
            ),
            (
                None,
                "no lockfile entry for acme.demo; reinstall to record one",
                "reinstall",
                true,
            ),
            (
                Some("installation-a".into()),
                "private raw cause",
                "Update check failed",
                true,
            ),
        ] {
            let mut dialog = PluginManagerDialog::new();
            if identity.is_some() {
                dialog.installations.insert(
                    "acme.demo".into(),
                    ("gh:acme/demo".into(), "installation-a".into()),
                );
                dialog.updates.insert("acme.demo".into(), known_update());
            } else {
                dialog.rows.push(unbound_row("acme.demo"));
            }
            dialog.finish_update_check(CheckedUpdates {
                statuses: vec![UpdateStatus {
                    installation_id: identity,
                    available: None,
                    needs_update: false,
                    error: Some(error.into()),
                    ..known_update()
                }],
                saved,
                shared: Some(Ok(Vec::new())),
            });
            assert!(dialog.updates.is_empty());
            assert!(!dialog
                .info
                .as_deref()
                .unwrap()
                .contains("Could not confirm"));
            let buffer = draw(100, 20, |f, theme| dialog.render(f, f.area(), theme));
            find(&buffer, expected);
            assert!(dialog
                .check_errors
                .iter()
                .all(|e| !e.contains("private raw cause")));
        }
    }

    #[test]
    fn cached_and_manual_checks_of_another_installation_do_not_badge_the_list() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        dialog.installations.insert(
            "acme.demo".into(),
            ("gh:acme/demo".into(), "installation-b".into()),
        );
        let (tx, rx) = oneshot::channel();
        dialog.initial_update_cache = InitialUpdateCache::Reading(rx);
        tx.send(Ok(vec![known_update()])).unwrap();
        dialog.tick();
        assert!(dialog.updates.is_empty());

        let (tx, rx) = oneshot::channel();
        dialog.pending = Some(Pending::Updates(rx));
        assert!(tx
            .send(Ok(CheckedUpdates {
                statuses: vec![known_update()],
                saved: false,
                shared: None,
            }))
            .is_ok());
        dialog.tick();
        assert!(dialog.updates.is_empty());
        assert!(dialog.info.as_deref().unwrap().contains("Plugins changed"));
    }

    #[test]
    fn a_lost_daemon_takes_the_badges_and_the_running_check_with_it() {
        let _home = isolate_app_dir();
        let mut dialog = PluginManagerDialog::new();
        dialog.updates.insert("acme.demo".into(), known_update());
        dialog.unsaved_updates.insert("acme.demo".into());
        let (late, rx) = oneshot::channel();
        dialog.pending = Some(Pending::Updates(rx));
        let (late_cache, rx) = oneshot::channel();
        dialog.initial_update_cache = InitialUpdateCache::Reading(rx);

        dialog.forget_updates();

        assert!(dialog.updates.is_empty() && dialog.pending.is_none());
        assert!(dialog.unsaved_updates.is_empty());
        assert!(late_cache.send(Ok(vec![known_update()])).is_err());
        assert!(late
            .send(Ok(CheckedUpdates {
                statuses: Vec::new(),
                saved: true,
                shared: Some(Ok(Vec::new())),
            }))
            .is_err());
        assert!(matches!(
            dialog.initial_update_cache,
            InitialUpdateCache::NotRequested
        ));
    }
}

#[cfg(test)]
mod popup_scroll_tests {
    use super::{PluginManagerDialog, PopupContent};
    use crate::tui::dialogs::test_render::{draw, find};
    use ratatui::buffer::Buffer;
    use ratatui::prelude::*;

    fn line(s: &str) -> Line<'static> {
        Line::from(s.to_string())
    }

    fn draw_scrolled_to_end(body: Vec<Line>, footer: Line) -> Buffer {
        let _home = crate::session::test_support::isolate_app_dir();
        let dialog = PluginManagerDialog::new();
        dialog.popup_scroll.set(u16::MAX);
        draw(72, 10, |f, theme| {
            dialog.draw_popup(
                f,
                f.area(),
                theme,
                PopupContent {
                    body,
                    footer: vec![footer],
                    follow_tail: false,
                    title: "Install",
                },
            )
        })
    }

    #[test]
    #[serial_test::serial]
    fn popup_shows_last_rows_of_lines_that_only_wrap_inside_the_padding() {
        let prefix = "abcd ".repeat(13);
        let sixty_nine_columns = line(&format!("{prefix}abcd"));
        let mut body = vec![sixty_nine_columns.clone(), sixty_nine_columns];
        body.extend((0..10).map(|i| line(&format!("row {i}"))));
        body.push(line("END OF BODY"));
        let buffer = draw_scrolled_to_end(body, line(&format!("{prefix}TAIL")));
        find(&buffer, "END OF BODY");
        find(&buffer, "TAIL");
    }

    #[test]
    #[serial_test::serial]
    fn popup_body_keeps_every_space_across_row_boundaries() {
        // Body text is 68 columns wide: x66 + 4 spaces + word, and a run of
        // spaces that fills a whole row.
        for value in [
            format!("{}    yyyy", "x".repeat(66)),
            format!("{}{}yy", "x".repeat(67), " ".repeat(70)),
        ] {
            let buffer = draw_scrolled_to_end(vec![line(&value)], line(""));
            let area = buffer.area;
            // Drop the border and padding columns and the border rows.
            let drawn: String = (1..area.height.saturating_sub(1))
                .flat_map(|y| (2..area.width - 2).map(move |x| (x, y)))
                .map(|(x, y)| buffer[(x, y)].symbol())
                .collect();
            assert!(
                drawn.contains(&value),
                "{drawn:?} lost spaces from {value:?}"
            );
        }
    }
}

#[cfg(test)]
mod mouse_tests {
    use super::*;
    use crate::tui::dialogs::test_render::{draw, find};

    #[tokio::test]
    #[serial_test::serial]
    async fn both_update_reviews_render_source_notice() {
        let _home = crate::session::test_support::isolate_app_dir();
        for expands_access in [false, true] {
            let mut dialog = PluginManagerDialog::new();
            let changelog = UpdateChangelog::unavailable("No changelog");
            let notice = "Unverified source: explicit reference may change.".to_owned();
            let preview = if expands_access {
                UpdatePreview::ConsentRequired {
                    consent: Box::new(UpdateConsent {
                        id: "acme.notice".into(),
                        from_version: "1.0.0".into(),
                        to_version: "2.0.0".into(),
                        notice_version: "2.0.0".into(),
                        notice_source: String::new(),
                        prior_capabilities: vec![],
                        new_capabilities: vec![],
                        added_capabilities: vec![],
                        removed_capabilities: vec![],
                        ui: vec![],
                        build_steps: vec![],
                        agent_integrations: vec![],
                        sandbox_report_tools: Some(vec![]),
                        sandbox_report_dir: crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER.into(),
                        runtime_change: None,
                        replaced_files: Vec::new(),
                        trust_downgrade: false,
                        fingerprint: "reviewed".into(),
                        stays_active_if_declined: true,
                        changelog,
                    }),
                    dismissed: false,
                    notice: notice.clone(),
                }
            } else {
                UpdatePreview::SafeUpdate {
                    to_version: "2.0.0".into(),
                    fingerprint: "reviewed".into(),
                    changelog,
                    notice: notice.clone(),
                }
            };
            let client = crate::acp::client::HttpClient::new(crate::daemon::local_unix_endpoint(
                PathBuf::from("/unused-preview-fixture"),
                None,
            ))
            .unwrap();
            let (tx, rx) = oneshot::channel();
            dialog.pending_plugin = Some("acme.notice".into());
            dialog.pending = Some(Pending::Preview(rx));
            assert!(tx.send(Ok((client, preview))).is_ok());
            assert!(dialog.tick());
            let buffer = draw(120, 40, |frame, theme| {
                dialog.render(frame, frame.area(), theme)
            });
            find(&buffer, &notice);
        }
    }

    #[test]
    #[serial_test::serial]
    fn install_refuses_when_previous_log_cannot_be_removed() {
        let _home = crate::session::test_support::isolate_app_dir();
        let log = tui_job_log("install", "acme.widget").unwrap();
        std::fs::create_dir_all(&log).unwrap();

        let mut dialog = PluginManagerDialog::new();
        dialog.open_popup(Popup::Install(Box::new(InstallConsent {
            id: "acme.widget".into(),
            version: "1.0.0".into(),
            source: "gh:acme/widget".into(),
            notice: String::new(),
            unverified: false,
            validation: "verified".into(),
            capabilities: Vec::new(),
            ui: Vec::new(),
            build_steps: Vec::new(),
            agent_integrations: Vec::new(),
            sandbox_report_tools: Some(Vec::new()),
            sandbox_report_dir: String::new(),
            fingerprint: "reviewed".into(),
        })));
        dialog.handle_key(KeyEvent::new(
            KeyCode::Char('y'),
            crossterm::event::KeyModifiers::NONE,
        ));

        let buffer = draw(120, 25, |frame, theme| {
            dialog.render(frame, frame.area(), theme)
        });
        find(&buffer, "Install did not start.");
        find(&buffer, "Move the old log aside and retry.");
        let rendered = crate::tui::dialogs::test_render::text(&buffer);
        assert!(!rendered.contains("os error"));
        assert!(!rendered.contains("tui-install-acme.widget.log"));
        assert!(dialog.pending.is_none(), "installation must not start");
        assert!(log.is_dir());
    }

    #[test]
    #[serial_test::serial]
    fn install_consent_discloses_plugin_agent_launch_command() {
        let mut dialog = PluginManagerDialog::new();
        dialog.open_popup(Popup::Install(Box::new(
            crate::plugin::install::InstallConsent {
                id: "acme.widget".into(),
                version: "1.0.0".into(),
                source: "gh:acme/widget".into(),
                notice: String::new(),
                unverified: false,
                validation: "verified".into(),
                capabilities: Vec::new(),
                ui: Vec::new(),
                build_steps: Vec::new(),
                agent_integrations: vec![
                    aoe_plugin_api::agent_integration::AgentIntegrationContribution {
                        tool: "session-helper".into(),
                        provider_versions: Vec::new(),
                        command: Some("TOKEN=local session-helper --flag".into()),
                        replies: false,
                        ..Default::default()
                    },
                ],
                sandbox_report_tools: Some(vec![]),
                sandbox_report_dir: crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER.into(),
                fingerprint: "fingerprint".into(),
            },
        )));
        let buffer = draw(100, 30, |f, theme| dialog.render(f, f.area(), theme));
        let _ = find(&buffer, "session-helper: TOKEN=local session-helper --flag");
        assert!(!crate::tui::dialogs::test_render::text(&buffer).contains("sandbox reports:"));
    }

    #[test]
    #[serial_test::serial]
    fn reapprove_consent_discloses_agent_launch_commands_without_raw_controls() {
        let mut dialog = PluginManagerDialog::new();
        dialog.open_popup(Popup::Reapprove(crate::plugin::install::ReapproveConsent {
            id: "acme.widget".into(),
            version: "1.0.0".into(),
            validation: "verified".into(),
            capabilities: Vec::new(),
            ui: Vec::new(),
            agent_integrations: vec![
                aoe_plugin_api::agent_integration::AgentIntegrationContribution {
                    tool: "session-helper".into(),
                    provider_versions: Vec::new(),
                    command: Some("x\u{1b}[2Jtail".into()),
                    replies: false,
                    ..Default::default()
                },
            ],
            sandbox_report_tools: Some(vec!["session-helper".into()]),
            fingerprint: "sha256:hash".into(),
            adapter_digests: Default::default(),
            changed_files: vec!["bin/worker".into()],
        }));
        let buffer = draw(100, 30, |f, theme| dialog.render(f, f.area(), theme));
        let _ = find(&buffer, "sandbox reports: /tmp/aoe-hooks/<session id>");
        // The command renders with visible escapes and its plain text intact,
        // not with a raw escape sequence the manifest could hide text behind.
        let _ = find(&buffer, "session-helper: x\\u{1b}[2Jtail");
    }
}

#[cfg(all(test, unix))]
mod daemon_update_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    async fn wait_file(path: &Path) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// It refuses the reload, so the approval must not pass for one that needs no restart.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_read_only_daemon_is_not_taken_for_an_absent_one() {
        use std::os::unix::fs::PermissionsExt;
        let _home = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir_in(std::fs::canonicalize("/tmp").unwrap()).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
            |state| state.read_only = true,
        );
        let socket = dir.path().join("daemon.sock");
        let server =
            crate::server::test_support::serve_local_plugin_fixture(state, &socket, Arc::default())
                .await;
        let endpoint = crate::daemon::local_unix_endpoint(socket, None);
        let answer = crate::plugin::install::restart_worker_at(endpoint, "acme.widget").await;
        server.abort();
        assert!(matches!(answer, LiveRestart::ReadOnlyDaemon), "{answer:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn daemon_update_survives_tui_runtime_shutdown_during_build_and_restart() {
        use futures_util::FutureExt;
        use std::os::unix::fs::PermissionsExt;
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let effects = tempfile::tempdir_in(std::fs::canonicalize("/tmp").unwrap()).unwrap();
        std::fs::set_permissions(effects.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let pid_file = effects.path().join("worker-pid");
        let receipt = effects.path().join("worker-receipt");
        let node = crate::plugin::write_fake_node(effects.path(), "node");
        let _node = crate::session::test_support::EnvGuard::set(&[("AOE_ACP_NODE", &node)]);
        let _endpoint = crate::session::test_support::EnvGuard::set(&[(
            "AOE_DAEMON_URL",
            "http://127.0.0.1:1",
        )]);
        let write_manifest = |version: &str, build: &str| {
            let command = serde_json::to_string(&[
                "sh", "-c",
                "printf '%s' $$ > \"$1\"; while IFS= read -r line; do printf '%s' \"$3\" > \"$2\"; done",
                "worker", pid_file.to_str().unwrap(), receipt.to_str().unwrap(), version,
            ]).unwrap();
            std::fs::write(source.path().join("aoe-plugin.toml"), format!(
                "id = \"acme.tui-job\"\nname = \"TUI job\"\nversion = \"{version}\"\napi_version = 2\ncapabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = {command}\nsystem = true\n{build}"
            )).unwrap();
        };
        write_manifest("1.0.0", "");
        crate::plugin::install::install(source.path().to_str().unwrap(), true, false)
            .await
            .unwrap();
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
            |state| {
                state.plugin_host = Some(
                    crate::plugin::host::PluginHost::new(
                        &crate::session::get_app_dir().unwrap(),
                        "default",
                        None,
                        state.runtime.work.clone(),
                    )
                    .unwrap(),
                );
            },
        );
        let host = state.plugin_host.as_ref().unwrap();
        host.reconcile(&crate::plugin::registry()).await;
        let socket = effects.path().join("daemon.sock");
        let submissions = Arc::new(AtomicUsize::new(0));
        let server = crate::server::test_support::serve_local_plugin_fixture(
            state.clone(),
            &socket,
            submissions.clone(),
        )
        .await;
        let client =
            crate::acp::client::HttpClient::new(crate::daemon::local_unix_endpoint(socket, None))
                .unwrap();
        let outcome = std::panic::AssertUnwindSafe(async {
            for (index, phase) in ["build", "restart"].into_iter().enumerate() {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        host.notify_worker("acme.tui-job", "fixture.ping", serde_json::json!({}))
                            .await;
                        if receipt.exists() {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let old_pid: u32 = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
                assert!(crate::process::worker::is_process_group_alive(old_pid));
                let ready = effects.path().join(format!("build-{index}-ready"));
                let release = effects.path().join(format!("build-{index}-release"));
                let build_command = serde_json::to_string(&[
                    "sh",
                    "-c",
                    "printf building; : > \"$1\"; while [ ! -f \"$2\" ]; do sleep 0.01; done",
                    "build",
                    ready.to_str().unwrap(),
                    release.to_str().unwrap(),
                ])
                .unwrap();
                let version = format!("{}.0.0", index + 2);
                write_manifest(
                    &version,
                    &format!("\n[[runtime.build]]\ncommand = {build_command}\n"),
                );
                let installed = crate::plugin::plugins_dir().unwrap().join("acme.tui-job");
                let mut restart_gate =
                    crate::plugin::fetch::test_gate::install(&installed, "restart");
                let (accepted_tx, accepted_rx) = oneshot::channel();
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                let (stopped_tx, stopped_rx) = oneshot::channel();
                let pinned = client.clone();
                let observer = std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(async move {
                        let mut dialog = PluginManagerDialog::new();
                        let (preview_tx, preview_rx) = oneshot::channel();
                        tokio::spawn(async move {
                            let result = pinned
                                .preview_plugin_update("acme.tui-job")
                                .await
                                .map(|preview| (pinned, preview))
                                .map_err(|error| error.to_string());
                            assert!(preview_tx.send(result).is_ok(), "preview receiver is live");
                        });
                        dialog.pending_plugin = Some("acme.tui-job".into());
                        dialog.pending = Some(Pending::Preview(preview_rx));
                        tokio::time::timeout(Duration::from_secs(5), async {
                            loop {
                                dialog.tick();
                                assert!(dialog.error.is_none(), "{:?}", dialog.error);
                                if matches!(dialog.popup, Some(Popup::Review(_))) {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        dialog.handle_key(KeyEvent::new(
                            KeyCode::Enter,
                            crossterm::event::KeyModifiers::NONE,
                        ));
                        loop {
                            dialog.tick();
                            if let Some(Popup::Progress(progress)) = &dialog.popup {
                                if let Some(job) = &progress.daemon_job {
                                    accepted_tx
                                        .send(job.clone())
                                        .expect("test awaits accepted job");
                                    break;
                                }
                                if let Some(Err(error)) = &progress.done {
                                    panic!("{error}");
                                }
                            }
                            tokio::task::yield_now().await;
                        }
                        // Hiding the popup must not cancel its accepted mutation.
                        dialog.popup = None;
                        shutdown_rx.await.expect("test requests observer shutdown");
                        let finished = dialog.observation_finished.take().unwrap();
                        drop(dialog);
                        tokio::time::timeout(Duration::from_secs(5), finished)
                            .await
                            .unwrap()
                            .unwrap();
                    });
                    drop(runtime);
                    stopped_tx.send(()).expect("test awaits runtime shutdown");
                });
                let job = tokio::time::timeout(Duration::from_secs(10), accepted_rx)
                    .await
                    .unwrap()
                    .unwrap();
                wait_file(&ready).await;
                if phase == "restart" {
                    std::fs::write(&release, b"release").unwrap();
                    tokio::time::timeout(Duration::from_secs(10), &mut restart_gate.entered)
                        .await
                        .unwrap()
                        .unwrap();
                }
                assert!(matches!(
                    client.plugin_job(&job).await.unwrap().job.status,
                    crate::daemon::PluginJobStatus::Running
                ));
                shutdown_tx.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(5), stopped_rx)
                    .await
                    .unwrap()
                    .unwrap();
                observer.join().unwrap();
                assert_eq!(submissions.load(Ordering::SeqCst), index + 1);
                assert!(matches!(
                    client.plugin_job(&job).await.unwrap().job.status,
                    crate::daemon::PluginJobStatus::Running
                ));
                if phase == "build" {
                    std::fs::write(&release, b"release").unwrap();
                    tokio::time::timeout(Duration::from_secs(10), &mut restart_gate.entered)
                        .await
                        .unwrap()
                        .unwrap();
                }
                std::fs::remove_file(&receipt).unwrap();
                restart_gate.release();
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let response = client.plugin_job(&job).await.unwrap();
                        match response.job.status {
                            crate::daemon::PluginJobStatus::Running => {
                                tokio::task::yield_now().await
                            }
                            crate::daemon::PluginJobStatus::Succeeded => {
                                assert!(response.log.tail.contains("building"));
                                break;
                            }
                            crate::daemon::PluginJobStatus::Failed { error } => panic!("{error}"),
                        }
                    }
                })
                .await
                .unwrap();
                assert!(!crate::process::worker::is_process_group_alive(old_pid));
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        host.notify_worker("acme.tui-job", "fixture.ping", serde_json::json!({}))
                            .await;
                        if std::fs::read_to_string(&receipt).ok().as_deref()
                            == Some(version.as_str())
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let new_pid: u32 = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
                assert_ne!(new_pid, old_pid);
                assert!(crate::process::worker::is_process_group_alive(new_pid));
                assert_eq!(
                    crate::plugin::lockfile::Lockfile::load()
                        .unwrap()
                        .get("acme.tui-job")
                        .unwrap()
                        .version,
                    version
                );
            }
        })
        .catch_unwind()
        .await;
        for index in 0..2 {
            std::fs::write(
                effects.path().join(format!("build-{index}-release")),
                b"cleanup",
            )
            .unwrap();
        }
        state.runtime.work.drain().await;
        host.shutdown().await;
        server.abort();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}
