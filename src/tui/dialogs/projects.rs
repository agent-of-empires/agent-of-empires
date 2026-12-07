//! Projects panel: list/add/remove the project registry from the TUI home screen.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use super::{DialogResult, InfoDialog};
use crate::session::config::update_app_state;
use crate::session::projects;
use crate::session::{Project, ProjectScope};
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::components::set_prefixed_input_cursor_position;
use crate::tui::styles::Theme;

#[derive(Copy, Clone, PartialEq, Eq)]
enum Mode {
    Browse,
    Adding,
}

pub struct ProjectsDialog {
    profile: String,
    items: Vec<Project>,
    selected: usize,
    mode: Mode,
    add_input: Input,
    add_base_branch: Input,
    add_scope: ProjectScope,
    /// Allow registering even if path is already in the other scope.
    add_allow_override: bool,
    /// Cycles None -> Some(true) -> Some(false) -> None; `None` inherits the configured default.
    add_worktree_override: Option<bool>,
    add_smart_rename_override: Option<bool>,
    add_sandbox_override: Option<bool>,
    add_default_tool: Option<String>,
    tools: Vec<String>,
    /// 0=path, 1=base-branch, 2=scope, 3=allow-override, 4=worktree-override,
    /// 5=smart-rename-override, 6=sandbox-override, 7=default-agent.
    add_focused: usize,
    error: Option<String>,
    info: Option<String>,
    /// One-time "git features unavailable" notice after registering a non-git
    /// directory, latched by `app_state.has_seen_non_git_project_warning`.
    non_git_notice: Option<InfoDialog>,
    /// Close the dialog when Esc cancels the add form opened from a direct flow.
    close_on_add_cancel: bool,
    /// `(item index, rect)` per drawn project row.
    row_rects: Vec<(usize, Rect)>,
    /// Add-form rows, indexed like `add_focused`.
    field_rects: Vec<Rect>,
    /// Visual only: `d` removes `selected`, so hover must not retarget it.
    hover: HoverState,
    footer: HintButtons,
}

impl ProjectsDialog {
    pub fn new(profile: &str) -> Self {
        let mut dialog = Self {
            profile: profile.to_string(),
            items: Vec::new(),
            selected: 0,
            mode: Mode::Browse,
            add_input: Input::default(),
            add_base_branch: Input::default(),
            add_scope: ProjectScope::Global,
            add_allow_override: false,
            add_worktree_override: None,
            add_smart_rename_override: None,
            add_sandbox_override: None,
            add_default_tool: None,
            tools: Vec::new(),
            add_focused: 0,
            error: None,
            info: None,
            non_git_notice: None,
            close_on_add_cancel: false,
            row_rects: Vec::new(),
            field_rects: Vec::new(),
            hover: HoverState::default(),
            footer: HintButtons::default(),
        };
        dialog.reload();
        dialog
    }

    pub fn new_adding(profile: &str) -> Self {
        let mut dialog = Self::new(profile);
        dialog.enter_add_mode(true);
        dialog
    }

    fn enter_add_mode(&mut self, close_on_cancel: bool) {
        self.mode = Mode::Adding;
        self.add_input = Input::default();
        self.add_base_branch = Input::default();
        self.add_scope = ProjectScope::Global;
        self.add_allow_override = false;
        self.add_worktree_override = None;
        self.add_smart_rename_override = None;
        self.add_sandbox_override = None;
        self.add_default_tool = None;
        self.add_focused = 0;
        self.error = None;
        self.close_on_add_cancel = close_on_cancel;
    }

    pub fn with_tools(mut self, tools: &crate::tmux::AvailableTools) -> Self {
        self.tools = tools.available_list().to_vec();
        self
    }

