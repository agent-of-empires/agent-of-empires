//! First-run walkthrough: what AoE is, how to start a session, a theme picker
//! with live preview, and the help shortcut. Gated on
//! `config.app_state.has_seen_welcome`.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Position;
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::acp::quickstart::{self, Plan};
use crate::session::AttachMode;
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::styles::{available_themes, Theme};

/// Outcome of the intro wizard. Each field is `Some` only when the user
/// reached its page, so a wizard skipped early overwrites nothing.
#[derive(Debug, Clone)]
pub struct IntroOutcome {
    pub final_theme: Option<String>,
    pub final_attach_mode: Option<AttachMode>,
    /// The Telemetry page's choice; the caller marks the opt-in prompt
    /// answered only when it is `Some`.
    pub telemetry_opt_in: Option<bool>,
    /// `acp.default_agent` picked on the Structured view page; the plan it came
    /// from already folded in detection, so it names an agent that can start.
    pub acp_default_agent: Option<String>,
    /// The gateway credential detection found when the chosen row is the
    /// bundled agent. The Daemon derives the model to pin from it, the same way
    /// `aoe setup` does: with only the Otari key the adapter's own default is an
    /// Anthropic id it has no credential for.
    pub acp_gateway_credential: Option<quickstart::GatewayCredential>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Welcome,
    Telemetry,
    FirstSession,
    StructuredDefault,
    AttachMode,
    ThemePicker,
    Done,
}

/// The footer button under the mouse, tinted without moving keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverButton {
    Skip,
    Back,
    Next,
}

/// Label and URL for each link row on the Welcome page, in render order.
const WELCOME_LINKS: [(&str, &str); 3] = [
    (
        "  Docs:      ",
        "https://www.agent-of-empires.com/docs/quick-start",
    ),
    ("  Tutorials: ", "https://www.youtube.com/@agent-of-empires"),
    ("  Discord:   ", "https://discord.gg/5N3QKX3f6s"),
];

impl Page {
    fn all() -> &'static [Page] {
        &[
            Page::Welcome,
            Page::Telemetry,
            Page::FirstSession,
            Page::StructuredDefault,
            Page::AttachMode,
            Page::ThemePicker,
            Page::Done,
        ]
    }
}

pub struct IntroDialog {
    /// Theme active when the dialog opened, restored if the user cancels so
    /// no half-picked preview outlives the wizard.
    original_theme: String,
    themes: Vec<String>,
    theme_cursor: usize,
    /// A theme choice persists only once the user has seen the page.
    theme_visited: bool,
    /// Theme to live-preview next tick; the home view consumes it.
    pending_preview: Option<String>,
    page_idx: usize,
    skip_button_area: Rect,
    back_button_area: Rect,
    next_button_area: Rect,
    /// Per-theme row rects, empty off the theme page.
    theme_row_areas: Vec<Rect>,

    /// Seeded to `LiveSend`, so new users keep the home list in view. Existing
    /// users never see the wizard and keep the historical `Tmux` default.
    attach_mode_cursor: AttachMode,
    /// An attach-mode choice persists only once the page has been seen.
    attach_mode_visited: bool,
    /// Rects for the LiveSend and Tmux options.
    attach_mode_areas: [Rect; 2],

    hovered_button: Option<HoverButton>,
    /// Hovered row on the ThemePicker page.
    hovered_theme_row: Option<usize>,
    /// Hovered option on the AttachMode page (0 = LiveSend, 1 = Tmux).
    hovered_attach_idx: Option<usize>,

    /// Telemetry stays off unless explicitly enabled here.
    telemetry_opt_in: bool,
    /// The telemetry choice persists only once the page has been seen.
    telemetry_visited: bool,
    telemetry_option_areas: [Rect; 2],
    /// Hovered option on the Telemetry page.
    hovered_telemetry_idx: Option<usize>,

    /// The default Structured view decision, from the shared planner.
    plan: Plan,
    /// The bundled default first, then every agent detected on the machine.
    agent_options: Vec<String>,
    agent_cursor: usize,
    /// A default-agent choice persists only once the page has been seen.
    structured_visited: bool,
    structured_option_areas: Vec<Rect>,
    hovered_structured_idx: Option<usize>,

    /// URL rects on the Welcome page, empty elsewhere.
    link_areas: Vec<(&'static str, Rect)>,
    hovered_link: Option<usize>,
    /// Clicked URL for the home view to open.
    pending_link: Option<&'static str>,
}

impl IntroDialog {
    /// `detection` comes from the TUI's detection worker: reading the host here
    /// would run the bundled adapter's node probe on the event loop.
    pub fn new(original_theme: impl Into<String>, detection: &quickstart::Detection) -> Self {
        let config = crate::session::config::Config::load_or_warn();
        Self::with_detection(original_theme, &config.acp, detection)
    }

    /// The wizard for an explicit configuration and detection, so tests never
    /// depend on the host's config or installed agents.
    fn with_detection(
        original_theme: impl Into<String>,
        acp: &crate::session::config::AcpConfig,
        detection: &quickstart::Detection,
    ) -> Self {
        let original_theme = original_theme.into();
        let themes = available_themes();
        let theme_cursor = themes
            .iter()
            .position(|t| t == &original_theme)
            .unwrap_or(0);
        // The default agent comes from the shared planner, so this wizard and
        // `aoe setup` cannot disagree. Installing the adapter needs consent the
        // wizard cannot ask for here, so the page names the command instead.
        let plan = quickstart::plan(detection, acp, false);
        // Only agents `[acp] allowed_agents` permits are offered: a saved
        // default the supervisor would refuse at launch is not a choice.
        let mut agent_options = Vec::new();
        if quickstart::agent_allowed(acp, quickstart::BUNDLED_AGENT) {
            agent_options.push(quickstart::BUNDLED_AGENT.to_string());
        }
        agent_options.extend(
            plan.alternatives
                .iter()
                .filter(|name| name.as_str() != quickstart::BUNDLED_AGENT)
                .cloned(),
        );
        // A default the user already set is preselected, never replaced.
        if !agent_options.contains(&plan.agent) && quickstart::agent_allowed(acp, &plan.agent) {
            agent_options.push(plan.agent.clone());
        }
        let agent_cursor = agent_options
            .iter()
            .position(|name| name == &plan.agent)
            .unwrap_or(0);
        Self {
            original_theme,
            themes,
            theme_cursor,
            theme_visited: false,
            pending_preview: None,
            page_idx: 0,
            skip_button_area: Rect::default(),
            back_button_area: Rect::default(),
            next_button_area: Rect::default(),
            theme_row_areas: Vec::new(),
            attach_mode_cursor: AttachMode::LiveSend,
            attach_mode_visited: false,
            attach_mode_areas: [Rect::default(), Rect::default()],
            hovered_button: None,
            hovered_theme_row: None,
            hovered_attach_idx: None,
            telemetry_opt_in: false,
            telemetry_visited: false,
            telemetry_option_areas: [Rect::default(), Rect::default()],
            hovered_telemetry_idx: None,
            plan,
            agent_options,
            agent_cursor,
            structured_visited: false,
            structured_option_areas: Vec::new(),
            hovered_structured_idx: None,
            link_areas: Vec::new(),
            hovered_link: None,
            pending_link: None,
        }
    }

