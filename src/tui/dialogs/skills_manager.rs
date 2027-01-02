//! Skills manager: list every discovered skill, view a `SKILL.md`, and run the
//! managed-skill lifecycle (create, edit, delete, adopt a host skill, share to
//! every agent). The TUI twin of `aoe skill` over `crate::session::skills_model`.
//!
//! `home`/`app_dir` resolve once at construction, so the mutating helpers take
//! no resolution path of their own and a test can hand them a tempdir.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use ratatui_textarea::TextArea;

use super::{centered_rect, DialogResult};
use crate::session::skills_model::{
    self, DiscoveredSkill, SkillError, SkillProvenance, SkillRoot, SyncOutcome, SyncStatus,
};
use crate::tui::components::hint_buttons::ListMouse;
use crate::tui::components::text::wrapped_line_count_with;
use crate::tui::styles::Theme;
use crate::tui::worker::Worker;

/// Work for the worker thread, since a store can be on a slow mount.
enum Request {
    Roots {
        profile: String,
        app_dir: PathBuf,
        share: bool,
    },
    Open(HostSkill),
    Adopt {
        profile: String,
        app_dir: PathBuf,
        root: String,
        directory: String,
        /// Where the root was when the skill was listed.
        reviewed: String,
    },
}

/// A listed host skill, with the roots it was listed from.
struct HostSkill {
    roots: Vec<SkillRoot>,
    app_dir: PathBuf,
    root: String,
    directory: String,
}

enum Reply {
    Roots(ResolvedRoots),
    /// The root and directory asked for, and the skill's content.
    Opened((String, String), Result<String, SkillError>),
    /// The directory adopted, and its managed name and the folder it was copied from.
    Adopted(String, Result<(String, String), SkillError>),
}

struct ResolvedRoots {
    roots: Vec<SkillRoot>,
    /// The host skills in `roots`.
    host_rows: Vec<DiscoveredSkill>,
    /// `None` when nothing was shared.
    outcomes: Option<Vec<SyncOutcome>>,
}

fn host_rows(roots: &mut [SkillRoot], app_dir: &std::path::Path) -> Vec<DiscoveredSkill> {
    let mut rows = skills_model::discover(roots, app_dir);
    rows.retain(|row| !row.provenance.is_writable());
    rows
}

fn work(request: Request) -> Reply {
    match request {
        Request::Roots {
            profile,
            app_dir,
            share,
        } => {
            let mut roots = skills_model::host_skill_roots(&profile).unwrap_or_default();
            let outcomes = share.then(|| {
                skills_model::sync_all_roots(
                    &roots,
                    &app_dir,
                    &skills_model::SyncOptions::default(),
                )
            });
            Reply::Roots(ResolvedRoots {
                host_rows: host_rows(&mut roots, &app_dir),
                roots,
                outcomes,
            })
        }
        Request::Open(skill) => {
            let provenance = SkillProvenance::External {
                root: skill.root.clone(),
            };
            let read = skills_model::read_skill(
                &skill.roots,
                &skill.app_dir,
                &provenance,
                &skill.directory,
            );
            Reply::Opened((skill.root, skill.directory), read.map(|read| read.content))
        }
        Request::Adopt {
            profile,
            app_dir,
            root,
            directory,
            reviewed,
        } => {
            // The settings can name another folder since the skill was listed.
            let adopted = skills_model::host_skill_roots(&profile)
                .map_err(SkillError::Io)
                .and_then(|roots| {
                    skills_model::adopt_skill(
                        &roots,
                        &app_dir,
                        &SkillProvenance::External { root },
                        &directory,
                        None,
                        Some(&reviewed),
                    )
                });
            Reply::Adopted(directory, adopted)
        }
    }
}

/// The floating popup owning the keyboard; at most one at a time.
enum Popup {
    View {
        content: String,
        scroll: u16,
    },
    /// Editing a managed skill's `SKILL.md`.
    Edit {
        directory: String,
        text_area: Box<TextArea<'static>>,
    },
    /// Creating a new managed skill: the directory name being typed.
    Create {
        name: String,
    },
    /// Confirming deletion of a managed skill.
    ConfirmDelete {
        directory: String,
    },
}

const LOADING_HOST_ROWS: &str = "Loading other agents' skills...";