    fn reload(&mut self) {
        match projects::load_merged(&self.profile) {
            Ok(items) => {
                self.items = items;
                if self.selected >= self.items.len() {
                    self.selected = self.items.len().saturating_sub(1);
                }
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("Failed to load projects: {}", e));
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, write_block: Option<&str>) -> DialogResult<()> {
        // While the notice is up, keys dismiss it rather than driving the form.
        if let Some(notice) = &mut self.non_git_notice {
            if matches!(notice.handle_key(key), DialogResult::Cancel) {
                self.non_git_notice = None;
            }
            return DialogResult::Continue;
        }
        self.info = None;
        match self.mode {
            Mode::Browse => self.handle_browse_key(key, write_block),
            Mode::Adding => self.handle_add_key(key, write_block),
        }
    }

    /// Rows select; add-form rows take focus and flip toggles like Space.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<KeyEvent> {
        if let Some(notice) = &self.non_git_notice {
            return notice
                .handle_click(col, row)
                .map(|_| KeyEvent::from(KeyCode::Esc));
        }
        match self.mode {
            Mode::Browse => {
                if let Some(idx) = super::hit(&self.row_rects, col, row) {
                    self.selected = idx;
                    return None;
                }
            }
            Mode::Adding => {
                if let Some(field) = self
                    .field_rects
                    .iter()
                    .position(|r| super::contains(*r, col, row))
                {
                    self.add_focused = field;
                    if field >= 2 {
                        self.handle_add_key(KeyEvent::from(KeyCode::Char(' ')), None);
                    }
                    return None;
                }
            }
        }
        self.footer.key_at(col, row)
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        if let Some(notice) = &mut self.non_git_notice {
            return notice.handle_hover(col, row);
        }
        let rects = self.hover_rects();
        let target = self.hover.update(col, row, &rects);
        self.footer.handle_hover(col, row) | target
    }