    /// URL clicked since the last call, for the caller to open.
    pub fn take_pending_link(&mut self) -> Option<&'static str> {
        self.pending_link.take()
    }

    /// Theme to preview now, if the cursor moved since the last call.
    pub fn take_pending_preview(&mut self) -> Option<String> {
        self.pending_preview.take()
    }

    fn current_page(&self) -> Page {
        Page::all()[self.page_idx]
    }

    fn is_last_page(&self) -> bool {
        self.page_idx + 1 == Page::all().len()
    }

    fn advance(&mut self) -> Option<DialogResult<IntroOutcome>> {
        if self.is_last_page() {
            return Some(DialogResult::Submit(self.outcome()));
        }
        self.page_idx += 1;
        self.clear_page_hover();
        match self.current_page() {
            Page::ThemePicker => {
                self.theme_visited = true;
                self.queue_preview_current();
            }
            Page::AttachMode => {
                self.attach_mode_visited = true;
            }
            Page::Telemetry => {
                self.telemetry_visited = true;
            }
            Page::StructuredDefault => {
                self.structured_visited = true;
            }
            _ => {}
        }
        None
    }

    fn go_back(&mut self) {
        if self.page_idx > 0 {
            self.page_idx -= 1;
            self.clear_page_hover();
        }
    }

    fn cancel(&mut self) -> DialogResult<IntroOutcome> {
        if self.theme_visited && self.themes.get(self.theme_cursor) != Some(&self.original_theme) {
            self.pending_preview = Some(self.original_theme.clone());
        }
        DialogResult::Cancel
    }

    fn outcome(&self) -> IntroOutcome {
        // An identity SetTheme would clear the terminal on the next loop
        // iteration, which reads as a flash as the wizard closes.
        let final_theme = if self.theme_visited {
            self.themes
                .get(self.theme_cursor)
                .cloned()
                .filter(|name| name != &self.original_theme)
        } else {
            None
        };
        IntroOutcome {
            final_theme,
            final_attach_mode: if self.attach_mode_visited {
                Some(self.attach_mode_cursor)
            } else {
                None
            },
            telemetry_opt_in: if self.telemetry_visited {
                Some(self.telemetry_opt_in)
            } else {
                None
            },
            acp_default_agent: if self.structured_visited {
                self.agent_options.get(self.agent_cursor).cloned()
            } else {
                None
            },
            // Keyed off the chosen row, not the plan: the user can pick the
            // bundled agent on a machine whose configured default was another.
            // The credential is carried before any Otari key exists, so a user
            // who creates one afterwards reaches a turn on it without editing
            // configuration.
            acp_gateway_credential: if self.structured_visited && self.chosen_agent_is_bundled() {
                self.plan.gateway_credential
            } else {
                None
            },
        }
    }

    /// The row under the cursor names the bundled agent.
    fn chosen_agent_is_bundled(&self) -> bool {
        self.agent_options
            .get(self.agent_cursor)
            .is_some_and(|agent| agent == quickstart::BUNDLED_AGENT)
    }

    fn move_agent_cursor(&mut self, delta: isize) {
        if self.agent_options.is_empty() {
            return;
        }
        let len = self.agent_options.len() as isize;
        self.agent_cursor = (self.agent_cursor as isize + delta).rem_euclid(len) as usize;
    }

    fn queue_preview_current(&mut self) {
        if let Some(name) = self.themes.get(self.theme_cursor) {
            self.pending_preview = Some(name.clone());
        }
    }

    fn toggle_attach_mode(&mut self) {
        self.attach_mode_cursor = match self.attach_mode_cursor {
            AttachMode::LiveSend => AttachMode::Tmux,
            AttachMode::Tmux => AttachMode::LiveSend,
        };
    }

    /// Flip the telemetry opt-in, a no-op under `DO_NOT_TRACK` so the shown
    /// choice cannot drift from what happens.
    fn toggle_telemetry(&mut self) {
        if crate::telemetry::do_not_track() {
            self.telemetry_opt_in = false;
            return;
        }
        self.telemetry_opt_in = !self.telemetry_opt_in;
    }

    fn move_theme_cursor(&mut self, delta: isize) {
        if self.themes.is_empty() {
            return;
        }
        let len = self.themes.len() as isize;
        let next = (self.theme_cursor as isize + delta).rem_euclid(len);
        self.theme_cursor = next as usize;
        self.queue_preview_current();
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<IntroOutcome> {
        // The theme page eats up/down to navigate its list.
        if self.current_page() == Page::ThemePicker {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.move_theme_cursor(-1);
                    return DialogResult::Continue;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.move_theme_cursor(1);
                    return DialogResult::Continue;
                }
                _ => {}
            }
        }

