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

/// The add form's rows, in Tab order; the last five show only while More options is open.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum AddField {
    Path,
    Scope,
    Override,
    More,
    BaseBranch,
    Worktree,
    Sandbox,
    SmartRename,
    DefaultAgent,
}

/// The configured values a project left on "global default" inherits, shown in brackets.
#[derive(Copy, Clone, Debug)]
struct GlobalDefaults {
    worktree: bool,
    sandbox: bool,
    smart_rename: bool,
}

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
    add_focused: AddField,
    /// More options unfolded; remembered in `state.toml` across dialogs.
    more_open: bool,
    /// First add-form row drawn when the form is taller than the dialog; follows focus.
    add_scroll: usize,
    /// `None` when the profile's config can't be read: the rows then say "global default" alone.
    globals: Option<GlobalDefaults>,
    error: Option<String>,
    info: Option<String>,
    /// One-time "git features unavailable" notice after registering a non-git
    /// directory, latched by `app_state.has_seen_non_git_project_warning`.
    non_git_notice: Option<InfoDialog>,
    /// Close the dialog when Esc cancels the add form opened from a direct flow.
    close_on_add_cancel: bool,
    /// `(item index, rect)` per drawn project row.
    row_rects: Vec<(usize, Rect)>,
    /// Add-form rows as drawn.
    field_rects: Vec<(AddField, Rect)>,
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
            add_focused: AddField::Path,
            more_open: crate::session::config::AppStateConfig::load()
                .is_ok_and(|state| state.projects_more_options.unwrap_or(false)),
            globals: crate::session::resolve_config(profile)
                .ok()
                .map(|config| GlobalDefaults {
                    worktree: config.worktree.enabled,
                    sandbox: config.sandbox.enabled_by_default,
                    smart_rename: config.session.smart_rename,
                }),
            error: None,
            info: None,
            non_git_notice: None,
            close_on_add_cancel: false,
            row_rects: Vec::new(),
            field_rects: Vec::new(),
            add_scroll: 0,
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
        self.add_focused = AddField::Path;
        self.add_scroll = 0;
        self.error = None;
        self.close_on_add_cancel = close_on_cancel;
    }

    pub fn with_tools(mut self, tools: &crate::tmux::AvailableTools) -> Self {
        self.tools = tools.for_profile(&self.profile).into_list();
        self
    }

    #[cfg(test)]
    pub(crate) fn default_agents(&self) -> &[String] {
        &self.tools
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
                if let Some(field) = super::hit(&self.field_rects, col, row) {
                    self.add_focused = field;
                    if !matches!(field, AddField::Path | AddField::BaseBranch) {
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
            Mode::Adding => super::target_rects(&self.field_rects),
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
            KeyCode::Tab | KeyCode::BackTab => {
                let fields = self.add_fields();
                let at = fields
                    .iter()
                    .position(|f| *f == self.add_focused)
                    .unwrap_or(0);
                let next = super::cycle_focus(at, fields.len(), key.code == KeyCode::BackTab);
                self.add_focused = fields[next];
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.add_focused == AddField::Scope =>
            {
                self.add_scope = match self.add_scope {
                    ProjectScope::Global => ProjectScope::Profile,
                    ProjectScope::Profile => ProjectScope::Global,
                };
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.add_focused == AddField::Override =>
            {
                self.add_allow_override = !self.add_allow_override;
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.add_focused == AddField::More =>
            {
                let open = match key.code {
                    KeyCode::Right => true,
                    KeyCode::Left => false,
                    _ => !self.more_open,
                };
                self.set_more_open(open);
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if matches!(
                    self.add_focused,
                    AddField::Worktree | AddField::Sandbox | AddField::SmartRename
                ) =>
            {
                let back = key.code == KeyCode::Left;
                let value = match self.add_focused {
                    AddField::Worktree => &mut self.add_worktree_override,
                    AddField::Sandbox => &mut self.add_sandbox_override,
                    _ => &mut self.add_smart_rename_override,
                };
                // None, on, off and back to None; Left walks it the other way.
                *value = match (*value, back) {
                    (None, false) | (Some(false), true) => Some(true),
                    (Some(true), false) | (None, true) => Some(false),
                    (Some(false), false) | (Some(true), true) => None,
                };
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.add_focused == AddField::DefaultAgent =>
            {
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
                        AddField::Path => self
                            .add_input
                            .handle_event(&crossterm::event::Event::Key(key)),
                        AddField::BaseBranch => self
                            .add_base_branch
                            .handle_event(&crossterm::event::Event::Key(key)),
                        _ => None,
                    };
                }
                DialogResult::Continue
            }
        }
    }

    /// The rows Tab visits: the project itself, More options, and its rows while it is open.
    fn add_fields(&self) -> Vec<AddField> {
        let mut fields = vec![
            AddField::Path,
            AddField::Scope,
            AddField::Override,
            AddField::More,
        ];
        if self.more_open {
            fields.extend([
                AddField::BaseBranch,
                AddField::Worktree,
                AddField::Sandbox,
                AddField::SmartRename,
                AddField::DefaultAgent,
            ]);
        }
        fields
    }

    /// Fold or unfold More options, and remember it the way New Session remembers its own.
    fn set_more_open(&mut self, open: bool) {
        if self.more_open == open {
            return;
        }
        self.more_open = open;
        let _ = update_app_state(|state| state.projects_more_options = Some(open));
    }

    /// Folded More options' one line: what is set, in the rows' order, then what follows the
    /// global defaults. The web Edit project dialog writes the same line.
    fn more_summary(&self) -> String {
        self.summary_with_base(self.add_base_branch.value().trim())
    }

    /// The summary within `width` columns: only the base branch gives way, its name ending in
    /// "…", or the whole part once "base …" no longer fits, so ": global" stays readable.
    fn more_summary_within(&self, width: usize) -> String {
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let full = self.more_summary();
        let base = self.add_base_branch.value().trim();
        if full.width() <= width || base.is_empty() {
            return full;
        }
        let Some(room) = width.checked_sub(full.width() - base.width() + 1) else {
            return self.summary_with_base("");
        };
        let mut short = String::new();
        let mut used = 0;
        for c in base.chars() {
            used += c.width().unwrap_or(0);
            if used > room {
                break;
            }
            short.push(c);
        }
        short.push('\u{2026}');
        self.summary_with_base(&short)
    }

    fn summary_with_base(&self, base: &str) -> String {
        let mut parts = Vec::new();
        if !base.is_empty() {
            parts.push(format!("base {base}"));
        }
        let mut inherited = Vec::new();
        for (name, value) in [
            ("worktree", self.add_worktree_override),
            ("container", self.add_sandbox_override),
            ("rename", self.add_smart_rename_override),
        ] {
            match value {
                Some(on) => parts.push(format!("{name} {}", if on { "on" } else { "off" })),
                None => inherited.push(name),
            }
        }
        if let Some(tool) = &self.add_default_tool {
            parts.push(format!("agent {tool}"));
        }
        if let Some((last, rest)) = inherited.split_last() {
            let list = if rest.is_empty() {
                last.to_string()
            } else {
                format!("{} and {last}", rest.join(", "))
            };
            parts.push(format!("{list}: global"));
        }
        parts.join(" \u{b7} ")
    }

    /// A tri-state row's value: on, off, or the global default with its value when known. Global
    /// scope reaches every profile's config, so only Profile scope can name the value.
    fn override_text(
        &self,
        value: Option<bool>,
        global: impl Fn(&GlobalDefaults) -> bool,
    ) -> String {
        let on_off = |on: bool| if on { "on" } else { "off" };
        match (value, self.globals) {
            (Some(on), _) => on_off(on).to_string(),
            (None, Some(globals)) if self.add_scope == ProjectScope::Profile => {
                format!("global default ({})", on_off(global(&globals)))
            }
            (None, _) => "global default".to_string(),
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
        if matches!(self.mode, Mode::Adding) {
            self.render_add(frame, area, theme);
        } else {
            self.render_browse(frame, area, theme);
        }
        if let Some(rect) = self.hover.current_in(&self.hover_rects()) {
            paint_hover_bg(frame, rect, theme.selection);
        }
        // Rendered last so the notice sits on top of the dialog body.
        if let Some(notice) = &mut self.non_git_notice {
            notice.render(frame, area, theme);
        }
    }

    fn render_browse(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dialog_width: u16 = 76;
        let list_height: u16 = (self.items.len() as u16).clamp(3, 12);
        let dialog_height: u16 = list_height + 9;
        let block = super::dialog_block(" Projects ", theme);
        let (_, inner) =
            super::render_dialog_frame(frame, area, dialog_width, dialog_height, block);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(list_height),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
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
        let hints: &[(&str, &str, KeyCode)] = &[
            ("a", "add", KeyCode::Char('a')),
            ("d", "remove", KeyCode::Char('d')),
            ("j/k", "move", KeyCode::Null),
            ("q/Esc", "close", KeyCode::Esc),
        ];
        self.footer
            .render(frame, chunks[3], theme, hints, Alignment::Left);
    }

    /// The add form on its own, titled "Add project": the project itself, then More options
    /// folding what new sessions here inherit. A blank line separates rows, as in New Session.
    fn render_add(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let label = |focused: bool| {
            if focused {
                Style::default().fg(theme.accent).underlined()
            } else {
                Style::default().fg(theme.text)
            }
        };
        let value = Style::default().fg(theme.accent).bold();
        let dim = Style::default().fg(theme.dimmed);
        let cycler = |text: &str| Span::styled(format!("< {text} >"), value);
        let focused = self.add_focused;
        let dialog_width: u16 = 76;
        // borders (2) and margins (2)
        let inner_width = usize::from(dialog_width.min(area.width).saturating_sub(4));

        // (row, its field when it takes focus), a blank line between rows.
        let mut rows: Vec<(Line, Option<AddField>)> = Vec::new();
        let row =
            |rows: &mut Vec<(Line<'static>, Option<AddField>)>, line: Line<'static>, field| {
                if !rows.is_empty() {
                    rows.push((Line::default(), None));
                }
                rows.push((line, field));
            };
        let mut path = vec![
            Span::styled("Path: ", label(focused == AddField::Path)),
            Span::styled(
                self.add_input.value().to_string(),
                Style::default().fg(theme.text),
            ),
        ];
        if focused == AddField::Path {
            path.push(Span::styled("\u{2588}", Style::default().fg(theme.accent)));
        }
        row(&mut rows, Line::from(path), Some(AddField::Path));
        let scope = match self.add_scope {
            ProjectScope::Global => "global (all profiles)",
            ProjectScope::Profile => "profile-only",
        };
        row(
            &mut rows,
            Line::from(vec![
                Span::styled("Scope: ", label(focused == AddField::Scope)),
                cycler(scope),
            ]),
            Some(AddField::Scope),
        );
        let override_box = if self.add_allow_override {
            "[x]"
        } else {
            "[ ]"
        };
        row(
            &mut rows,
            Line::from(vec![
                Span::styled("Override: ", label(focused == AddField::Override)),
                Span::styled(format!("{override_box} allow shadowing other scope"), value),
            ]),
            Some(AddField::Override),
        );
        let more = if self.more_open {
            Line::from(vec![
                Span::styled(
                    "New sessions in this project",
                    label(focused == AddField::More),
                ),
                Span::styled(" \u{25be}", value),
            ])
        } else {
            let lead = "More options \u{25b8}  ";
            let summary = self.more_summary_within(
                inner_width.saturating_sub(unicode_width::UnicodeWidthStr::width(lead)),
            );
            Line::from(vec![
                Span::styled("More options", label(focused == AddField::More)),
                Span::styled(" \u{25b8}", value),
                Span::styled(format!("  {summary}"), dim),
            ])
        };
        row(&mut rows, more, Some(AddField::More));
        if self.more_open {
            let mut base = vec![
                Span::raw("  "),
                Span::styled("Base branch: ", label(focused == AddField::BaseBranch)),
                Span::styled(
                    self.add_base_branch.value().to_string(),
                    Style::default().fg(theme.text),
                ),
            ];
            if focused == AddField::BaseBranch {
                base.push(Span::styled("\u{2588}", Style::default().fg(theme.accent)));
            }
            if self.add_base_branch.value().is_empty() {
                base.push(Span::styled("global default, then the repo's", dim));
            }
            row(&mut rows, Line::from(base), Some(AddField::BaseBranch));
            rows.push((
                Line::from(Span::styled(
                    "  A branch picked for one session still wins.",
                    dim,
                )),
                None,
            ));
            for (field, name, text) in [
                (
                    AddField::Worktree,
                    "Worktree: ",
                    self.override_text(self.add_worktree_override, |g| g.worktree),
                ),
                (
                    AddField::Sandbox,
                    "Start in container: ",
                    self.override_text(self.add_sandbox_override, |g| g.sandbox),
                ),
                (
                    AddField::SmartRename,
                    "Smart rename: ",
                    self.override_text(self.add_smart_rename_override, |g| g.smart_rename),
                ),
            ] {
                row(
                    &mut rows,
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled(name, label(focused == field)),
                        cycler(&text),
                    ]),
                    Some(field),
                );
            }
            let agent = self
                .add_default_tool
                .as_deref()
                .unwrap_or("(use profile default)");
            row(
                &mut rows,
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled("Default agent: ", label(focused == AddField::DefaultAgent)),
                    cycler(agent),
                ]),
                Some(AddField::DefaultAgent),
            );
        }

        // rows, the gap line (an error, when there is one), the hints, margins (2) and borders (2)
        let dialog_height = rows.len() as u16 + 6;
        let block = super::dialog_block(" Add project ", theme);
        let (_, inner) =
            super::render_dialog_frame(frame, area, dialog_width, dialog_height, block);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(rows.len() as u16),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        let body = chunks[0];
        // A form taller than the dialog scrolls just enough to keep the focused row drawn.
        let shown = usize::from(body.height);
        if let Some(i) = rows.iter().position(|(_, field)| *field == Some(focused)) {
            if i < self.add_scroll {
                self.add_scroll = i;
            } else if i >= self.add_scroll + shown {
                self.add_scroll = i + 1 - shown;
            }
        }
        self.add_scroll = self.add_scroll.min(rows.len().saturating_sub(shown));
        let scroll = self.add_scroll;
        let at = |i: usize| Rect {
            y: body.y.saturating_add((i - scroll) as u16),
            height: 1,
            ..body
        };
        self.row_rects.clear();
        // Only drawn rows take clicks, so a clipped row never covers the hints.
        self.field_rects = rows
            .iter()
            .enumerate()
            .skip(scroll)
            .take(shown)
            .filter_map(|(i, (_, field))| field.map(|f| (f, at(i))))
            .collect();
        let cursor = |field: AddField| {
            self.field_rects
                .iter()
                .find(|(f, _)| *f == field)
                .map(|(_, r)| *r)
        };
        let path_rect = cursor(AddField::Path);
        let base_rect = cursor(AddField::BaseBranch);
        frame.render_widget(
            Paragraph::new(rows.into_iter().map(|(line, _)| line).collect::<Vec<_>>())
                .scroll((scroll as u16, 0)),
            body,
        );
        if let Some(err) = &self.error {
            frame.render_widget(
                Paragraph::new(Span::styled(err.clone(), Style::default().fg(theme.error))),
                chunks[1],
            );
        }
        match (focused, path_rect, base_rect) {
            (AddField::Path, Some(rect), _) => {
                set_prefixed_input_cursor_position(frame, rect, "Path: ", &self.add_input)
            }
            (AddField::BaseBranch, _, Some(rect)) => set_prefixed_input_cursor_position(
                frame,
                rect,
                "  Base branch: ",
                &self.add_base_branch,
            ),
            _ => {}
        }
        let hints: &[(&str, &str, KeyCode)] = &[
            ("Tab", "next", KeyCode::Tab),
            ("Space/\u{2190}/\u{2192}", "toggle", KeyCode::Null),
            ("Enter", "save", KeyCode::Enter),
            ("Esc", "cancel", KeyCode::Esc),
        ];
        self.footer
            .render(frame, chunks[2], theme, hints, Alignment::Left);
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

    /// Tabs until `field` has focus, failing rather than looping when Tab never reaches it.
    fn tab_to(dialog: &mut ProjectsDialog, field: AddField) {
        for _ in 0..10 {
            if dialog.add_focused == field {
                return;
            }
            dialog.handle_key(key(KeyCode::Tab), None);
        }
        panic!("Tab never reached {field:?}");
    }

    /// Tabs to More options, opens it with →, then Tabs on to `field` under it.
    fn focus_open(dialog: &mut ProjectsDialog, field: AddField) {
        tab_to(dialog, AddField::More);
        dialog.handle_key(key(KeyCode::Right), None);
        tab_to(dialog, field);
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
    fn add_form_sets_sandbox_override_on_submit() {
        let temp = tempdir().unwrap();
        let _home = isolate_home(temp.path());
        let repo = temp.path().join("boxed");
        std::fs::create_dir_all(&repo).unwrap();

        let mut dialog = ProjectsDialog::new("test");
        dialog.handle_key(key(KeyCode::Char('a')), None);
        dialog.add_input = Input::new(repo.to_string_lossy().to_string());
        focus_open(&mut dialog, AddField::Sandbox);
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

    fn saved_default_tool(name: &str) -> Option<String> {
        crate::session::projects::load_merged("test")
            .expect("load projects")
            .into_iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("{name} should be saved"))
            .overrides
            .default_tool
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
            focus_open(&mut dialog, AddField::DefaultAgent);
            for _ in 0..rights {
                dialog.handle_key(key(KeyCode::Right), None);
            }
            dialog.handle_key(key(KeyCode::Enter), None);

            assert_eq!(saved_default_tool(name).as_deref(), expected, "{name}");
        }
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