    fn hover_rects(&self) -> Vec<Rect> {
        match self.mode {
            Mode::Browse => super::target_rects(&self.row_rects),
            Mode::Adding => self.field_rects.clone(),
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent, write_block: Option<&str>) -> DialogResult<()> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => DialogResult::Cancel,
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.items.is_empty() {
                    self.selected = (self.selected + 1).min(self.items.len() - 1);
                }
                DialogResult::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                DialogResult::Continue
            }
            KeyCode::Char('a') => {
                self.enter_add_mode(false);
                DialogResult::Continue
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(project) = self.items.get(self.selected).cloned() {
                    if let Some(reason) = write_block {
                        self.error = Some(reason.to_owned());
                        return DialogResult::Continue;
                    }
                    match projects::remove(&self.profile, project.scope, &project.name) {
                        Ok(_) => {
                            self.info = Some(format!("Removed '{}'", project.name));
                            self.reload();
                        }
                        Err(e) => self.error = Some(format!("Remove failed: {}", e)),
                    }
                }
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    fn handle_add_key(&mut self, key: KeyEvent, write_block: Option<&str>) -> DialogResult<()> {
        match key.code {
            KeyCode::Esc => {
                if self.close_on_add_cancel {
                    return DialogResult::Cancel;
                }
                self.mode = Mode::Browse;
                self.error = None;
                self.close_on_add_cancel = false;
                DialogResult::Continue
            }
            KeyCode::Tab => {
                self.add_focused = super::cycle_focus(self.add_focused, 8, false);
                DialogResult::Continue
            }
            KeyCode::BackTab => {
                self.add_focused = super::cycle_focus(self.add_focused, 8, true);
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.add_focused == 2 => {
                self.add_scope = match self.add_scope {
                    ProjectScope::Global => ProjectScope::Profile,
                    ProjectScope::Profile => ProjectScope::Global,
                };
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.add_focused == 3 => {
                self.add_allow_override = !self.add_allow_override;
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char(' ') if self.add_focused == 4 => {
                self.add_worktree_override = match self.add_worktree_override {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Left if self.add_focused == 4 => {
                self.add_worktree_override = match self.add_worktree_override {
                    None => Some(false),
                    Some(false) => Some(true),
                    Some(true) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char(' ') if self.add_focused == 5 => {
                self.add_smart_rename_override = match self.add_smart_rename_override {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Left if self.add_focused == 5 => {
                self.add_smart_rename_override = match self.add_smart_rename_override {
                    None => Some(false),
                    Some(false) => Some(true),
                    Some(true) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char(' ') if self.add_focused == 6 => {
                self.add_sandbox_override = match self.add_sandbox_override {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Left if self.add_focused == 6 => {
                self.add_sandbox_override = match self.add_sandbox_override {
                    None => Some(false),
                    Some(false) => Some(true),
                    Some(true) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if self.add_focused == 7 => {
                let position = self
                    .add_default_tool
                    .as_ref()
                    .and_then(|name| self.tools.iter().position(|t| t == name))
                    .map_or(0, |i| i + 1);
                let next =
                    super::cycle_focus(position, self.tools.len() + 1, key.code == KeyCode::Left);
                self.add_default_tool = next.checked_sub(1).map(|i| self.tools[i].clone());
                DialogResult::Continue
            }
            KeyCode::Enter => {
                let path = self.add_input.value().trim().to_string();
                if path.is_empty() {
                    self.error = Some("Path required".into());
                    return DialogResult::Continue;
                }
                let path_buf = std::path::PathBuf::from(&path);
                let canonical = path_buf.canonicalize().unwrap_or_else(|_| path_buf.clone());
                // Non-git directories are allowed; sessions run in place.
                if !canonical.is_dir() {
                    self.error = Some(format!(
                        "Path does not exist or is not a directory: {}",
                        canonical.display()
                    ));
                    return DialogResult::Continue;
                }
                let base_name = canonical
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "project".to_string());
                let name = crate::session::projects::unique_name(
                    &self.profile,
                    self.add_scope,
                    &base_name,
                );
                let base_branch = {
                    let b = self.add_base_branch.value().trim();
                    if b.is_empty() {
                        None
                    } else {
                        Some(b.to_string())
                    }
                };
                let overrides = crate::session::projects::ProjectOverrides {
                    worktree_enabled: self.add_worktree_override,
                    smart_rename: self.add_smart_rename_override,
                    sandbox_enabled: self.add_sandbox_override,
                    default_tool: self.add_default_tool.clone(),
                    ..Default::default()
                };
                let project =
                    Project::new(name.clone(), canonical.to_string_lossy(), self.add_scope)
                        .with_base_branch(base_branch)
                        .with_overrides(overrides);
                let is_git = project.is_git();
                if let Some(reason) = write_block {
                    self.error = Some(reason.to_owned());
                    return DialogResult::Continue;
                }
                match projects::add(
                    &self.profile,
                    self.add_scope,
                    project,
                    self.add_allow_override,
                ) {
                    Ok(committed) => {
                        let saved = &committed.projects[committed.result];
                        self.info = Some(format!(
                            "Added '{}' [{}]",
                            saved.name,
                            self.add_scope.as_str()
                        ));
                        self.mode = Mode::Browse;
                        self.add_input = Input::default();
                        self.add_base_branch = Input::default();
                        self.close_on_add_cancel = false;
                        self.reload();
                        if !is_git {
                            self.maybe_warn_non_git(&saved.name);
                        }
                    }
                    Err(e) => self.error = Some(format!("Add failed: {}", e)),
                }
                DialogResult::Continue
            }
            _ => {
                if !key.modifiers.contains(KeyModifiers::CONTROL) {
                    match self.add_focused {
                        0 => self
                            .add_input
                            .handle_event(&crossterm::event::Event::Key(key)),
                        1 => self
                            .add_base_branch
                            .handle_event(&crossterm::event::Event::Key(key)),
                        _ => None,
                    };
                }
                DialogResult::Continue
            }
        }
    }

    /// Show the one-time "not a git repository" notice unless the latch in
    /// `state.toml` says it was seen. Read through `AppStateConfig::load()`
    /// rather than the merged config, so a malformed `config.toml` cannot
    /// block it; a corrupt `state.toml` re-shows the notice and declines to
    /// write, leaving the file for the user to fix.
    fn maybe_warn_non_git(&mut self, project_name: &str) {
        let state = crate::session::config::AppStateConfig::load().ok();
        if state.is_some_and(|s| s.has_seen_non_git_project_warning) {
            return;
        }
        self.non_git_notice = Some(InfoDialog::sized_to_fit(
            "Not a Git Repository",
            &format!(
                "'{project_name}' isn't a git repository. Agent sessions will open \
                 directly in this folder. Git features (a separate worktree per \
                 session, branches, and the diff view) won't be available here."
            ),
        ));
        let _ = update_app_state(|state| {
            state.has_seen_non_git_project_warning = true;
        });
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dialog_width: u16 = 76;
        let list_height: u16 = (self.items.len() as u16).clamp(3, 12);
        let adding_extra: u16 = if matches!(self.mode, Mode::Adding) {
            6
        } else {
            0
        };
        let dialog_height: u16 = list_height + 9 + adding_extra;
        let block = super::dialog_block(" Projects ", theme);
        let (_, inner) =
            super::render_dialog_frame(frame, area, dialog_width, dialog_height, block);

        let constraints = vec![
            Constraint::Length(list_height),
            Constraint::Length(1),
            Constraint::Length(if matches!(self.mode, Mode::Adding) {
                9
            } else {
                1
            }),
            Constraint::Min(1),
        ];
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);

        self.row_rects.clear();
        self.field_rects.clear();
        if self.items.is_empty() {
            let p = Paragraph::new("No registered projects. Press 'a' to add one.")
                .style(Style::default().fg(theme.dimmed));
            frame.render_widget(p, chunks[0]);
        } else {
            let lines: Vec<Line> = self
                .items
                .iter()
                .enumerate()
                .map(|(idx, project)| {
                    let style = if idx == self.selected {
                        Style::default().fg(theme.accent).bold()
                    } else {
                        Style::default().fg(theme.text)
                    };
                    let scope_style = if idx == self.selected {
                        Style::default().fg(theme.accent)
                    } else {
                        Style::default().fg(theme.dimmed)
                    };
                    let mut spans = vec![
                        Span::styled(if idx == self.selected { "› " } else { "  " }, style),
                        Span::styled(project.name.clone(), style),
                        Span::raw(" "),
                        Span::styled(format!("[{}]", project.scope.as_str()), scope_style),
                        Span::raw("  "),
                        Span::styled(project.path.clone(), Style::default().fg(theme.dimmed)),
                    ];
                    if let Some(base) = &project.default_base_branch {
                        spans.push(Span::styled(
                            format!("  base:{}", base),
                            Style::default().fg(theme.dimmed),
                        ));
                    }
                    Line::from(spans)
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), chunks[0]);
            let list = chunks[0];
            self.row_rects = (0..self.items.len().min(list.height as usize))
                .map(|i| (i, Rect::new(list.x, list.y + i as u16, list.width, 1)))
                .collect();
        }

        frame.render_widget(
            Paragraph::new("─".repeat(inner.width as usize))
                .style(Style::default().fg(theme.dimmed)),
            chunks[1],
        );

        match self.mode {
            Mode::Browse => {
                let mut spans = vec![];
                if let Some(err) = &self.error {
                    spans.push(Span::styled(err.clone(), Style::default().fg(theme.error)));
                } else if let Some(info) = &self.info {
                    spans.push(Span::styled(
                        info.clone(),
                        Style::default().fg(theme.accent),
                    ));
                }
                frame.render_widget(Paragraph::new(Line::from(spans)), chunks[2]);
            }
            Mode::Adding => {
                let path_label_style = if self.add_focused == 0 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let path_line = Line::from(vec![
                    Span::styled("Path: ", path_label_style),
                    Span::styled(
                        self.add_input.value().to_string(),
                        Style::default().fg(theme.text),
                    ),
                    if self.add_focused == 0 {
                        Span::styled("█", Style::default().fg(theme.accent))
                    } else {
                        Span::raw("")
                    },
                ]);
                let base_label_style = if self.add_focused == 1 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let base_line = Line::from(vec![
                    Span::styled("Base branch: ", base_label_style),
                    Span::styled(
                        self.add_base_branch.value().to_string(),
                        Style::default().fg(theme.text),
                    ),
                    if self.add_focused == 1 {
                        Span::styled("█", Style::default().fg(theme.accent))
                    } else if self.add_base_branch.value().is_empty() {
                        Span::styled("(auto-detect)", Style::default().fg(theme.dimmed))
                    } else {
                        Span::raw("")
                    },
                ]);
                let scope_label_style = if self.add_focused == 2 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let scope_value = match self.add_scope {
                    ProjectScope::Global => "global (all profiles)",
                    ProjectScope::Profile => "profile-only",
                };
                let scope_line = Line::from(vec![
                    Span::styled("Scope: ", scope_label_style),
                    Span::styled(
                        format!("< {} >", scope_value),
                        Style::default().fg(theme.accent).bold(),
                    ),
                ]);
                let override_label_style = if self.add_focused == 3 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let override_box = if self.add_allow_override {
                    "[x]"
                } else {
                    "[ ]"
                };
                let override_line = Line::from(vec![
                    Span::styled("Override: ", override_label_style),
                    Span::styled(
                        format!("{} allow shadowing other scope", override_box),
                        Style::default().fg(theme.accent).bold(),
                    ),
                ]);
                let worktree_label_style = if self.add_focused == 4 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let worktree_value = match self.add_worktree_override {
                    None => "(use global default)".to_string(),
                    Some(true) => "on".to_string(),
                    Some(false) => "off".to_string(),
                };
                let worktree_line = Line::from(vec![
                    Span::styled("Worktree default: ", worktree_label_style),
                    Span::styled(
                        format!("< {} >", worktree_value),
                        Style::default().fg(theme.accent).bold(),
                    ),
                ]);
                let smart_rename_label_style = if self.add_focused == 5 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let smart_rename_value = match self.add_smart_rename_override {
                    None => "(use global default)".to_string(),
                    Some(true) => "on".to_string(),
                    Some(false) => "off".to_string(),
                };
                let smart_rename_line = Line::from(vec![
                    Span::styled("Smart rename: ", smart_rename_label_style),
                    Span::styled(
                        format!("< {} >", smart_rename_value),
                        Style::default().fg(theme.accent).bold(),
                    ),
                ]);
                let sandbox_label_style = if self.add_focused == 6 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let sandbox_value = match self.add_sandbox_override {
                    None => "(use global default)".to_string(),
                    Some(true) => "on".to_string(),
                    Some(false) => "off".to_string(),
                };
                let sandbox_line = Line::from(vec![
                    Span::styled("Start in container: ", sandbox_label_style),
                    Span::styled(
                        format!("< {} >", sandbox_value),
                        Style::default().fg(theme.accent).bold(),
                    ),
                ]);
                let default_agent_label_style = if self.add_focused == 7 {
                    Style::default().fg(theme.accent).underlined()
                } else {
                    Style::default().fg(theme.text)
                };
                let default_agent_value = self
                    .add_default_tool
                    .as_deref()
                    .unwrap_or("(use profile default)");
                let default_agent_line = Line::from(vec![
                    Span::styled("Default agent: ", default_agent_label_style),
                    Span::styled(
                        format!("< {} >", default_agent_value),
                        Style::default().fg(theme.accent).bold(),
                    ),
                ]);
                let mut lines = vec![
                    path_line,
                    base_line,
                    scope_line,
                    override_line,
                    worktree_line,
                    smart_rename_line,
                    sandbox_line,
                    default_agent_line,
                ];
                if let Some(err) = &self.error {
                    lines.push(Line::from(Span::styled(
                        err.clone(),
                        Style::default().fg(theme.error),
                    )));
                }
                frame.render_widget(Paragraph::new(lines), chunks[2]);
                // Each field owns a row in chunks[2], offset by its index.
                let row = |offset: u16| Rect {
                    y: chunks[2].y.saturating_add(offset),
                    height: 1,
                    ..chunks[2]
                };
                self.field_rects = (0..8).map(row).collect();
                if self.add_focused == 0 {
                    set_prefixed_input_cursor_position(frame, row(0), "Path: ", &self.add_input);
                } else if self.add_focused == 1 {
                    set_prefixed_input_cursor_position(
                        frame,
                        row(1),
                        "Base branch: ",
                        &self.add_base_branch,
                    );
                }
            }
        }

        if let Some(rect) = self.hover.current_in(&self.hover_rects()) {
            paint_hover_bg(frame, rect, theme.selection);
        }

        let hints: &[(&str, &str, KeyCode)] = match self.mode {
            Mode::Browse => &[
                ("a", "add", KeyCode::Char('a')),
                ("d", "remove", KeyCode::Char('d')),
                ("j/k", "move", KeyCode::Null),
                ("q/Esc", "close", KeyCode::Esc),
            ],
            Mode::Adding => &[
                ("Tab", "next", KeyCode::Tab),
                ("Space/←/→", "toggle", KeyCode::Null),
                ("Enter", "save", KeyCode::Enter),
                ("Esc", "cancel", KeyCode::Esc),
            ],
        };
        self.footer
            .render(frame, chunks[3], theme, hints, Alignment::Left);

        // Rendered last so the notice sits on top of the dialog body.
        if let Some(notice) = &mut self.non_git_notice {
            notice.render(frame, area, theme);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use serial_test::serial;
    use tempfile::tempdir;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Point HOME/XDG_CONFIG_HOME at `temp` for the test body. The returned
    /// guard holds the process-global env lock and restores the prior env on
    /// Drop, so it must be bound for the whole body.
    fn isolate_home(temp: &std::path::Path) -> crate::session::test_support::HomeGuard {
        crate::session::test_support::isolate_home(temp)
    }

    /// Add `dir`: enter add mode, set the path input directly, submit.
    fn add_dir(dialog: &mut ProjectsDialog, dir: &std::path::Path) {
        dialog.handle_key(key(KeyCode::Char('a')), None);
        dialog.add_input = Input::new(dir.to_string_lossy().to_string());
        dialog.handle_key(key(KeyCode::Enter), None);
    }

    #[test]
    #[serial]
    fn non_git_add_shows_notice_once_then_latches() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());

        let mut dialog = ProjectsDialog::new("test");

        // First non-git add pops the one-time notice.
        let plain = temp.path().join("plain-one");
        std::fs::create_dir_all(&plain).unwrap();
        add_dir(&mut dialog, &plain);
        let notice = dialog
            .non_git_notice
            .as_ref()
            .expect("non-git add should show the notice");
        assert_eq!(notice.title(), "Not a Git Repository");

        // Enter dismisses it.
        dialog.handle_key(key(KeyCode::Enter), None);
        assert!(dialog.non_git_notice.is_none(), "Enter should dismiss");

        // A second non-git add does not re-show it: the persisted flag latched.
        let plain2 = temp.path().join("plain-two");
        std::fs::create_dir_all(&plain2).unwrap();
        add_dir(&mut dialog, &plain2);
        assert!(
            dialog.non_git_notice.is_none(),
            "notice must not repeat once seen"
        );
    }

    /// A `state.toml` that fails to parse must not be clobbered when a
    /// non-git project is added: `update_app_state` skips the write on load
    /// failure, and the notice still shows (harmless to repeat, since we
    /// can't confirm the latch).
    #[test]
    #[serial]
    fn malformed_state_toml_is_not_clobbered_on_non_git_add() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());

        // First add sets the latch, creating a real state.toml.
        let mut dialog = ProjectsDialog::new("test");
        let first = temp.path().join("first");
        std::fs::create_dir_all(&first).unwrap();
        add_dir(&mut dialog, &first);
        let state_path = crate::session::config::state_path().expect("state path");
        assert!(state_path.exists(), "first add should write state.toml");

        // Corrupt it so AppStateConfig::load() returns Err.
        let garbage = "this is = not ] valid [[ toml";
        std::fs::write(&state_path, garbage).unwrap();

        // A second non-git add must NOT overwrite the corrupt file...
        let mut dialog = ProjectsDialog::new("test");
        let second = temp.path().join("second");
        std::fs::create_dir_all(&second).unwrap();
        add_dir(&mut dialog, &second);
        assert_eq!(
            std::fs::read_to_string(&state_path).unwrap(),
            garbage,
            "malformed state.toml must be left untouched"
        );
        // ...and, unable to confirm the latch, it shows the notice.
        assert!(
            dialog.non_git_notice.is_some(),
            "notice should show when the latch can't be read"
        );
    }

    #[test]
    #[serial]
    fn clicks_select_rows_toggle_form_fields_and_press_hints() {
        use crate::tui::dialogs::test_render::{draw, find};
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        for name in ["alpha", "beta"] {
            let dir = temp.path().join(name);
            std::fs::create_dir_all(dir.join(".git")).unwrap();
            let mut d = ProjectsDialog::new("test");
            add_dir(&mut d, &dir);
        }

        let mut d = ProjectsDialog::new("test");
        let buf = draw(100, 40, |f, theme| d.render(f, f.area(), theme));
        let (x, y) = find(&buf, "beta [");
        assert!(d.handle_hover(x, y));
        assert_eq!(d.selected, 0, "hover never retargets `d remove`");
        assert_eq!(d.handle_click(x, y), None);
        assert_eq!(d.selected, 1);
        let (x, y) = find(&buf, "a add");
        assert_eq!(
            d.handle_click(x, y).map(|k| k.code),
            Some(KeyCode::Char('a'))
        );

        d.handle_key(key(KeyCode::Char('a')), None);
        let buf = draw(100, 40, |f, theme| d.render(f, f.area(), theme));
        let (x, y) = find(&buf, "Scope:");
        assert_eq!(d.handle_click(x, y), None);
        assert_eq!(d.add_focused, 2);
        assert!(
            d.add_scope == ProjectScope::Profile,
            "a click flips like Space"
        );
        let (x, y) = find(&buf, "Path:");
        d.handle_click(x, y);
        assert_eq!(d.add_focused, 0);
        let (x, y) = find(&buf, "Esc cancel");
        assert_eq!(d.handle_click(x, y).map(|k| k.code), Some(KeyCode::Esc));
    }

    #[test]
    #[serial]
    fn add_form_sets_worktree_override_on_submit() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let repo = temp.path().join("overridden");
        std::fs::create_dir_all(&repo).unwrap();

        let mut dialog = ProjectsDialog::new("test");
        dialog.handle_key(key(KeyCode::Char('a')), None);
        dialog.add_input = Input::new(repo.to_string_lossy().to_string());
        // Tab from path(0) -> base(1) -> scope(2) -> allow_override(3) -> worktree_override(4).
        for _ in 0..4 {
            dialog.handle_key(key(KeyCode::Tab), None);
        }
        assert_eq!(dialog.add_focused, 4);
        dialog.handle_key(key(KeyCode::Right), None); // None -> Some(true)
        dialog.handle_key(key(KeyCode::Enter), None);

        let saved = crate::session::projects::load_global().expect("load global");
        let project = saved
            .iter()
            .find(|p| p.name == "overridden")
            .expect("project should be saved");
        assert_eq!(project.overrides.worktree_enabled, Some(true));
        assert_eq!(project.overrides.smart_rename, None);
    }

    #[test]
    #[serial]
    fn add_form_sets_sandbox_override_on_submit() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let repo = temp.path().join("boxed");
        std::fs::create_dir_all(&repo).unwrap();

        let mut dialog = ProjectsDialog::new("test");
        dialog.handle_key(key(KeyCode::Char('a')), None);
        dialog.add_input = Input::new(repo.to_string_lossy().to_string());
        dialog.handle_key(key(KeyCode::BackTab), None);
        dialog.handle_key(key(KeyCode::BackTab), None);
        assert_eq!(dialog.add_focused, 6);
        dialog.handle_key(key(KeyCode::Left), None); // None -> Some(false)
        dialog.handle_key(key(KeyCode::Enter), None);

        let saved = crate::session::projects::load_global().expect("load global");
        let project = saved
            .iter()
            .find(|p| p.name == "boxed")
            .expect("project should be saved");
        assert_eq!(project.overrides.sandbox_enabled, Some(false));
        assert_eq!(project.overrides.worktree_enabled, None);
    }

    #[test]
    #[serial]
    fn add_form_worktree_override_left_cycles_opposite_of_right() {
        // The rendered `< value >` chevrons promise Left/Right go opposite
        // directions; Left from None must land on Some(false), the reverse of
        // what Right/Space give (Some(true)).
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let repo = temp.path().join("left-cycle");
        std::fs::create_dir_all(&repo).unwrap();

        let mut dialog = ProjectsDialog::new("test");
        dialog.handle_key(key(KeyCode::Char('a')), None);
        dialog.add_input = Input::new(repo.to_string_lossy().to_string());
        for _ in 0..4 {
            dialog.handle_key(key(KeyCode::Tab), None);
        }
        assert_eq!(dialog.add_focused, 4);
        dialog.handle_key(key(KeyCode::Left), None);
        assert_eq!(dialog.add_worktree_override, Some(false));
    }

    fn tab_to_default_agent(dialog: &mut ProjectsDialog) {
        for _ in 0..7 {
            dialog.handle_key(key(KeyCode::Tab), None);
        }
        assert_eq!(dialog.add_focused, 7);
    }

    fn drawn(dialog: &mut ProjectsDialog) -> String {
        use crate::tui::dialogs::test_render::{draw, text};
        text(&draw(100, 40, |f, theme| dialog.render(f, f.area(), theme)))
    }

    #[test]
    #[serial]
    fn add_form_default_agent_steps_through_profile_default_then_tools_and_wraps() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let tools = crate::tmux::AvailableTools::with_tools(&["claude", "codex"]);

        let mut dialog = ProjectsDialog::new("test").with_tools(&tools);
        dialog.handle_key(key(KeyCode::Char('a')), None);
        tab_to_default_agent(&mut dialog);
        assert!(drawn(&mut dialog).contains("Default agent: < (use profile default) >"));

        let steps = [
            (KeyCode::Right, Some("claude")),
            (KeyCode::Right, Some("codex")),
            (KeyCode::Right, None),
            (KeyCode::Char(' '), Some("claude")),
            (KeyCode::Left, None),
            (KeyCode::Left, Some("codex")),
            (KeyCode::Left, Some("claude")),
        ];
        for (code, expected) in steps {
            dialog.handle_key(key(code), None);
            assert_eq!(
                dialog.add_default_tool.as_deref(),
                expected,
                "after {code:?}"
            );
        }
        assert!(drawn(&mut dialog).contains("Default agent: < claude >"));
    }

    #[test]
    #[serial]
    fn add_form_saves_picked_default_agent_and_omits_it_on_profile_default() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let tools = crate::tmux::AvailableTools::with_tools(&["claude", "codex"]);

        let cases = [("with-agent", 2, Some("codex")), ("without-agent", 0, None)];
        for (name, rights, expected) in cases {
            let repo = temp.path().join(name);
            std::fs::create_dir_all(&repo).unwrap();

            let mut dialog = ProjectsDialog::new("test").with_tools(&tools);
            dialog.handle_key(key(KeyCode::Char('a')), None);
            dialog.add_input = Input::new(repo.to_string_lossy().to_string());
            tab_to_default_agent(&mut dialog);
            for _ in 0..rights {
                dialog.handle_key(key(KeyCode::Right), None);
            }
            dialog.handle_key(key(KeyCode::Enter), None);

            let saved = crate::session::projects::load_merged("test").expect("load projects");
            let project = saved
                .iter()
                .find(|p| p.name == name)
                .unwrap_or_else(|| panic!("{name} should be saved"));
            assert_eq!(
                project.overrides.default_tool.as_deref(),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    #[serial]
    fn add_form_default_agent_with_no_tools_stays_on_profile_default_and_still_saves() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let repo = temp.path().join("no-tools");
        std::fs::create_dir_all(&repo).unwrap();
        let tools = crate::tmux::AvailableTools::with_tools(&[]);

        let mut dialog = ProjectsDialog::new("test").with_tools(&tools);
        dialog.handle_key(key(KeyCode::Char('a')), None);
        dialog.add_input = Input::new(repo.to_string_lossy().to_string());
        tab_to_default_agent(&mut dialog);
        let row = "Default agent: < (use profile default) >";
        assert!(drawn(&mut dialog).contains(row));

        for code in [KeyCode::Char(' '), KeyCode::Left, KeyCode::Right] {
            dialog.handle_key(key(code), None);
            assert_eq!(dialog.add_default_tool, None, "after {code:?}");
            assert!(drawn(&mut dialog).contains(row), "after {code:?}");
        }

        dialog.handle_key(key(KeyCode::Enter), None);
        let saved = crate::session::projects::load_merged("test").expect("load projects");
        let project = saved
            .iter()
            .find(|p| p.name == "no-tools")
            .expect("project should be saved");
        assert_eq!(project.overrides.default_tool, None);
    }

    #[test]
    #[serial]
    fn git_add_shows_no_notice() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());

        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git2::Repository::init(&repo).expect("git init");

        let mut dialog = ProjectsDialog::new("test");
        add_dir(&mut dialog, &repo);
        assert!(
            dialog.non_git_notice.is_none(),
            "a git repo add should not warn"
        );
    }

    #[test]
    #[serial]
    fn current_policy_blocks_keyboard_mouse_and_automatic_add_without_losing_form() {
        use crate::tui::dialogs::test_render::{draw, find};
        let temporary = tempdir().unwrap();
        let _home = isolate_home(temporary.path());
        let repo = temporary.path().join("policy-repo");
        git2::Repository::init(&repo).unwrap();
        let registry = crate::session::get_app_dir().unwrap().join("projects.json");
        for automatic in [false, true] {
            for mouse in [false, true] {
                let mut dialog = if automatic {
                    ProjectsDialog::new_adding("test")
                } else {
                    ProjectsDialog::new("test")
                };
                if !automatic {
                    dialog.handle_key(key(KeyCode::Char('a')), None);
                }
                dialog.add_input = Input::new(repo.to_string_lossy().into_owned());
                dialog.add_base_branch = Input::new("release/preserved".into());
                dialog.add_scope = ProjectScope::Global;
                dialog.add_allow_override = true;
                dialog.add_worktree_override = Some(false);
                dialog.add_smart_rename_override = Some(true);
                dialog.add_sandbox_override = Some(false);
                let before = std::fs::read(&registry).ok();
                let input = if mouse {
                    let buffer = draw(110, 42, |frame, theme| {
                        dialog.render(frame, frame.area(), theme)
                    });
                    let (column, row) = find(&buffer, "Enter save");
                    dialog.handle_click(column, row).expect("mouse save action")
                } else {
                    key(KeyCode::Enter)
                };
                dialog.handle_key(input, Some("current runtime became read-only"));
                assert_eq!(std::fs::read(&registry).ok(), before);
                assert_eq!(dialog.add_input.value(), repo.to_str().unwrap());
                assert_eq!(dialog.add_base_branch.value(), "release/preserved");
                assert!(dialog.add_allow_override);
                assert_eq!(dialog.add_worktree_override, Some(false));
                assert_eq!(dialog.add_smart_rename_override, Some(true));
                assert_eq!(dialog.add_sandbox_override, Some(false));
                let buffer = draw(110, 42, |frame, theme| {
                    dialog.render(frame, frame.area(), theme)
                });
                find(&buffer, "current runtime became read-only");
            }
        }
        let mut dialog = ProjectsDialog::new_adding("test");
        dialog.add_input = Input::new(repo.to_string_lossy().into_owned());
        dialog.handle_key(key(KeyCode::Enter), None);
        let bytes = std::fs::read(&registry).unwrap();
        let selected = dialog.selected;
        for mouse in [false, true] {
            let input = if mouse {
                let buffer = draw(110, 42, |frame, theme| {
                    dialog.render(frame, frame.area(), theme)
                });
                let (column, row) = find(&buffer, "d remove");
                dialog.handle_click(column, row).unwrap()
            } else {
                key(KeyCode::Char('d'))
            };
            dialog.handle_key(input, Some("City Hall forbids local registry writes"));
            assert_eq!(std::fs::read(&registry).unwrap(), bytes);
            assert_eq!(dialog.selected, selected);
        }
    }
}