pub struct SkillsManagerDialog {
    rows: Vec<DiscoveredSkill>,
    selected: usize,
    info: Option<String>,
    popup: Option<Popup>,
    profile: String,
    /// The roots the host rows were read from, replaced only together with them.
    roots: Vec<SkillRoot>,
    app_dir: PathBuf,
    worker: Worker<Request, Reply>,
    /// Until the first roots arrive.
    loading: bool,
    syncing: bool,
    /// The host skill whose content to show when it arrives; any key press drops it.
    opening: Option<(String, String)>,
    adopting: bool,
    mouse: RefCell<ListMouse>,
    view_scroll_max: Cell<u16>,
}

/// The `info` message for a [`SkillError`], worded as the CLI and web do.
fn describe_skill_error(error: SkillError) -> String {
    match error {
        SkillError::InvalidInput(m)
        | SkillError::NotFound(m)
        | SkillError::Collision(m)
        | SkillError::Moved(m)
        | SkillError::Unanswered(m) => m,
        SkillError::Io(e) => format!("{e:#}"),
    }
}

/// Compact counts line for a share, e.g. "Shared: 3 created, 1 conflict(s)."
fn summarize_sync(outcomes: &[SyncOutcome]) -> String {
    let mut counts = [0usize; 6];
    for outcome in outcomes {
        let idx = match outcome.status {
            SyncStatus::Created => 0,
            SyncStatus::Updated => 1,
            SyncStatus::Unchanged => 2,
            SyncStatus::Removed => 3,
            SyncStatus::Conflict => 4,
            SyncStatus::Error => 5,
        };
        counts[idx] += 1;
    }
    let labels = [
        "created",
        "updated",
        "unchanged",
        "removed",
        "conflict(s)",
        "error(s)",
    ];
    let parts: Vec<String> = counts
        .iter()
        .zip(labels)
        .filter(|(count, _)| **count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect();
    if parts.is_empty() {
        "Nothing to share.".to_string()
    } else {
        format!("Shared: {}.", parts.join(", "))
    }
}

impl SkillsManagerDialog {
    pub fn new(profile: &str) -> Self {
        let app_dir = crate::session::get_app_dir().unwrap_or_default();
        let mut dialog = Self {
            rows: Vec::new(),
            selected: 0,
            info: Some(LOADING_HOST_ROWS.to_string()),
            popup: None,
            profile: profile.to_string(),
            roots: Vec::new(),
            app_dir,
            worker: Worker::spawn("aoe-skills-roots", work),
            loading: true,
            syncing: false,
            opening: None,
            adopting: false,
            mouse: RefCell::default(),
            view_scroll_max: Cell::default(),
        };
        dialog.reload();
        dialog.request_roots(false);
        dialog
    }

    /// Show what the worker finished; true when the caller must redraw.
    /// Waits for an open popup, whose content came from the current roots.
    pub fn tick(&mut self) -> bool {
        if self.popup.is_some() {
            return false;
        }
        let Ok(reply) = self.worker.try_recv() else {
            return false;
        };
        match reply {
            Reply::Roots(resolved) => self.show_roots(resolved),
            Reply::Opened(skill, content) => {
                if self.opening.as_ref() != Some(&skill) {
                    return false;
                }
                self.opening = None;
                self.info = None;
                self.show_content(content);
            }
            Reply::Adopted(directory, adopted) => {
                self.adopting = false;
                match adopted {
                    Ok((dest, location)) => {
                        self.reload_after(format!("Adopted {directory} from {location} as {dest}."))
                    }
                    Err(e @ SkillError::Moved(_)) => {
                        let error = describe_skill_error(e);
                        self.info = Some(format!("{error} Press r to refresh the list."));
                    }
                    Err(e) => self.info = Some(describe_skill_error(e)),
                }
            }
        }
        true
    }

    /// Show newly resolved roots and their skills.
    fn show_roots(&mut self, resolved: ResolvedRoots) {
        let selected = self.rows.get(self.selected).cloned();
        self.roots = resolved.roots;
        self.show(resolved.host_rows);
        // The next key acts on the same skill, not on whichever took its place.
        if let Some(index) = selected.and_then(|old| {
            let same = |row: &DiscoveredSkill| {
                row.directory == old.directory && row.provenance == old.provenance
            };
            self.rows.iter().position(same)
        }) {
            self.selected = index;
        }
        let silent = self.roots.iter().filter(|root| root.unanswered);
        let silent: Vec<_> = silent.map(|root| root.label).collect();
        if let Some(outcomes) = resolved.outcomes {
            self.syncing = false;
            let mut info = summarize_sync(&outcomes);
            if !silent.is_empty() {
                info = format!(
                    "{info} No answer from: {}. Check that the drive is connected, then press s again.",
                    silent.join(", ")
                );
            }
            self.info = Some(info);
        } else if let Some(note) = skills_model::unanswered_note(silent.into_iter()) {
            self.info = Some(note);
        } else if !self.loading {
            self.info = Some("Refreshed.".to_string());
        } else if self.info.as_deref() == Some(LOADING_HOST_ROWS) {
            self.info = None;
        }
        self.loading = false;
    }

    fn request_roots(&self, share: bool) {
        self.worker.request(Request::Roots {
            profile: self.profile.clone(),
            app_dir: self.app_dir.clone(),
            share,
        });
    }

    /// Re-read the managed skills. Only the worker reads a host root, which may not answer.
    fn reload(&mut self) {
        let mut host_rows = std::mem::take(&mut self.rows);
        host_rows.retain(|row| !row.provenance.is_writable());
        self.show(host_rows);
    }

    fn show(&mut self, host_rows: Vec<DiscoveredSkill>) {
        self.rows = skills_model::discover(&mut [], &self.app_dir);
        self.rows.extend(host_rows);
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn reload_after(&mut self, message: String) {
        self.reload();
        self.info = Some(message);
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<KeyEvent> {
        let mouse = self.mouse.get_mut();
        if let Some(key) = mouse.hint_at(col, row) {
            return Some(key);
        }
        if self.popup.is_some() {
            return None;
        }
        mouse.click_row(col, row, self.rows.len(), &mut self.selected)
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let (len, rows_live) = (self.rows.len(), self.popup.is_none());
        self.mouse.get_mut().handle_hover(col, row, len, rows_live)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        self.info = None;
        self.opening = None;
        if self.popup.is_some() {
            return self.handle_popup_key(key);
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
            KeyCode::Enter => {
                self.open_view();
                DialogResult::Continue
            }
            KeyCode::Char('e') => {
                self.start_edit();
                DialogResult::Continue
            }
            KeyCode::Char('a') => {
                self.start_adopt();
                DialogResult::Continue
            }
            KeyCode::Char('n') => {
                self.popup = Some(Popup::Create {
                    name: String::new(),
                });
                DialogResult::Continue
            }
            KeyCode::Char('x') => {
                self.start_delete();
                DialogResult::Continue
            }
            KeyCode::Char('s') => {
                self.share_all();
                DialogResult::Continue
            }
            // A share refreshes the list too, and its summary must stay on screen.
            KeyCode::Char('r') if self.syncing => {
                self.info = Some("Already sharing.".to_string());
                DialogResult::Continue
            }
            KeyCode::Char('r') => {
                self.request_roots(false);
                self.info = Some("Refreshing...".to_string());
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    /// Take a bracketed paste. Only the editor and create prompt accept text;
    /// elsewhere it is swallowed rather than falling through to the home view.
    pub fn handle_paste(&mut self, text: &str) {
        match &mut self.popup {
            Some(Popup::Edit { text_area, .. }) => {
                text_area.insert_str(text);
            }
            Some(Popup::Create { name }) => {
                // A directory name is one line; take the first.
                name.push_str(text.lines().next().unwrap_or_default());
            }
            _ => {}
        }
    }

    fn handle_popup_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        let Some(popup) = self.popup.take() else {
            return DialogResult::Continue;
        };
        match popup {
            Popup::View { content, scroll } => self.handle_view_key(key, content, scroll),
            Popup::Edit {
                directory,
                text_area,
            } => self.handle_edit_key(key, directory, text_area),
            Popup::Create { name } => self.handle_create_key(key, name),
            Popup::ConfirmDelete { directory } => self.handle_confirm_delete_key(key, directory),
        }
    }

    fn handle_view_key(&mut self, key: KeyEvent, content: String, scroll: u16) -> DialogResult<()> {
        let max = self.view_scroll_max.get();
        let scroll = scroll.min(max);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Down | KeyCode::Char('j') => {
                self.popup = Some(Popup::View {
                    scroll: scroll.saturating_add(1).min(max),
                    content,
                });
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.popup = Some(Popup::View {
                    scroll: scroll.saturating_sub(1),
                    content,
                });
            }
            _ => {
                self.popup = Some(Popup::View { content, scroll });
            }
        }
        DialogResult::Continue
    }

    fn handle_edit_key(
        &mut self,
        key: KeyEvent,
        directory: String,
        mut text_area: Box<TextArea<'static>>,
    ) -> DialogResult<()> {
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let content = text_area.lines().join("\n");
                match skills_model::edit_skill(&self.app_dir, &directory, &content) {
                    Ok(()) => self.reload_after(format!(
                        "Saved {directory}. Press s to update the copies agents have."
                    )),
                    Err(e) => {
                        self.info = Some(describe_skill_error(e));
                        self.popup = Some(Popup::Edit {
                            directory,
                            text_area,
                        });
                    }
                }
            }
            _ => {
                text_area.input(key);
                self.popup = Some(Popup::Edit {
                    directory,
                    text_area,
                });
            }
        }
        DialogResult::Continue
    }

    fn handle_create_key(&mut self, key: KeyEvent, mut name: String) -> DialogResult<()> {
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Enter => {
                let directory = name.trim().to_string();
                if directory.is_empty() {
                    self.info = Some("Enter a directory name.".to_string());
                    self.popup = Some(Popup::Create { name });
                    return DialogResult::Continue;
                }
                match skills_model::create_skill(&self.app_dir, &directory, None) {
                    Ok(()) => self.reload_after(format!("Created {directory}.")),
                    Err(e) => {
                        self.info = Some(describe_skill_error(e));
                        self.popup = Some(Popup::Create { name });
                    }
                }
            }
            KeyCode::Backspace => {
                name.pop();
                self.popup = Some(Popup::Create { name });
            }
            // Only a plain keypress is text, or Ctrl+U types its letter.
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                name.push(c);
                self.popup = Some(Popup::Create { name });
            }
            _ => {
                self.popup = Some(Popup::Create { name });
            }
        }
        DialogResult::Continue
    }

    fn handle_confirm_delete_key(&mut self, key: KeyEvent, directory: String) -> DialogResult<()> {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => {
                match skills_model::delete_skill(&self.app_dir, &directory) {
                    Ok(()) => self.reload_after(format!(
                        "Deleted {directory}. Press s to remove the copies agents have."
                    )),
                    Err(e) => self.info = Some(describe_skill_error(e)),
                }
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {}
            _ => {
                self.popup = Some(Popup::ConfirmDelete { directory });
            }
        }
        DialogResult::Continue
    }

    /// Open the read-only view popup for the selected row.
    fn open_view(&mut self) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if let SkillProvenance::External { root } = &row.provenance {
            self.info = Some(format!("Opening {}...", row.directory));
            self.opening = Some((root.clone(), row.directory.clone()));
            let skill = self.host_skill(root, &row.directory);
            self.worker.request(Request::Open(skill));
            return;
        }
        let read = skills_model::read_skill(&[], &self.app_dir, &row.provenance, &row.directory);
        self.show_content(read.map(|skill| skill.content));
    }

    fn show_content(&mut self, content: Result<String, SkillError>) {
        match content {
            Ok(content) => {
                self.view_scroll_max.set(0);
                self.popup = Some(Popup::View { content, scroll: 0 });
            }
            Err(e) => self.info = Some(describe_skill_error(e)),
        }
    }

    fn host_skill(&self, root: &str, directory: &str) -> HostSkill {
        HostSkill {
            roots: self.roots.clone(),
            app_dir: self.app_dir.clone(),
            root: root.to_string(),
            directory: directory.to_string(),
        }
    }

    /// Open the edit popup for the selected row. Only an AoE-managed row is
    /// writable; a host row must be adopted first.
    fn start_edit(&mut self) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if !row.provenance.is_writable() {
            self.info = Some(format!(
                "{} is {}-managed; adopt it into AoE first.",
                row.directory,
                row.provenance.source_label(&self.roots)
            ));
            return;
        }
        let provenance = row.provenance.clone();
        let directory = row.directory.clone();
        match skills_model::read_skill(&self.roots, &self.app_dir, &provenance, &directory) {
            Ok(skill) => {
                let lines: Vec<String> = if skill.content.is_empty() {
                    vec![String::new()]
                } else {
                    skill.content.lines().map(str::to_string).collect()
                };
                let mut text_area = Box::new(TextArea::new(lines));
                text_area.set_cursor_line_style(Style::default());
                self.popup = Some(Popup::Edit {
                    directory,
                    text_area,
                });
            }
            Err(e) => self.info = Some(describe_skill_error(e)),
        }
    }

    /// Adopt the selected row into the managed store. Only a host row can be
    /// adopted; an already-managed row is refused with an explanation.
    fn start_adopt(&mut self) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let SkillProvenance::External { root } = &row.provenance else {
            self.info = Some(format!("{} is already AoE-managed.", row.directory));
            return;
        };
        if self.adopting {
            self.info = Some("Already adopting a skill.".to_string());
            return;
        }
        let Some(listed) = skills_model::skill_root(&self.roots, root) else {
            return;
        };
        self.info = Some(format!("Adopting {}...", row.directory));
        self.worker.request(Request::Adopt {
            profile: self.profile.clone(),
            app_dir: self.app_dir.clone(),
            root: root.clone(),
            directory: row.directory.clone(),
            reviewed: listed.location.clone(),
        });
        self.adopting = true;
    }

    /// Open the delete confirmation for the selected row. Only an AoE-managed
    /// row can be deleted.
    fn start_delete(&mut self) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if !row.provenance.is_writable() {
            self.info = Some(format!(
                "AoE does not manage {} ({}); nothing to delete.",
                row.directory,
                row.provenance.source_label(&self.roots)
            ));
            return;
        }
        let directory = row.directory.clone();
        self.popup = Some(Popup::ConfirmDelete { directory });
    }

    /// Reconcile every managed skill into every agent's skills directory.
    fn share_all(&mut self) {
        if self.syncing {
            self.info = Some("Already sharing.".to_string());
            return;
        }
        self.request_roots(true);
        self.syncing = true;
        self.info = Some("Sharing with all agents...".to_string());
    }

    pub fn render(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let width = area.width.clamp(40, 100);
        let height = area.height.clamp(12, 28);
        let rect = centered_rect(area, width, height);
        f.render_widget(Clear, rect);
        let block = Block::default()
            .title(" Skills ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .padding(Padding::horizontal(1));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        self.mouse.borrow_mut().reset();
        self.render_list(f, inner, theme);
        match &self.popup {
            Some(Popup::View { content, scroll }) => {
                self.render_view(f, rect, theme, content, *scroll)
            }
            Some(Popup::Edit {
                directory,
                text_area,
            }) => self.render_edit(f, rect, theme, directory, text_area),
            Some(Popup::Create { name }) => self.render_create(f, rect, theme, name),
            Some(Popup::ConfirmDelete { directory }) => {
                self.render_confirm_delete(f, rect, theme, directory)
            }
            None => {}
        }
        self.mouse
            .borrow()
            .paint_hover(f, theme, self.rows.len(), self.popup.is_none());
    }

    fn render_list(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(2)])
            .split(area);

        if self.rows.is_empty() {
            f.render_widget(
                Paragraph::new(if self.loading {
                    "Loading skills..."
                } else {
                    "No skills found."
                })
                .style(Style::default().fg(theme.dimmed)),
                chunks[0],
            );
        } else {
            let items: Vec<ListItem> = self
                .rows
                .iter()
                .map(|row| {
                    let spans = vec![
                        Span::styled(
                            format!("{:<24}", row.directory),
                            Style::default().fg(theme.text),
                        ),
                        // AoE's own skills carry the accent so they are
                        // pickable out of the list at a glance, matching the
                        // branded badge the dashboard gives them; every other
                        // source stays dim so the managed ones stand out.
                        Span::styled(
                            format!("{:<10}", row.provenance.source_label(&self.roots)),
                            Style::default().fg(if row.provenance.is_writable() {
                                theme.accent
                            } else {
                                theme.dimmed
                            }),
                        ),
                        Span::styled(format!("{:<24}", row.name), Style::default().fg(theme.text)),
                        Span::styled(row.description.clone(), Style::default().fg(theme.dimmed)),
                    ];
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
            state.select(Some(self.selected));
            f.render_stateful_widget(list, chunks[0], &mut state);
            self.mouse
                .borrow_mut()
                .record_list(chunks[0], state.offset());
        }

        self.render_footer(f, chunks[1], theme);
    }

    fn render_footer(&self, f: &mut Frame, area: Rect, theme: &Theme) {
        let (text, color) = if let Some(i) = self.info.as_deref() {
            (i.to_string(), theme.waiting)
        } else {
            let mut hints = vec!["enter view", "n new", "s share", "r refresh"];
            if let Some(row) = self.rows.get(self.selected) {
                if row.provenance.is_writable() {
                    hints.push("e edit");
                    hints.push("x delete");
                } else {
                    hints.push("a adopt");
                }
            }
            hints.push("esc close");
            (hints.join(" · "), theme.dimmed)
        };
        let footer = Paragraph::new(text)
            .style(Style::default().fg(color))
            .wrap(Wrap { trim: true });
        f.render_widget(footer, area);
        if self.info.is_none() {
            self.mouse.borrow_mut().record_hints(f.buffer_mut(), area);
        }
    }

    fn render_view(&self, f: &mut Frame, area: Rect, theme: &Theme, content: &str, scroll: u16) {
        f.render_widget(Clear, area);
        let block = Block::default()
            .title(" SKILL.md ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        let body_area = chunks[0];
        let rows: usize = content
            .lines()
            .map(|l| wrapped_line_count_with(&Line::raw(l), body_area.width, Wrap { trim: false }))
            .sum();
        let max =
            u16::try_from(rows.saturating_sub(usize::from(body_area.height))).unwrap_or(u16::MAX);
        self.view_scroll_max.set(max);
        let body = Paragraph::new(content.to_string())
            .wrap(Wrap { trim: false })
            .scroll((scroll.min(max), 0));
        f.render_widget(body, body_area);
        f.render_widget(
            Paragraph::new("j/k scroll · esc close").style(Style::default().fg(theme.dimmed)),
            chunks[1],
        );
        self.mouse
            .borrow_mut()
            .record_hints(f.buffer_mut(), chunks[1]);
    }

    fn render_edit(
        &self,
        f: &mut Frame,
        area: Rect,
        theme: &Theme,
        directory: &str,
        text_area: &TextArea<'static>,
    ) {
        f.render_widget(Clear, area);
        let block = Block::default()
            .title(format!(" Edit {directory} "))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        let mut clone = text_area.clone();
        clone.set_style(Style::default().fg(theme.text));
        clone.set_cursor_style(Style::default().fg(theme.background).bg(theme.accent));
        f.render_widget(&clone, chunks[0]);
        if chunks[0].width > 0 && chunks[0].height > 0 {
            let cursor = clone.screen_cursor();
            let max_x = chunks[0]
                .x
                .saturating_add(chunks[0].width.saturating_sub(1));
            let max_y = chunks[0]
                .y
                .saturating_add(chunks[0].height.saturating_sub(1));
            let cursor_x = chunks[0].x.saturating_add(cursor.col as u16).min(max_x);
            let cursor_y = chunks[0].y.saturating_add(cursor.row as u16).min(max_y);
            f.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
        f.render_widget(
            Paragraph::new("ctrl+s save · esc cancel").style(Style::default().fg(theme.dimmed)),
            chunks[1],
        );
        self.mouse
            .borrow_mut()
            .record_hints(f.buffer_mut(), chunks[1]);
    }

    fn render_create(&self, f: &mut Frame, area: Rect, theme: &Theme, name: &str) {
        let lines = vec![
            Line::from(Span::styled(
                "New skill directory name:",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("{name}▌"),
                Style::default().fg(theme.accent),
            )),
        ];
        self.draw_notice(
            f,
            area,
            theme,
            " New skill ",
            lines,
            "enter create · esc cancel",
        );
    }

    fn render_confirm_delete(&self, f: &mut Frame, area: Rect, theme: &Theme, directory: &str) {
        let lines = vec![
            Line::from(Span::styled(
                format!("Delete {directory}?"),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Removes it from AoE's managed store.",
                Style::default().fg(theme.dimmed),
            )),
        ];
        self.draw_notice(
            f,
            area,
            theme,
            " Delete skill ",
            lines,
            "y delete · esc cancel",
        );
    }

    /// A small fixed-size centered notice: a couple of body lines plus a
    /// pinned decision-key footer line, for the two popups short enough to
    /// never need scrolling.
    fn draw_notice(
        &self,
        f: &mut Frame,
        area: Rect,
        theme: &Theme,
        title: &str,
        mut lines: Vec<Line>,
        footer: &'static str,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            footer,
            Style::default().fg(theme.dimmed),
        )));
        let width = area.width.clamp(1, 60);
        let height = ((lines.len() as u16).saturating_add(2)).min(area.height);
        let rect = centered_rect(area, width, height);
        f.render_widget(Clear, rect);
        let block = Block::default()
            .title(title.to_string())
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .padding(Padding::horizontal(1));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
        // The footer is the notice's last line.
        let footer_row = Rect {
            y: inner.bottom().saturating_sub(1),
            height: 1,
            ..inner
        };
        self.mouse
            .borrow_mut()
            .record_hints(f.buffer_mut(), footer_row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::isolate_app_dir_at;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn dialog_in(tmp: &std::path::Path) -> SkillsManagerDialog {
        SkillsManagerDialog {
            rows: Vec::new(),
            selected: 0,
            info: None,
            popup: None,
            profile: String::new(),
            roots: skills_model::skill_roots(&tmp.join("home"), |_| None, |_| None),
            app_dir: tmp.join("app"),
            worker: Worker::spawn("aoe-skills-roots-test", work),
            loading: false,
            syncing: false,
            opening: None,
            adopting: false,
            mouse: RefCell::default(),
            view_scroll_max: Cell::default(),
        }
    }

    /// Wait for the worker's reply and show it.
    fn settle(dialog: &mut SkillsManagerDialog) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !dialog.tick() {
            assert!(std::time::Instant::now() < deadline, "no reply");
            std::thread::yield_now();
        }
    }

    fn write_host_skill(home: &std::path::Path, directory: &str) {
        let dir = home.join(".claude/skills").join(directory);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {directory}\ndescription: d\n---\n\nbody\n"),
        )
        .unwrap();
    }

    /// Build a dialog over a fresh tempdir seeded with one AoE-managed skill
    /// (`managed1`) and one host-discovered skill (`host1`), select
    /// `directory`'s row, and press `code`. Returns the resulting `info`
    /// message and whether a popup opened.
    fn press_on(directory: &str, code: KeyCode) -> (Option<String>, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let _env = isolate_app_dir_at(&tmp.path().join("home"));
        write_host_skill(&tmp.path().join("home"), "host1");
        let mut dialog = dialog_in(tmp.path());
        skills_model::create_skill(&dialog.app_dir, "managed1", Some("d")).unwrap();
        dialog.show(host_rows(&mut dialog.roots.clone(), &dialog.app_dir));
        dialog.selected = dialog
            .rows
            .iter()
            .position(|r| r.directory == directory)
            .unwrap_or_else(|| panic!("row {directory:?} not discovered"));

        dialog.handle_key(key(code));
        if dialog.adopting || dialog.opening.is_some() {
            assert!(dialog.popup.is_none(), "read on the UI thread");
            settle(&mut dialog);
        }
        (dialog.info, dialog.popup.is_some())
    }

    #[test]
    #[serial_test::serial]
    fn provenance_gates_edit_delete_and_adopt() {
        let cases = [
            ('e', "managed1", true, None),
            ('e', "host1", false, Some("adopt it into AoE first")),
            ('x', "managed1", true, None),
            ('x', "host1", false, Some("does not manage")),
            ('a', "host1", false, Some("/.claude/skills as host1")),
            ('a', "managed1", false, Some("already AoE-managed")),
        ];
        for directory in ["managed1", "host1"] {
            assert_eq!(press_on(directory, KeyCode::Enter), (None, true));
        }
        for (key_char, directory, expect_popup, info_contains) in cases {
            let (info, popup_open) = press_on(directory, KeyCode::Char(key_char));
            assert_eq!(
                popup_open, expect_popup,
                "key {key_char:?} on {directory:?}: expected popup_open={expect_popup}, got {popup_open}"
            );
            if let Some(expected) = info_contains {
                let info = info.unwrap_or_else(|| {
                    panic!("key {key_char:?} on {directory:?}: expected info containing {expected:?}, got none")
                });
                assert!(
                    info.contains(expected),
                    "key {key_char:?} on {directory:?}: info {info:?} does not contain {expected:?}"
                );
            }
        }
    }

    #[test]
    fn a_managed_skill_can_be_deleted_before_the_roots_arrive() {
        let tmp = tempfile::tempdir().unwrap();
        let mut dialog = dialog_in(tmp.path());
        dialog.loading = true;
        dialog.roots.clear();
        skills_model::create_skill(&dialog.app_dir, "managed1", Some("d")).unwrap();
        dialog.reload();

        dialog.handle_key(key(KeyCode::Char('x')));
        dialog.handle_key(key(KeyCode::Char('y')));
        assert!(dialog.rows.is_empty());
        assert!(!dialog.app_dir.join("skills/managed1").exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_folder_that_hangs_after_listing_does_not_block_the_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let _env = isolate_app_dir_at(&home);
        write_host_skill(&home, "host1");
        let mut dialog = dialog_in(tmp.path());
        dialog.show(host_rows(&mut dialog.roots.clone(), &dialog.app_dir));

        skills_model::hang_for_test(&home.join(".claude/skills"));
        for code in [KeyCode::Enter, KeyCode::Char('a')] {
            dialog.handle_key(key(code));
            settle(&mut dialog);
            let info = dialog.info.take().unwrap();
            assert!(info.contains("did not answer"), "{info}");
        }

        let roots = skills_model::skill_roots(&home, |_| None, |_| None);
        dialog.show_roots(ResolvedRoots {
            host_rows: Vec::new(),
            roots,
            outcomes: Some(Vec::new()),
        });
        let info = dialog.info.unwrap();
        assert!(info.contains("No answer from: Claude"), "{info}");
    }

    #[test]
    #[serial_test::serial]
    fn adopt_is_refused_when_only_the_settings_name_another_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let _env = isolate_app_dir_at(&home);
        write_host_skill(&home, "host1");
        let mut dialog = dialog_in(tmp.path());
        dialog.show(host_rows(&mut dialog.roots.clone(), &dialog.app_dir));

        // The listed folder stays, and the new one has a skill of the same name.
        let other = tmp.path().join("other/.claude");
        write_host_skill(&tmp.path().join("other"), "host1");
        let config = format!("[session.agent_config_dir]\nclaude = {other:?}\n");
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::write(app_dir.join("config.toml"), config).unwrap();

        dialog.handle_key(key(KeyCode::Char('a')));
        settle(&mut dialog);
        let info = dialog.info.clone().unwrap();
        assert!(info.contains("skills folder is now"), "{info}");
        assert!(!dialog.app_dir.join("skills").exists());

        dialog.handle_key(key(KeyCode::Char('r')));
        settle(&mut dialog);
        dialog.handle_key(key(KeyCode::Char('a')));
        settle(&mut dialog);
        assert!(dialog.app_dir.join("skills/host1/SKILL.md").is_file());
    }

    #[test]
    #[serial_test::serial]
    fn adopt_copies_the_listed_skill_until_moved_roots_are_shown() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = tmp.path().join("seen");
        let _env = isolate_app_dir_at(&home);
        std::fs::create_dir_all(&store).unwrap();
        symlink(&store, home.join(".claude")).unwrap();
        write_host_skill(&home, "host1");
        let mut dialog = dialog_in(tmp.path());
        let moved = tmp.path().join("moved");
        write_host_skill(&moved, "host1");
        std::fs::write(
            moved.join(".claude/skills/host1/SKILL.md"),
            "---\nname: other\ndescription: d\n---\n",
        )
        .unwrap();
        dialog.show(host_rows(&mut dialog.roots.clone(), &dialog.app_dir));

        let repoint = |to: &std::path::Path| {
            std::fs::remove_file(home.join(".claude")).unwrap();
            symlink(to, home.join(".claude")).unwrap();
        };
        repoint(&moved.join(".claude"));
        dialog.handle_key(key(KeyCode::Char('a')));
        settle(&mut dialog);
        assert!(!dialog.app_dir.join("skills").exists());
        repoint(&store);

        let roots = skills_model::skill_roots(&moved, |_| None, |_| None);
        assert_eq!(dialog.rows[0].name, "host1");
        dialog.handle_key(key(KeyCode::Char('a')));
        settle(&mut dialog);
        let adopted = dialog.app_dir.join("skills/host1/SKILL.md");
        assert!(std::fs::read_to_string(adopted)
            .unwrap()
            .contains("name: host1"));

        dialog.show_roots(ResolvedRoots {
            host_rows: host_rows(&mut roots.clone(), &dialog.app_dir),
            roots,
            outcomes: None,
        });
        assert!(dialog.rows.iter().any(|row| row.name == "other"));
    }
}