        if self.current_page() == Page::AttachMode {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') | KeyCode::Down | KeyCode::Char('j') => {
                    self.toggle_attach_mode();
                    return DialogResult::Continue;
                }
                _ => {}
            }
        }

        if self.current_page() == Page::Telemetry {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') | KeyCode::Down | KeyCode::Char('j') => {
                    self.toggle_telemetry();
                    return DialogResult::Continue;
                }
                _ => {}
            }
        }

        if self.current_page() == Page::StructuredDefault {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.move_agent_cursor(-1);
                    return DialogResult::Continue;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.move_agent_cursor(1);
                    return DialogResult::Continue;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => self.cancel(),
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Tab => {
                self.advance().unwrap_or(DialogResult::Continue)
            }
            KeyCode::Left | KeyCode::BackTab => {
                self.go_back();
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    /// Track the cursor without moving keyboard focus, so a drift while
    /// reading cannot switch the user's pick. True only when the hover target
    /// changes, so a pixel-level twitch skips the redraw.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let pos = Position::from((col, row));
        let new_button = if self.skip_button_area.contains(pos) {
            Some(HoverButton::Skip)
        } else if self.page_idx > 0 && self.back_button_area.contains(pos) {
            Some(HoverButton::Back)
        } else if self.next_button_area.contains(pos) {
            Some(HoverButton::Next)
        } else {
            None
        };
        let new_theme = if self.current_page() == Page::ThemePicker {
            self.theme_row_areas
                .iter()
                .position(|a| a.contains(pos) && a.width > 0)
        } else {
            None
        };
        let new_attach = if self.current_page() == Page::AttachMode {
            self.attach_mode_areas.iter().position(|a| a.contains(pos))
        } else {
            None
        };
        let new_telemetry = if self.current_page() == Page::Telemetry {
            self.telemetry_option_areas
                .iter()
                .position(|a| a.contains(pos))
        } else {
            None
        };
        let new_structured = if self.current_page() == Page::StructuredDefault {
            self.structured_option_areas
                .iter()
                .position(|a| a.contains(pos))
        } else {
            None
        };
        let new_link = self.link_areas.iter().position(|(_, a)| a.contains(pos));
        let changed = self.hovered_button != new_button
            || self.hovered_theme_row != new_theme
            || self.hovered_attach_idx != new_attach
            || self.hovered_telemetry_idx != new_telemetry
            || self.hovered_structured_idx != new_structured
            || self.hovered_link != new_link;
        self.hovered_link = new_link;
        self.hovered_button = new_button;
        self.hovered_theme_row = new_theme;
        self.hovered_attach_idx = new_attach;
        self.hovered_telemetry_idx = new_telemetry;
        self.hovered_structured_idx = new_structured;
        changed
    }

    /// Drop per-page hover state when the page changes; the rects baked
    /// during the prior render no longer correspond to anything visible,
    /// so a stale hover would paint at the wrong coords until the next
    /// mouse-move event recomputes things.
    fn clear_page_hover(&mut self) {
        self.link_areas.clear();
        self.hovered_link = None;
        self.hovered_theme_row = None;
        self.hovered_attach_idx = None;
        self.hovered_telemetry_idx = None;
        self.hovered_structured_idx = None;
    }

    /// Route a left-click. Returns `Some(result)` when the click hit a known
    /// target; `None` when the click landed elsewhere inside the modal so the
    /// caller can swallow it (matching the pattern in `UnifiedDeleteDialog`).
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<IntroOutcome>> {
        let pos = Position::from((col, row));
        if self.skip_button_area.contains(pos) {
            return Some(self.cancel());
        }
        if self.back_button_area.contains(pos) && self.page_idx > 0 {
            self.go_back();
            return Some(DialogResult::Continue);
        }
        if self.next_button_area.contains(pos) {
            return Some(self.advance().unwrap_or(DialogResult::Continue));
        }
        if let Some(url) = super::hit(&self.link_areas, col, row) {
            self.pending_link = Some(url);
            return Some(DialogResult::Continue);
        }
        if self.current_page() == Page::ThemePicker {
            for (idx, area) in self.theme_row_areas.iter().enumerate() {
                if area.contains(pos) {
                    if idx != self.theme_cursor {
                        self.theme_cursor = idx;
                        self.queue_preview_current();
                    }
                    return Some(DialogResult::Continue);
                }
            }
        }
        if self.current_page() == Page::AttachMode {
            let modes = [AttachMode::LiveSend, AttachMode::Tmux];
            for (idx, area) in self.attach_mode_areas.iter().enumerate() {
                if area.contains(pos) {
                    self.attach_mode_cursor = modes[idx];
                    return Some(DialogResult::Continue);
                }
            }
        }
        if self.current_page() == Page::Telemetry {
            for (idx, area) in self.telemetry_option_areas.iter().enumerate() {
                if area.contains(pos) {
                    // Index 0 = enable, 1 = decline. DO_NOT_TRACK forces off.
                    self.telemetry_opt_in = idx == 0 && !crate::telemetry::do_not_track();
                    return Some(DialogResult::Continue);
                }
            }
        }
        if self.current_page() == Page::StructuredDefault {
            for (idx, area) in self.structured_option_areas.iter().enumerate() {
                if area.contains(pos) {
                    self.agent_cursor = idx;
                    return Some(DialogResult::Continue);
                }
            }
        }
        None
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dialog_area = super::centered_rect(area, 72, 22);
        frame.render_widget(Clear, dialog_area);

        let total = Page::all().len();
        let title = format!(
            " Welcome to Agent of Empires  ({}/{}) ",
            self.page_idx + 1,
            total
        );
        let block = super::toned_dialog_block(title, theme.accent, theme.accent);
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([Constraint::Min(1), Constraint::Length(2)])
            .split(inner);

        self.link_areas.clear();
        match self.current_page() {
            Page::Welcome => self.render_welcome(frame, chunks[0], theme),
            Page::Telemetry => self.render_telemetry(frame, chunks[0], theme),
            Page::FirstSession => self.render_first_session(frame, chunks[0], theme),
            Page::StructuredDefault => self.render_structured_default(frame, chunks[0], theme),
            Page::AttachMode => self.render_attach_mode(frame, chunks[0], theme),
            Page::ThemePicker => self.render_theme_picker(frame, chunks[0], theme),
            Page::Done => self.render_done(frame, chunks[0], theme),
        }

        self.render_footer(frame, chunks[1], theme);
    }

    fn render_welcome(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let mut lines = vec![
            Line::from(Span::styled(
                "Agent of Empires (aoe) runs many AI coding agents side by side.",
                Style::default().fg(theme.text),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Git worktrees, sandboxed containers, the web dashboard, and the",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "mobile structured view are all supported, and all optional. Use what",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "fits your workflow.",
                Style::default().fg(theme.text),
            )),
            Line::from(""),
        ];
        let links_row = lines.len();
        lines.extend(WELCOME_LINKS.iter().map(|(label, url)| {
            Line::from(vec![
                Span::styled(*label, Style::default().fg(theme.dimmed)),
                Span::styled(*url, Style::default().fg(theme.accent).underlined()),
            ])
        }));
        // Link rows are only hit-testable while nothing above them wraps.
        let unwrapped = lines.iter().all(|l| l.width() <= area.width as usize);
        lines.extend([
            Line::from(""),
            Line::from(Span::styled(
                "This walkthrough covers starting a session, picking how you drive",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "sessions, and picking a theme.",
                Style::default().fg(theme.text),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "→/Enter forward, ← back, Esc skip.",
                Style::default().fg(theme.hint).italic(),
            )),
        ]);
        if unwrapped {
            lines.push(Line::from(Span::styled(
                "Click a link above to open it in your browser.",
                Style::default().fg(theme.hint).italic(),
            )));
            for (i, (label, url)) in WELCOME_LINKS.iter().enumerate() {
                let y = area.y + (links_row + i) as u16;
                if y >= area.bottom() {
                    break;
                }
                let rect = Rect::new(area.x + label.len() as u16, y, url.len() as u16, 1);
                self.link_areas.push((url, rect));
            }
        }
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        frame.render_widget(paragraph, area);
        if let Some((_, rect)) = self.hovered_link.and_then(|i| self.link_areas.get(i)) {
            paint_hover_bg(frame, *rect, theme.selection);
        }
    }

    fn render_telemetry(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dnt = crate::telemetry::do_not_track();

        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(7),
                Constraint::Length(2),
                Constraint::Length(2),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(area);

        let intro = Paragraph::new(vec![
            Line::from(Span::styled(
                "Help improve aoe with anonymous usage telemetry?",
                Style::default().fg(theme.title).bold(),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "It shows us how aoe is actually used, so we can prioritize the",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "features that matter most. Off by default; when on, aoe sends",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "anonymous counts only: sessions, agents/models, version, and OS.",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "Never prompts, paths, names, branches, or commands.",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "Change it any time under Settings, or with `aoe telemetry`.",
                Style::default().fg(theme.dimmed),
            )),
        ])
        .wrap(Wrap { trim: false });
        frame.render_widget(intro, layout[0]);

        if dnt {
            // DO_NOT_TRACK is an absolute override; make the suppressed state
            // explicit rather than silently ignoring the toggle.
            self.telemetry_option_areas = [Rect::default(), Rect::default()];
            let note = Paragraph::new(vec![
                Line::from(Span::styled(
                    "DO_NOT_TRACK is set in your environment.",
                    Style::default().fg(theme.accent).bold(),
                )),
                Line::from(Span::styled(
                    "Telemetry stays off and no install id is generated, whatever you pick.",
                    Style::default().fg(theme.text),
                )),
            ])
            .wrap(Wrap { trim: false });
            frame.render_widget(note, layout[1]);
            let hint = Paragraph::new(Span::styled(
                "Enter to continue",
                Style::default().fg(theme.hint).italic(),
            ));
            frame.render_widget(hint, layout[4]);
            return;
        }

        let options = [
            (true, "Enable anonymous telemetry"),
            (false, "No thanks  (default)"),
        ];
        for (slot_idx, slot) in [layout[1], layout[2]].iter().enumerate() {
            let (value, label) = options[slot_idx];
            let is_selected = self.telemetry_opt_in == value;
            let is_hovered = self.hovered_telemetry_idx == Some(slot_idx);
            self.telemetry_option_areas[slot_idx] = *slot;
            let marker = if is_selected { "▶ " } else { "  " };
            let mut style = if is_selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            if is_hovered {
                style = style.bg(theme.selection);
            }
            let line = Line::from(vec![
                Span::styled(marker.to_string(), style),
                Span::styled(label.to_string(), style),
            ]);
            let para = Paragraph::new(line);
            let para = if is_hovered {
                para.style(Style::default().bg(theme.selection))
            } else {
                para
            };
            frame.render_widget(para, *slot);
        }

        let hint = Paragraph::new(Span::styled(
            "↑/↓ to choose  •  Enter to confirm",
            Style::default().fg(theme.hint).italic(),
        ));
        frame.render_widget(hint, layout[4]);
    }

    fn render_first_session(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let lines = vec![
            Line::from(Span::styled(
                "Start your first session:",
                Style::default().fg(theme.title).bold(),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled("  n       ", Style::default().fg(theme.accent).bold()),
                Span::styled(
                    "New-session dialog. Pick an agent, working dir,",
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(Span::styled(
                "          optional worktree branch or sandboxed container.",
                Style::default().fg(theme.text),
            )),
            Line::from(vec![
                Span::styled("  N       ", Style::default().fg(theme.accent).bold()),
                Span::styled(
                    "Same dialog, pre-filled from the highlighted row",
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(Span::styled(
                "          (same dir + group). Quick way to spin up a sibling.",
                Style::default().fg(theme.text),
            )),
            Line::from(vec![
                Span::styled("  Enter   ", Style::default().fg(theme.accent).bold()),
                Span::styled(
                    "Activate the highlighted session. How that feels",
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(Span::styled(
                "          depends on the attach mode you pick next.",
                Style::default().fg(theme.text),
            )),
            Line::from(vec![
                Span::styled("  m       ", Style::default().fg(theme.accent).bold()),
                Span::styled(
                    "Compose a message and send it to the highlighted",
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(Span::styled(
                "          session without dropping into typing mode.",
                Style::default().fg(theme.text),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Sessions keep running when you detach or quit aoe.",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "Press ? on the home view for the full shortcut list.",
                Style::default().fg(theme.hint).italic(),
            )),
        ];
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        frame.render_widget(paragraph, area);
    }

    fn render_attach_mode(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Tight stack: 2-row intro, two 4-row option blocks back-to-back,
        // hint pinned to the bottom. Adjacent blocks read as "pick A or B"
        // instead of floating in their own halves of the page.
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Length(4),
                Constraint::Length(4),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(area);

        let intro = Paragraph::new(vec![
            Line::from(Span::styled(
                "How do you want to drive your sessions?",
                Style::default().fg(theme.title).bold(),
            )),
            Line::from(Span::styled(
                "Pick one. You can change it any time under Settings.",
                Style::default().fg(theme.dimmed),
            )),
        ])
        .wrap(Wrap { trim: false });
        frame.render_widget(intro, layout[0]);

        // Each option is title (with selection marker) + 3 indented body
        // lines explaining what the mode feels like, when to pick it, and
        // how to come back out. Title indent is 2 columns (marker + space);
        // body indent is 6 columns so the body reads as nested under the
        // title. The tmux hint uses the user's actual prefix and names the
        // key that undoes this process's attach path; from inside tmux the
        // switch can fall back to a fresh attach, so both keys are shown.
        let prefix = crate::tmux::tmux_prefix_display();
        let key = crate::tmux::attach_return_hint();
        let tmux_back = format!("      tmux pane. {prefix} then {key} comes back to aoe.");
        let options = [
            (
                AttachMode::LiveSend,
                "Live mode  (recommended; works for most workflows)",
                vec![
                    "      aoe stays open with the agent's terminal shown next to".to_string(),
                    "      the session list. Type to send keys to the highlighted".to_string(),
                    "      agent. Ctrl+Q stops typing. Tab attaches into tmux.".to_string(),
                ],
            ),
            (
                AttachMode::Tmux,
                "Tmux mode  (advanced; for tmux power users)",
                vec![
                    "      Activation drops you into the agent's full-screen".to_string(),
                    tmux_back,
                    "      Tab takes you into live mode instead.".to_string(),
                ],
            ),
        ];

        for (slot_idx, slot) in [layout[1], layout[2]].iter().enumerate() {
            let (mode, label, body) = &options[slot_idx];
            let is_selected = self.attach_mode_cursor == *mode;
            let is_hovered = self.hovered_attach_idx == Some(slot_idx);
            self.attach_mode_areas[slot_idx] = *slot;
            let marker = if is_selected { "▶ " } else { "  " };
            let mut title_style = if is_selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            let mut body_style = if is_selected {
                Style::default().fg(theme.text)
            } else {
                Style::default().fg(theme.dimmed)
            };
            // Hover paints a subtle background tint across the whole option
            // block so the click target is obvious without overwriting the
            // selection marker / accent color.
            if is_hovered {
                title_style = title_style.bg(theme.selection);
                body_style = body_style.bg(theme.selection);
            }
            let mut lines = vec![Line::from(vec![
                Span::styled(marker.to_string(), title_style),
                Span::styled(label.to_string(), title_style),
            ])];
            for body_line in body {
                lines.push(Line::from(Span::styled(body_line.to_string(), body_style)));
            }
            let para = Paragraph::new(lines).wrap(Wrap { trim: false });
            let para = if is_hovered {
                para.style(Style::default().bg(theme.selection))
            } else {
                para
            };
            frame.render_widget(para, *slot);
        }

        let hint = Paragraph::new(Span::styled(
            "↑/↓ to switch  •  Enter to confirm",
            Style::default().fg(theme.hint).italic(),
        ));
        frame.render_widget(hint, layout[4]);
    }

    /// What the selected agent needs. Derived from the row under the cursor, so
    /// moving away from the planner's choice stops describing it.
    fn structured_guidance(&self) -> Vec<String> {
        let selected = self.agent_options.get(self.agent_cursor);
        let selected_bundled = selected.is_some_and(|agent| agent == quickstart::BUNDLED_AGENT);
        let mut guidance = Vec::new();
        if self.agent_options.is_empty() {
            guidance.push(
                "No agent is permitted by [acp] allowed_agents, so there is no default to set."
                    .to_string(),
            );
            return guidance;
        }
        if selected_bundled && self.plan.needs_gateway_key {
            guidance.push(format!(
                "The bundled agent needs an Otari key: {}.",
                quickstart::OTARI_SIGNUP_URL
            ));
        }
        if selected_bundled && !self.plan.bundled_installed {
            guidance.push(format!(
                "Its adapter installs into the aoe data dir: aoe acp doctor --fix --adapter {}",
                quickstart::BUNDLED_AGENT
            ));
        }
        if selected == Some(&self.plan.agent) {
            if let Some(reason) = self.plan.fallback {
                guidance.push(format!("Bundled default unavailable: {reason}."));
            }
        }
        guidance
    }

    /// The Structured view default: the bundled agent, or an agent already on
    /// this machine, both decided by the shared planner.
    fn render_structured_default(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.structured_option_areas.clear();
        let mut lines = vec![
            Line::from(Span::styled(
                "Sessions can open in Structured view (plans, tool cards, diffs).",
                Style::default().fg(theme.title).bold(),
            )),
            Line::from(Span::styled(
                "Which agent should be the default?",
                Style::default().fg(theme.dimmed),
            )),
            Line::from(""),
        ];
        let row_count = self.agent_options.len();
        for (idx, agent) in self.agent_options.iter().enumerate() {
            let is_selected = idx == self.agent_cursor;
            let is_hovered = self.hovered_structured_idx == Some(idx);
            let marker = if is_selected { "  ▶ " } else { "    " };
            let mut style = if is_selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            if is_hovered {
                style = style.bg(theme.selection);
            }
            let note = if agent == quickstart::BUNDLED_AGENT {
                "  (bundled, needs only a provider key)"
            } else {
                "  (already installed, reuses its own login)"
            };
            lines.push(Line::from(Span::styled(
                format!("{marker}{agent}{note}"),
                style,
            )));
        }
        let guidance = self.structured_guidance();
        if !guidance.is_empty() {
            lines.push(Line::from(""));
        }
        for line in guidance {
            lines.push(Line::from(Span::styled(
                line,
                Style::default().fg(theme.dimmed),
            )));
        }

        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(area);
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), layout[0]);

        // Row rects for the mouse, derived from where the option lines landed.
        let first_row = layout[0].y + 3;
        for idx in 0..row_count {
            let y = first_row + idx as u16;
            self.structured_option_areas.push(Rect {
                x: layout[0].x,
                y,
                width: layout[0].width,
                height: 1,
            });
        }
        let hint = Paragraph::new(Span::styled(
            "↑/↓ to choose  •  Enter to confirm",
            Style::default().fg(theme.hint).italic(),
        ));
        frame.render_widget(hint, layout[1]);
    }

    fn render_theme_picker(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(2), Constraint::Min(1)])
            .split(area);

        let header = Paragraph::new(vec![
            Line::from(Span::styled(
                "Pick a theme. ↑/↓ to navigate (changes apply live).",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "Enter to keep the choice and move on; Esc reverts.",
                Style::default().fg(theme.hint).italic(),
            )),
        ]);
        frame.render_widget(header, layout[0]);

        let list_area = layout[1];
        self.theme_row_areas.clear();
        if self.themes.is_empty() {
            let msg = Paragraph::new(Span::styled(
                "No themes available.",
                Style::default().fg(theme.dimmed),
            ));
            frame.render_widget(msg, list_area);
            return;
        }

        // Render at most `list_area.height` rows; if the list is taller than
        // the area, slide the window so the cursor stays visible.
        let visible_rows = list_area.height as usize;
        let total = self.themes.len();
        let start = if total <= visible_rows || self.theme_cursor < visible_rows / 2 {
            0
        } else if self.theme_cursor + visible_rows / 2 >= total {
            total.saturating_sub(visible_rows)
        } else {
            self.theme_cursor - visible_rows / 2
        };
        let end = (start + visible_rows).min(total);

        // Maintain a row-area entry for every theme; entries outside the
        // visible window stay zero-sized so `contains()` returns false and
        // the click handler ignores them.
        self.theme_row_areas.resize(total, Rect::default());

        for (offset, idx) in (start..end).enumerate() {
            let row_y = list_area.y + offset as u16;
            if row_y >= list_area.y + list_area.height {
                break;
            }
            let row_area = Rect {
                x: list_area.x,
                y: row_y,
                width: list_area.width,
                height: 1,
            };
            self.theme_row_areas[idx] = row_area;

            let name = &self.themes[idx];
            let is_selected = idx == self.theme_cursor;
            let is_hovered = self.hovered_theme_row == Some(idx);
            let marker = if is_selected { " ▶ " } else { "   " };
            let mut style = if is_selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            if is_hovered {
                style = style.bg(theme.selection);
            }
            let line = Line::from(vec![
                Span::styled(marker.to_string(), style),
                Span::styled(name.clone(), style),
            ]);
            let para = Paragraph::new(line);
            let para = if is_hovered {
                para.style(Style::default().bg(theme.selection))
            } else {
                para
            };
            frame.render_widget(para, row_area);
        }
    }

    fn render_done(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let lines = vec![
            Line::from(Span::styled(
                "You're all set. What now?",
                Style::default().fg(theme.title).bold(),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Learn more",
                Style::default().fg(theme.text).bold(),
            )),
            Line::from(vec![
                Span::styled("  Docs:      ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    "https://www.agent-of-empires.com/docs",
                    Style::default().fg(theme.accent),
                ),
            ]),
            Line::from(vec![
                Span::styled("  Tutorials: ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    "https://www.youtube.com/@agent-of-empires",
                    Style::default().fg(theme.accent),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "Top keys on the home view",
                Style::default().fg(theme.text).bold(),
            )),
            Line::from(vec![
                Span::styled("  ?        ", Style::default().fg(theme.accent).bold()),
                Span::styled("full keyboard shortcuts", Style::default().fg(theme.text)),
            ]),
            Line::from(vec![
                Span::styled("  n        ", Style::default().fg(theme.accent).bold()),
                Span::styled("new session", Style::default().fg(theme.text)),
            ]),
            Line::from(vec![
                Span::styled("  s        ", Style::default().fg(theme.accent).bold()),
                Span::styled("settings", Style::default().fg(theme.text)),
            ]),
            Line::from(vec![
                Span::styled("  Ctrl+K   ", Style::default().fg(theme.accent).bold()),
                Span::styled("command palette", Style::default().fg(theme.text)),
            ]),
            Line::from(vec![
                Span::styled("  S        ", Style::default().fg(theme.accent).bold()),
                Span::styled(
                    "suggested sessions from your plugins",
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(vec![
                Span::styled("  q        ", Style::default().fg(theme.accent).bold()),
                Span::styled(
                    "quit (sessions keep running)",
                    Style::default().fg(theme.text),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "Press Enter to dive in.",
                Style::default().fg(theme.hint).italic(),
            )),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(10),
                Constraint::Min(0),
                Constraint::Length(10),
                Constraint::Length(2),
                Constraint::Length(12),
            ])
            .split(area);

        let skip_label = "[Skip]";
        let mut skip_style = Style::default().fg(theme.dimmed);
        if self.hovered_button == Some(HoverButton::Skip) {
            skip_style = skip_style.bg(theme.selection);
        }
        let skip = Paragraph::new(Span::styled(skip_label, skip_style)).alignment(Alignment::Left);
        frame.render_widget(skip, layout[0]);
        self.skip_button_area = Rect {
            x: layout[0].x,
            y: layout[0].y,
            width: skip_label.len() as u16,
            height: 1,
        };

        let back_label = "[← Back]";
        if self.page_idx > 0 {
            let mut back_style = Style::default().fg(theme.accent);
            if self.hovered_button == Some(HoverButton::Back) {
                back_style = back_style.bg(theme.selection);
            }
            let back =
                Paragraph::new(Span::styled(back_label, back_style)).alignment(Alignment::Right);
            frame.render_widget(back, layout[2]);
            self.back_button_area = Rect {
                x: layout[2]
                    .right()
                    .saturating_sub(back_label.chars().count() as u16),
                y: layout[2].y,
                width: back_label.chars().count() as u16,
                height: 1,
            };
        } else {
            self.back_button_area = Rect::default();
        }

        let next_label = if self.is_last_page() {
            "[Finish]"
        } else {
            "[Next →]"
        };
        let mut next_style = Style::default().fg(theme.accent).bold();
        if self.hovered_button == Some(HoverButton::Next) {
            next_style = next_style.bg(theme.selection);
        }
        let next = Paragraph::new(Span::styled(next_label, next_style)).alignment(Alignment::Right);
        frame.render_widget(next, layout[4]);
        self.next_button_area = Rect {
            x: layout[4]
                .right()
                .saturating_sub(next_label.chars().count() as u16),
            y: layout[4].y,
            width: next_label.chars().count() as u16,
            height: 1,
        };
    }

    /// True on every page, so xterm mouse tracking stays off and the terminal
    /// can drag-select the URLs. The trade is keyboard-only navigation, which
    /// each page's hint advertises.
    pub fn wants_text_selection(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;

    /// The wizard's page order; `Enter` walks it and a seventh press submits.
    const PAGES: &[Page] = &[
        Page::Welcome,
        Page::Telemetry,
        Page::FirstSession,
        Page::StructuredDefault,
        Page::AttachMode,
        Page::ThemePicker,
        Page::Done,
    ];

    /// An unconfigured machine whose bundled adapter is ready, so every
    /// assertion here is independent of the host.
    fn fresh() -> IntroDialog {
        IntroDialog::with_detection(
            "zinc",
            &crate::session::config::AcpConfig::default(),
            &quickstart::Detection {
                present_agents: vec![quickstart::BUNDLED_AGENT.to_string()],
                bundled_installed: true,
                gateway_credential: Some(quickstart::GatewayCredential::Otari),
            },
        )
    }

    /// A machine where only `claude` resolves and the bundled adapter is
    /// missing, so the planner falls back to it.
    fn fallback_to_claude() -> IntroDialog {
        IntroDialog::with_detection(
            "zinc",
            &crate::session::config::AcpConfig::default(),
            &quickstart::Detection {
                present_agents: vec!["claude".to_string()],
                bundled_installed: false,
                gateway_credential: None,
            },
        )
    }

    /// A dialog parked on `page`, having walked there with Enter.
    fn on_page(page: Page) -> IntroDialog {
        park(fresh(), page)
    }

    fn park(mut dialog: IntroDialog, page: Page) -> IntroDialog {
        let steps = PAGES.iter().position(|p| *p == page).expect("known page");
        for _ in 0..steps {
            assert!(matches!(
                dialog.handle_key(key(KeyCode::Enter)),
                DialogResult::Continue
            ));
        }
        assert_eq!(dialog.current_page(), page);
        dialog
    }

    #[test]
    fn the_structured_page_guides_the_selected_agent() {
        // Only `claude` resolves, so the planner falls back to it and the page
        // explains that while its row is selected.
        let mut dialog = park(fallback_to_claude(), Page::StructuredDefault);
        assert_eq!(dialog.agent_options, vec!["aoe-agent", "claude"]);
        assert_eq!(dialog.agent_cursor, 1);
        let guidance = dialog.structured_guidance();
        assert!(guidance
            .iter()
            .any(|line| line.contains("Bundled default unavailable")));
        assert!(!guidance.iter().any(|line| line.contains("doctor --fix")));

        // Moving to the missing bundled agent names its install, and the
        // fallback explanation stops applying.
        dialog.handle_key(key(KeyCode::Up));
        assert_eq!(dialog.agent_cursor, 0);
        let guidance = dialog.structured_guidance();
        assert!(guidance
            .iter()
            .any(|line| line.contains("doctor --fix --adapter aoe-agent")));
        assert!(guidance.iter().any(|line| line.contains("Otari key")));
        assert!(!guidance
            .iter()
            .any(|line| line.contains("Bundled default unavailable")));
    }

    #[test]
    fn a_configured_default_is_preselected_and_kept() {
        let acp = crate::session::config::AcpConfig {
            default_agent: Some("codex".to_string()),
            ..Default::default()
        };
        let mut dialog = park(
            IntroDialog::with_detection(
                "zinc",
                &acp,
                &quickstart::Detection {
                    present_agents: vec!["aoe-agent".to_string(), "codex".to_string()],
                    bundled_installed: true,
                    gateway_credential: Some(quickstart::GatewayCredential::Otari),
                },
            ),
            Page::StructuredDefault,
        );
        assert_eq!(dialog.agent_options, vec!["aoe-agent", "codex"]);
        assert_eq!(dialog.agent_cursor, 1, "the configured default is selected");

        let _ = dialog.handle_key(key(KeyCode::Enter));
        assert_eq!(dialog.outcome().acp_default_agent.as_deref(), Some("codex"));
    }

    #[test]
    fn the_bundled_choice_carries_the_detected_credential() {
        let acp = crate::session::config::AcpConfig::default();
        let bundled_row = |credential| {
            park(
                IntroDialog::with_detection(
                    "zinc",
                    &acp,
                    &quickstart::Detection {
                        present_agents: vec!["aoe-agent".to_string()],
                        bundled_installed: true,
                        gateway_credential: credential,
                    },
                ),
                Page::StructuredDefault,
            )
        };

        // The adapter's own default model needs an Anthropic credential the
        // Otari key cannot supply, so the Daemon pins an Otari model.
        let mut dialog = bundled_row(Some(quickstart::GatewayCredential::Otari));
        assert_eq!(dialog.agent_cursor, 0);
        let _ = dialog.handle_key(key(KeyCode::Enter));
        assert_eq!(
            dialog.outcome().acp_gateway_credential,
            Some(quickstart::GatewayCredential::Otari)
        );

        // A detected OpenAI-compatible gateway picks its own models, so no
        // Otari model is pinned for it.
        let mut dialog = bundled_row(Some(quickstart::GatewayCredential::Gateway));
        let _ = dialog.handle_key(key(KeyCode::Enter));
        assert_eq!(
            dialog.outcome().acp_gateway_credential,
            Some(quickstart::GatewayCredential::Gateway)
        );

        // No key yet: the credential is saved as absent, and the Daemon still
        // pins the Otari model, so exporting the key after onboarding reaches a
        // turn on it (#5836).
        let mut dialog = bundled_row(None);
        let _ = dialog.handle_key(key(KeyCode::Enter));
        assert_eq!(dialog.outcome().acp_gateway_credential, None);

        // Skipping the wizard writes nothing.
        assert_eq!(fresh().outcome().acp_gateway_credential, None);
    }

    #[test]
    fn a_restricted_allowlist_decides_the_offered_agents() {
        let acp = crate::session::config::AcpConfig {
            restrict_agents: true,
            allowed_agents: vec!["claude".to_string()],
            ..Default::default()
        };
        let detection = quickstart::Detection {
            present_agents: vec!["aoe-agent".to_string(), "claude".to_string()],
            bundled_installed: true,
            gateway_credential: None,
        };
        let dialog = park(
            IntroDialog::with_detection("zinc", &acp, &detection),
            Page::StructuredDefault,
        );
        // The bundled agent is ready but not permitted, so it is not offered.
        assert_eq!(dialog.agent_options, vec!["claude"]);
        assert_eq!(dialog.agent_cursor, 0);

        // Nothing permitted: the page explains the refusal instead of offering
        // a default the supervisor would reject.
        let denied = park(
            IntroDialog::with_detection(
                "zinc",
                &crate::session::config::AcpConfig {
                    restrict_agents: true,
                    ..Default::default()
                },
                &detection,
            ),
            Page::StructuredDefault,
        );
        assert!(denied.agent_options.is_empty());
        assert!(denied
            .structured_guidance()
            .iter()
            .any(|line| line.contains("allowed_agents")));
        assert_eq!(denied.outcome().acp_default_agent, None);
    }

    #[test]
    fn the_last_page_points_at_suggested_sessions() {
        let mut dialog = on_page(Page::Done);
        let theme = Theme::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| dialog.render(f, f.area(), &theme))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("suggested sessions from your plugins"));
        assert!(text.contains("Press Enter to dive in."), "the line fits");
    }

    fn row_rect() -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 1,
        }
    }

    #[test]
    fn enter_walks_every_page_and_marks_the_ones_it_visits() {
        let mut dialog = fresh();
        assert_eq!(dialog.page_idx, 0);
        for page in &PAGES[1..] {
            assert!(matches!(
                dialog.handle_key(key(KeyCode::Enter)),
                DialogResult::Continue
            ));
            assert_eq!(dialog.current_page(), *page);
        }
        assert!(dialog.telemetry_visited);
        assert!(dialog.structured_visited);
        assert!(dialog.attach_mode_visited);
        assert!(dialog.theme_visited);
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(_)
        ));

        // Left steps back and is inert on the first page.
        let mut dialog = on_page(Page::Telemetry);
        for _ in 0..2 {
            dialog.handle_key(key(KeyCode::Left));
            assert_eq!(dialog.current_page(), Page::Welcome);
        }

        // Esc skips out without submitting.
        assert!(matches!(
            fresh().handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn the_theme_picker_previews_as_the_cursor_moves_and_reverts_on_skip() {
        let mut dialog = on_page(Page::ThemePicker);
        // Arriving on the page queues a preview of the cursor's theme; drain
        // it to isolate the arrow key's effect.
        let _ = dialog.take_pending_preview();
        if dialog.themes.len() > 1 {
            let before = dialog.theme_cursor;
            dialog.handle_key(key(KeyCode::Down));
            assert_ne!(dialog.theme_cursor, before);
            assert!(dialog.take_pending_preview().is_some());

            // Skipping queues a revert to the theme the wizard opened on.
            let _ = dialog.handle_key(key(KeyCode::Esc));
            assert_eq!(dialog.take_pending_preview().as_deref(), Some("zinc"));
        }
    }

    #[test]
    fn the_outcome_reports_only_the_choices_the_user_reached() {
        // Skipping on the first page reaches no choice at all.
        let mut skipped = fresh();
        let _ = skipped.handle_key(key(KeyCode::Esc));
        let outcome = skipped.outcome();
        assert!(outcome.final_theme.is_none());
        assert!(outcome.final_attach_mode.is_none());
        assert_eq!(outcome.telemetry_opt_in, None);
        assert!(outcome.acp_default_agent.is_none());

        // Walking through without touching anything: the theme still equals
        // the original, so it is suppressed rather than dispatching a
        // needless SetTheme and screen clear. Visiting the telemetry page and
        // leaving its default is an explicit decline, LiveSend is the
        // wizard's attach default, and the Structured view page leaves the
        // planner's default agent selected.
        let mut untouched = fresh();
        for _ in 0..7 {
            let _ = untouched.handle_key(key(KeyCode::Enter));
        }
        let outcome = untouched.outcome();
        assert!(outcome.final_theme.is_none());
        assert_eq!(outcome.final_attach_mode, Some(AttachMode::LiveSend));
        assert_eq!(outcome.telemetry_opt_in, Some(false));
        assert_eq!(
            outcome.acp_default_agent.as_deref(),
            Some(quickstart::BUNDLED_AGENT),
            "the bundled agent is what an untouched wizard keeps"
        );

        // Picking a different theme carries it out.
        let mut picked = on_page(Page::ThemePicker);
        if picked.themes.len() > 1 {
            picked.handle_key(key(KeyCode::Down));
        }
        for _ in 0..2 {
            let _ = picked.handle_key(key(KeyCode::Enter));
        }
        let outcome = picked.outcome();
        assert!(outcome.final_theme.is_some());
        assert_ne!(outcome.final_theme.as_deref(), Some("zinc"));
    }

    #[test]
    fn the_attach_and_telemetry_pages_toggle_with_the_arrows() {
        let mut dialog = on_page(Page::AttachMode);
        assert_eq!(dialog.attach_mode_cursor, AttachMode::LiveSend);
        dialog.handle_key(key(KeyCode::Down));
        assert_eq!(dialog.attach_mode_cursor, AttachMode::Tmux);
        dialog.handle_key(key(KeyCode::Up));
        assert_eq!(dialog.attach_mode_cursor, AttachMode::LiveSend);
        dialog.handle_key(key(KeyCode::Down));
        for _ in 0..3 {
            let _ = dialog.handle_key(key(KeyCode::Enter));
        }
        assert_eq!(dialog.outcome().final_attach_mode, Some(AttachMode::Tmux));

        let mut dialog = on_page(Page::Telemetry);
        assert!(!dialog.telemetry_opt_in, "opt-out is the default");
        dialog.handle_key(key(KeyCode::Down));
        assert!(dialog.telemetry_opt_in);
        dialog.handle_key(key(KeyCode::Up));
        assert!(!dialog.telemetry_opt_in);
        dialog.handle_key(key(KeyCode::Down));
        for _ in 0..5 {
            let _ = dialog.handle_key(key(KeyCode::Enter));
        }
        assert_eq!(dialog.outcome().telemetry_opt_in, Some(true));
    }

    #[test]
    fn welcome_links_click_only_while_they_render_unwrapped() {
        use crate::tui::dialogs::test_render::{draw, find};
        let url = WELCOME_LINKS[0].1;
        let mut dialog = fresh();
        let buf = draw(100, 30, |f, theme| dialog.render(f, f.area(), theme));
        find(&buf, "Click a link above");
        let (x, y) = find(&buf, url);
        assert!(dialog.handle_hover(x, y));
        assert!(matches!(
            dialog.handle_click(x, y),
            Some(DialogResult::Continue)
        ));
        assert_eq!(dialog.take_pending_link(), Some(url));

        // Too narrow: the links wrap, so they are neither targets nor advertised.
        let mut dialog = fresh();
        let buf = draw(50, 40, |f, theme| dialog.render(f, f.area(), theme));
        assert!(dialog.link_areas.is_empty());
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(!text.contains("Click a link"));
    }

    #[test]
    fn hover_tracks_the_current_page_s_rows_and_clears_when_it_changes() {
        // Rects the render pass would normally populate.
        let mut dialog = fresh();
        dialog.attach_mode_areas[1] = Rect {
            x: 5,
            y: 5,
            width: 10,
            height: 4,
        };
        for _ in 0..4 {
            dialog.handle_key(key(KeyCode::Enter));
        }
        assert_eq!(dialog.current_page(), Page::AttachMode);
        assert!(dialog.handle_hover(8, 6));
        assert_eq!(dialog.hovered_attach_idx, Some(1));
        assert!(!dialog.handle_hover(8, 6), "the same cell is no redraw");
        assert!(dialog.handle_hover(0, 0));
        assert_eq!(dialog.hovered_attach_idx, None);

        // A theme row's rect is ignored off the theme page, so a stale rect
        // cannot paint a highlight over whatever now occupies those cells.
        let mut dialog = fresh();
        dialog.theme_row_areas = vec![row_rect(); dialog.themes.len()];
        assert!(!dialog.handle_hover(5, 0));
        assert_eq!(dialog.hovered_theme_row, None);
        for _ in 0..5 {
            dialog.handle_key(key(KeyCode::Enter));
        }
        assert_eq!(dialog.current_page(), Page::ThemePicker);
        assert!(dialog.handle_hover(5, 0));
        assert_eq!(dialog.hovered_theme_row, Some(0));
        dialog.handle_key(key(KeyCode::Enter));
        assert_eq!(dialog.hovered_theme_row, None, "cleared on page change");
    }
}
