//! Restart session dialog: pick profile + AI engine before respawning.
//!
//! Profile-on-restart means a heavy respawn that re-applies the new
//! profile's env (CLAUDE_CONFIG_DIR, API keys, MCP servers). Picking a
//! profile lists that profile's agents and selects the session's agent in
//! its own profile, else the profile's `default_tool`, mirroring
//! `NewSessionDialog::reload_config_defaults`. A manual tool
//! override does not snap the profile, so users can keep the profile
//! and swap only the engine.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use tui_input::Input;

use super::DialogResult;
use crate::session::config::profile_config::resolve_config_or_warn;
use crate::tmux::AvailableTools;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::components::{
    handle_tool_config_key, profile_cycler_spans, render_tool_config_overlay, tool_cycler_spans,
    tool_row_suffix_spans, ToolConfigOutcome,
};
use crate::tui::styles::Theme;

/// Data returned when the restart dialog is submitted.
#[derive(Debug, Clone)]
pub struct RestartData {
    /// New profile (None means keep current).
    pub profile: Option<String>,
    /// New tool (None means keep current).
    pub tool: Option<String>,
    /// New extra args (None means keep current).
    pub extra_args: Option<String>,
    /// New command override (None means keep current).
    pub command_override: Option<String>,
}

pub struct RestartDialog {
    current_title: String,
    current_profile: String,
    current_tool: String,
    /// The instance's current launch command and extra args, used to decide
    /// whether the submitted values actually changed.
    current_command_override: String,
    current_extra_args: String,
    available_profiles: Vec<String>,
    cached_tools: AvailableTools,
    available_tools: Vec<String>,
    /// The session's profile, or the first one when it no longer exists.
    opening_profile_index: usize,
    profile_index: usize,
    tool_index: usize,
    /// 0 = profile, 1 = tool.
    focused_field: usize,
    /// Editable command override, shown in the tool-config overlay.
    command_override: Input,
    /// Editable extra args, shown in the tool-config overlay.
    extra_args: Input,
    /// True while the Ctrl+P tool-config overlay is open.
    tool_config_mode: bool,
    /// 0 = command override, 1 = extra args.
    tool_config_focused_field: usize,
    /// Per-field hit rects for the tool-config overlay, so a click can focus
    /// the Command/Extra-Args field directly (parity with the New dialog).
    tool_config_rects: Vec<(usize, Rect)>,
    profile_selector_area: Rect,
    tool_selector_area: Rect,
    /// Which selector row the mouse is over, for the hover highlight.
    /// Visual only; never moves keyboard `focused_field`.
    hover: HoverState,
}

impl RestartDialog {
    pub fn new(
        current_title: &str,
        current_profile: &str,
        current_tool: &str,
        current_command_override: &str,
        current_extra_args: &str,
        available_profiles: Vec<String>,
        cached_tools: AvailableTools,
    ) -> Self {
        let profile_index = available_profiles
            .iter()
            .position(|p| p == current_profile)
            .unwrap_or(0);

        let mut dialog = Self {
            current_title: current_title.to_string(),
            current_profile: current_profile.to_string(),
            current_tool: current_tool.to_string(),
            current_command_override: current_command_override.to_string(),
            current_extra_args: current_extra_args.to_string(),
            available_profiles,
            cached_tools,
            available_tools: Vec::new(),
            opening_profile_index: profile_index,
            profile_index,
            tool_index: 0,
            focused_field: 0,
            command_override: Input::new(current_command_override.to_string()),
            extra_args: Input::new(current_extra_args.to_string()),
            tool_config_mode: false,
            tool_config_focused_field: 0,
            tool_config_rects: Vec::new(),
            profile_selector_area: Rect::default(),
            tool_selector_area: Rect::default(),
            hover: HoverState::default(),
        };
        dialog.reload_tools_for_profile();
        dialog
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<RestartData>> {
        let pos = ratatui::layout::Position::from((col, row));
        // While the tool-config overlay is up, a click on a field focuses it;
        // any other click is swallowed so a stray click on the (now-hidden)
        // selectors underneath can't cycle them.
        if self.tool_config_mode {
            if let Some(hit) = super::hit(&self.tool_config_rects, col, row) {
                self.tool_config_focused_field = hit;
            }
            return Some(DialogResult::Continue);
        }
        if self.profile_selector_area.contains(pos) {
            self.focused_field = 0;
            if !self.available_profiles.is_empty() {
                self.profile_index = (self.profile_index + 1) % self.available_profiles.len();
                self.reload_tools_for_profile();
            }
            return Some(DialogResult::Continue);
        }
        if self.tool_selector_area.contains(pos) {
            self.focused_field = 1;
            if !self.available_tools.is_empty() {
                self.tool_index = (self.tool_index + 1) % self.available_tools.len();
                self.reload_tool_config();
            }
            return Some(DialogResult::Continue);
        }
        None
    }

    /// Highlight the selector row under the cursor without moving the
    /// focused field. Click commits via `handle_click`; see
    /// `ConfirmDialog::handle_hover` for the rationale (mouse drift
    /// between the user reading the dialog and hitting a keystroke must
    /// not silently shift which field that key targets). Returns `true`
    /// when the highlighted row changed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        // The overlay covers the selectors; don't highlight rows beneath it.
        if self.tool_config_mode {
            return false;
        }
        self.hover.update(
            col,
            row,
            &[self.profile_selector_area, self.tool_selector_area],
        )
    }

    /// Returns the selected profile, or `None` if no profiles are
    /// available. The dialog refuses to submit in the `None` case; the
    /// no-profile state is only reachable via a bad config, but the
    /// panic-free path is cheap.
    fn selected_profile(&self) -> Option<&str> {
        self.available_profiles
            .get(self.profile_index)
            .map(String::as_str)
    }

    fn selected_tool(&self) -> Option<&str> {
        self.available_tools
            .get(self.tool_index)
            .map(String::as_str)
    }

    /// Relist the agents for the selected profile and pick one: the session's
    /// agent in the profile the dialog opened on, else the profile's `default_tool`, else the
    /// agent selected before, else the first.
    fn reload_tools_for_profile(&mut self) {
        let Some(profile) = self.selected_profile().map(str::to_string) else {
            return;
        };
        let previous = self.selected_tool().map(str::to_string);
        let config = resolve_config_or_warn(&profile);
        let mut tools = self.cached_tools.for_session(&config.session);
        let on_opening_profile = self.profile_index == self.opening_profile_index;
        if on_opening_profile {
            tools = tools.with_tool(&self.current_tool);
        }
        self.available_tools = tools.available_list().to_vec();
        let position = |tool: &str| self.available_tools.iter().position(|t| t == tool);
        self.tool_index = on_opening_profile
            .then(|| position(&self.current_tool))
            .flatten()
            .or_else(|| config.session.default_tool.as_deref().and_then(position))
            .or_else(|| previous.as_deref().and_then(position))
            .unwrap_or(0);
        self.reload_tool_config();
    }

    /// Re-seed the command override and extra args inputs from the selected
    /// profile's config for the selected tool. Mirrors
    /// `NewSessionDialog::reload_tool_config` so swapping the engine in the
    /// restart modal picks up that tool's configured defaults.
    fn reload_tool_config(&mut self) {
        let Some(profile) = self.selected_profile().map(str::to_string) else {
            return;
        };
        let Some(tool) = self.selected_tool().map(str::to_string) else {
            self.extra_args = Input::default();
            self.command_override = Input::default();
            return;
        };

        // Round-trip guard: if the user cycled away and landed back on the
        // opening profile + session's tool, restore the instance's live
        // command/args rather than the profile defaults. Otherwise an A->B->A
        // bounce would silently replace the existing overrides with defaults
        // and submit would treat that as a real edit (see #2041 review).
        if self.profile_index == self.opening_profile_index && tool == self.current_tool {
            self.extra_args = Input::new(self.current_extra_args.clone());
            self.command_override = Input::new(self.current_command_override.clone());
            return;
        }

        let config = resolve_config_or_warn(&profile);
        self.extra_args = Input::new(
            config
                .session
                .agent_extra_args
                .get(&tool)
                .cloned()
                .unwrap_or_default(),
        );
        self.command_override = Input::new(config.session.resolve_tool_command(&tool));
    }

    fn next_field(&mut self) {
        self.focused_field = super::cycle_focus(self.focused_field, 2, false);
    }

    fn prev_field(&mut self) {
        self.focused_field = super::cycle_focus(self.focused_field, 2, true);
    }

    fn is_profile_field(&self) -> bool {
        self.focused_field == 0
    }

    fn is_tool_field(&self) -> bool {
        self.focused_field == 1
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<RestartData> {
        if self.tool_config_mode {
            return self.handle_tool_config_key(key);
        }

        // Ctrl+P opens the tool-config overlay (command override + extra
        // args), but only when the tool field is focused, mirroring the
        // new-session dialog's "(Ctrl + P to configure)" affordance.
        if key.code == KeyCode::Char('p')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.is_tool_field()
        {
            self.tool_config_mode = true;
            self.tool_config_focused_field = 0;
            return DialogResult::Continue;
        }

        match key.code {
            KeyCode::Esc => DialogResult::Cancel,
            KeyCode::Enter => {
                let Some(new_profile) = self.selected_profile().map(str::to_string) else {
                    // No profiles available; refuse submit. Caller decides
                    // whether to keep the dialog open or close it.
                    return DialogResult::Continue;
                };
                let Some(new_tool) = self.selected_tool().map(str::to_string) else {
                    return DialogResult::Continue;
                };
                let profile = if new_profile == self.current_profile {
                    None
                } else {
                    Some(new_profile)
                };
                let tool = (new_tool != self.current_tool).then_some(new_tool);
                let extra_args = {
                    let value = self.extra_args.value().trim().to_string();
                    if value == self.current_extra_args.trim() {
                        None
                    } else {
                        Some(value)
                    }
                };
                let command_override = {
                    let value = self.command_override.value().trim().to_string();
                    if value == self.current_command_override.trim() {
                        None
                    } else {
                        Some(value)
                    }
                };
                DialogResult::Submit(RestartData {
                    profile,
                    tool,
                    extra_args,
                    command_override,
                })
            }
            KeyCode::Tab => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.prev_field();
                } else {
                    self.next_field();
                }
                DialogResult::Continue
            }
            KeyCode::Down => {
                self.next_field();
                DialogResult::Continue
            }
            KeyCode::Up => {
                self.prev_field();
                DialogResult::Continue
            }
            KeyCode::Left if self.is_profile_field() => {
                if self.available_profiles.is_empty() {
                    return DialogResult::Continue;
                }
                self.profile_index = if self.profile_index == 0 {
                    self.available_profiles.len() - 1
                } else {
                    self.profile_index - 1
                };
                self.reload_tools_for_profile();
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char(' ') if self.is_profile_field() => {
                if self.available_profiles.is_empty() {
                    return DialogResult::Continue;
                }
                self.profile_index = (self.profile_index + 1) % self.available_profiles.len();
                self.reload_tools_for_profile();
                DialogResult::Continue
            }
            KeyCode::Left if self.is_tool_field() => {
                if self.available_tools.is_empty() {
                    return DialogResult::Continue;
                }
                self.tool_index = if self.tool_index == 0 {
                    self.available_tools.len() - 1
                } else {
                    self.tool_index - 1
                };
                self.reload_tool_config();
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char(' ') if self.is_tool_field() => {
                if self.available_tools.is_empty() {
                    return DialogResult::Continue;
                }
                self.tool_index = (self.tool_index + 1) % self.available_tools.len();
                self.reload_tool_config();
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    /// Handle key events while the tool-config overlay is open, delegating to
    /// the shared component. Enter/Esc close the overlay (they never submit or
    /// cancel the parent dialog).
    fn handle_tool_config_key(&mut self, key: KeyEvent) -> DialogResult<RestartData> {
        match handle_tool_config_key(
            key,
            &mut self.command_override,
            &mut self.extra_args,
            &mut self.tool_config_focused_field,
        ) {
            ToolConfigOutcome::Close => self.tool_config_mode = false,
            ToolConfigOutcome::Continue => {}
        }
        DialogResult::Continue
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Wide enough that the Tool row's "(configured)  Ctrl+P: edit" suffix
        // isn't clipped (the cycler + suffix run past the old 54-col width).
        let block = super::dialog_block(" Restart Session ", theme);
        let (_, inner) = super::render_dialog_frame(frame, area, 64, 14, block);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(1), // Title row
                Constraint::Length(1), // Current profile
                Constraint::Length(1), // Current tool
                Constraint::Length(1), // Spacer
                Constraint::Length(1), // Profile selector
                Constraint::Length(1), // Tool selector
                Constraint::Length(1), // Spacer
                Constraint::Min(1),    // Hint
            ])
            .split(inner);

        let title_line = Line::from(vec![
            Span::styled("Session: ", Style::default().fg(theme.dimmed)),
            Span::styled(&self.current_title, Style::default().fg(theme.text)),
        ]);
        frame.render_widget(Paragraph::new(title_line), chunks[0]);

        let current_profile_line = Line::from(vec![
            Span::styled("Current profile: ", Style::default().fg(theme.dimmed)),
            Span::styled(&self.current_profile, Style::default().fg(theme.text)),
        ]);
        frame.render_widget(Paragraph::new(current_profile_line), chunks[1]);

        let current_tool_line = Line::from(vec![
            Span::styled("Current tool:    ", Style::default().fg(theme.dimmed)),
            Span::styled(&self.current_tool, Style::default().fg(theme.text)),
        ]);
        frame.render_widget(Paragraph::new(current_tool_line), chunks[2]);

        self.render_profile_selector(frame, chunks[4], theme);
        self.profile_selector_area = chunks[4];
        self.render_tool_selector(frame, chunks[5], theme);
        self.tool_selector_area = chunks[5];
        if let (Some(profile), None) = (self.selected_profile(), self.selected_tool()) {
            let error = Line::styled(
                super::no_agent_error(profile),
                Style::default().fg(theme.error),
            );
            frame.render_widget(Paragraph::new(error), chunks[6]);
        }
        self.render_hints(frame, chunks[7], theme);

        if let Some(rect) = self
            .hover
            .current_in(&[self.profile_selector_area, self.tool_selector_area])
        {
            paint_hover_bg(frame, rect, theme.selection);
        }

        if self.tool_config_mode {
            let selected_tool = self
                .available_tools
                .get(self.tool_index)
                .or_else(|| self.available_tools.first())
                .map(String::as_str)
                .unwrap_or("claude");
            self.tool_config_rects = render_tool_config_overlay(
                frame,
                area,
                selected_tool,
                &self.command_override,
                &self.extra_args,
                self.tool_config_focused_field,
                theme,
            );
        }
    }

    /// Profile picker, rendered via the shared `profile_cycler_spans` so the
    /// New and Restart modals stay visually identical.
    fn render_profile_selector(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let value = self
            .available_profiles
            .get(self.profile_index)
            .map(String::as_str)
            .unwrap_or("(none)");
        let spans = profile_cycler_spans(
            "Profile:",
            value,
            self.available_profiles.len(),
            self.is_profile_field(),
            theme,
        );
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    /// AI-engine picker via the shared `tool_cycler_spans`. Restart has no
    /// digit hotkeys, so it keeps the `[n/m]` badge; the "(configured)" summary
    /// and Ctrl+P hint make the tool-config overlay discoverable inline.
    fn render_tool_selector(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let value = self
            .available_tools
            .get(self.tool_index)
            .map(String::as_str)
            .unwrap_or("(none)");
        let mut spans = tool_cycler_spans(
            "Tool:",
            value,
            self.tool_index,
            self.available_tools.len(),
            false,
            self.is_tool_field(),
            theme,
        );
        let has_config =
            !self.extra_args.value().is_empty() || !self.command_override.value().is_empty();
        spans.extend(tool_row_suffix_spans(
            value,
            has_config,
            self.is_tool_field(),
            theme,
        ));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_hints(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Ctrl+P is surfaced inline next to the Tool row (see
        // `render_tool_selector`), so it stays out of this footer.
        let hint = Line::from(vec![
            Span::styled("Tab", Style::default().fg(theme.hint)),
            Span::raw(" switch  "),
            Span::styled("← →", Style::default().fg(theme.hint)),
            Span::raw(" cycle  "),
            Span::styled("Enter", Style::default().fg(theme.hint)),
            Span::raw(" restart  "),
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::raw(" cancel"),
        ]);
        frame.render_widget(Paragraph::new(hint), area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::{declare_profile_agents, isolate_app_dir};
    use crate::tui::dialogs::test_keys::{ctrl_key, key, shift_key};

    fn profiles() -> Vec<String> {
        ["default", "work", "personal"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn tools() -> AvailableTools {
        AvailableTools::with_tools(&["claude", "codex", "pi"])
    }

    /// A dialog with no pre-existing command override or extra args.
    fn dialog() -> RestartDialog {
        RestartDialog::new("S", "default", "claude", "", "", profiles(), tools())
    }

    /// A dialog seeded with live overrides on its current tool.
    fn configured() -> RestartDialog {
        RestartDialog::new(
            "S",
            "default",
            "claude",
            "claude-wrapper",
            "--foo",
            profiles(),
            tools(),
        )
    }

    /// Open the tool-config overlay, which only Ctrl+P on the tool field does.
    fn with_overlay() -> RestartDialog {
        let mut d = dialog();
        d.focused_field = 1;
        d.handle_key(ctrl_key(KeyCode::Char('p')));
        assert!(d.tool_config_mode);
        d
    }

    fn submitted(result: DialogResult<RestartData>) -> RestartData {
        match result {
            DialogResult::Submit(data) => data,
            _ => panic!("expected Submit"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn new_seeds_from_the_current_session() {
        let _home = isolate_app_dir();
        let d = RestartDialog::new("My Sess", "work", "codex", "", "", profiles(), tools());
        assert_eq!((d.profile_index, d.tool_index, d.focused_field), (1, 1, 0));

        let d = RestartDialog::new("S", "ghost", "ghost-tool", "", "", profiles(), tools());
        assert_eq!(d.profile_index, 0);
        assert_eq!(d.selected_tool(), Some("ghost-tool"));

        let d = configured();
        assert_eq!(d.command_override.value(), "claude-wrapper");
        assert_eq!(d.extra_args.value(), "--foo");
        assert!(!d.tool_config_mode);
    }

    #[test]
    #[serial_test::serial]
    fn submits_only_what_changed() {
        let _home = isolate_app_dir();
        let unchanged = submitted(dialog().handle_key(key(KeyCode::Enter)));
        assert_eq!(unchanged.profile, None);
        assert_eq!(unchanged.tool, None);
        assert_eq!(unchanged.extra_args, None);
        assert_eq!(unchanged.command_override, None);

        // Seeded overrides that were never edited also submit as None.
        let untouched = submitted(configured().handle_key(key(KeyCode::Enter)));
        assert_eq!(untouched.command_override, None);
        assert_eq!(untouched.extra_args, None);

        let mut d = dialog();
        d.handle_key(key(KeyCode::Right));
        assert_eq!(
            submitted(d.handle_key(key(KeyCode::Enter))).profile,
            Some("work".to_string())
        );

        assert!(matches!(
            dialog().handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        assert!(matches!(
            dialog().handle_key(key(KeyCode::Char('x'))),
            DialogResult::Continue
        ));

        // A pathological empty profile list must not index-panic; the dialog
        // refuses to submit and leaves the decision to the caller.
        let mut empty = RestartDialog::new("S", "default", "claude", "", "", vec![], tools());
        assert!(matches!(
            empty.handle_key(key(KeyCode::Enter)),
            DialogResult::Continue
        ));
    }

    #[test]
    #[serial_test::serial]
    fn tab_and_arrows_move_focus_and_cycle_the_profile() {
        let _home = isolate_app_dir();
        let mut d = dialog();
        for expected in [1, 0] {
            d.handle_key(key(KeyCode::Tab));
            assert_eq!(d.focused_field, expected);
        }
        for expected in [1, 0] {
            d.handle_key(shift_key(KeyCode::Tab));
            assert_eq!(d.focused_field, expected);
        }

        // Right and Space cycle forward, Left backward, both wrapping.
        for code in [KeyCode::Right, KeyCode::Char(' ')] {
            let mut d = dialog();
            for expected in [1, 2, 0] {
                d.handle_key(key(code));
                assert_eq!(d.profile_index, expected);
            }
        }
        let mut d = dialog();
        for expected in [2, 1] {
            d.handle_key(key(KeyCode::Left));
            assert_eq!(d.profile_index, expected);
        }
    }

    #[test]
    #[serial_test::serial]
    fn cycling_the_tool_leaves_the_profile_and_live_overrides_intact() {
        let _home = isolate_app_dir();
        let mut d = dialog();
        d.focused_field = 1;
        for (code, expected) in [(KeyCode::Right, 1), (KeyCode::Left, 0), (KeyCode::Left, 2)] {
            d.handle_key(key(code));
            assert_eq!(d.tool_index, expected);
        }
        assert_eq!(d.profile_index, 0, "a tool override must not snap profile");

        let mut d = dialog();
        d.focused_field = 1;
        d.handle_key(key(KeyCode::Right));
        let data = submitted(d.handle_key(key(KeyCode::Enter)));
        assert_eq!(data.profile, None);
        assert_eq!(data.tool, Some("codex".to_string()));

        // Cycling away and back restores the session's live overrides rather
        // than the new tool's config defaults, so the round trip is a no-op.
        let mut d = configured();
        d.focused_field = 1;
        d.handle_key(key(KeyCode::Right));
        d.handle_key(key(KeyCode::Left));
        assert_eq!(d.tool_index, 0);
        assert_eq!(d.command_override.value(), "claude-wrapper");
        assert_eq!(d.extra_args.value(), "--foo");
        let data = submitted(d.handle_key(key(KeyCode::Enter)));
        assert_eq!(data.tool, None);
        assert_eq!(data.command_override, None);
        assert_eq!(data.extra_args, None);
    }

    #[test]
    #[serial_test::serial]
    fn tool_config_overlay_opens_only_from_the_tool_field() {
        let _home = isolate_app_dir();
        let mut d = dialog();
        d.handle_key(ctrl_key(KeyCode::Char('p')));
        assert!(!d.tool_config_mode, "profile field has no overlay");
        assert_eq!(with_overlay().tool_config_focused_field, 0);
    }

    #[test]
    #[serial_test::serial]
    fn tool_config_edits_both_fields_and_submits_them() {
        let _home = isolate_app_dir();
        let mut d = with_overlay();
        d.handle_key(key(KeyCode::Char('z')));
        assert_eq!(d.command_override.value(), "z");
        for expected in [1, 0] {
            d.handle_key(key(KeyCode::Tab));
            assert_eq!(d.tool_config_focused_field, expected);
        }

        for (tabs, arg, command) in [(1, Some("-v"), None), (0, None, Some("w"))] {
            let mut d = with_overlay();
            for _ in 0..tabs {
                d.handle_key(key(KeyCode::Tab));
            }
            for c in arg.or(command).expect("one field edited").chars() {
                d.handle_key(key(KeyCode::Char(c)));
            }
            d.handle_key(key(KeyCode::Enter));
            let data = submitted(d.handle_key(key(KeyCode::Enter)));
            assert_eq!(data.extra_args.as_deref(), arg);
            assert_eq!(data.command_override.as_deref(), command);
        }

        // Esc and Enter both leave the overlay without deciding the dialog.
        for code in [KeyCode::Esc, KeyCode::Enter] {
            let mut d = with_overlay();
            assert!(matches!(d.handle_key(key(code)), DialogResult::Continue));
            assert!(!d.tool_config_mode);
        }
    }

    #[test]
    #[serial_test::serial]
    fn clicks_in_the_overlay_focus_a_field_and_a_miss_changes_nothing() {
        let _home = isolate_app_dir();
        let mut d = with_overlay();
        // Staged manually; the real rects come from render().
        d.tool_config_rects = vec![(0, Rect::new(2, 4, 60, 1)), (1, Rect::new(2, 6, 60, 1))];
        for (row, expected) in [(6, 1), (4, 0)] {
            d.handle_click(4, row);
            assert_eq!(d.tool_config_focused_field, expected);
        }

        // A click that misses every rect is swallowed: it must not move focus
        // or cycle the selectors hidden beneath the overlay.
        let tool_index = d.tool_index;
        d.handle_click(0, 0);
        assert_eq!(d.tool_config_focused_field, 0);
        assert_eq!(d.tool_index, tool_index);
    }

    #[test]
    #[serial_test::serial]
    fn hover_highlights_a_selector_without_moving_focus() {
        let _home = isolate_app_dir();
        let mut d = dialog();
        d.profile_selector_area = Rect::new(2, 4, 50, 1);
        d.tool_selector_area = Rect::new(2, 5, 50, 1);
        assert!(d.handle_hover(5, 5));
        assert_eq!(d.hover.current(), Some(d.tool_selector_area));
        assert_eq!(d.focused_field, 0, "hover must not move the focused field");
        assert!(d.handle_hover(99, 99));
        assert_eq!(d.hover.current(), None);
    }

    #[test]
    #[serial_test::serial]
    fn deprecated_tool_badge_survives_a_constrained_configured_row() {
        let _home = isolate_app_dir();
        // Real geometry: 64 columns leaves a 60-column inner row. With three
        // tools, a command override and extra args, the lifecycle suffix has
        // to survive the trailing configuration metadata.
        use ratatui::{backend::TestBackend, Terminal};

        for (tool, deprecated) in [("gemini", true), ("claude", false)] {
            let mut dialog = RestartDialog::new(
                "fix bug",
                "default",
                tool,
                "custom-wrapper",
                "--model long --verbose",
                vec!["default".to_string()],
                AvailableTools::with_tools(&["claude", "codex", "gemini"]),
            );
            dialog.focused_field = 1;
            let mut terminal = Terminal::new(TestBackend::new(64, 14)).expect("terminal");
            let theme = crate::tui::styles::Theme::default();
            terminal
                .draw(|frame| dialog.render(frame, frame.area(), &theme))
                .expect("render");
            let content = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert_eq!(
                content.contains("⚠ deprecated"),
                deprecated,
                "{tool}: {content}"
            );
            assert!(content.contains("(configured)"), "{tool}: {content}");
            assert!(content.contains("Ctrl+P"), "{tool}: {content}");
            if deprecated {
                assert!(content.contains("(configured) Ctrl+P"), "{content}");
            }
        }
    }

    enum Act {
        Open,
        Press(KeyCode),
        Click,
    }

    type Profile<'a> = (&'a str, &'a [&'a str], Option<&'a str>);
    type Step<'a> = (Act, &'a [&'a str], &'a str);

    struct Case<'a> {
        name: &'a str,
        session_profile: &'a str,
        session_tool: &'a str,
        profiles: &'a [Profile<'a>],
        steps: &'a [Step<'a>],
    }

    const RIGHT: Act = Act::Press(KeyCode::Right);
    const LEFT: Act = Act::Press(KeyCode::Left);
    const CACHED: &[&str] = &["claude", "codex"];
    const ALPHA_LIST: &[&str] = &["claude", "codex", "alpha-agent"];
    const ALPHA_AND_REMOVED: &[&str] = &["claude", "codex", "alpha-agent", "removed-agent"];
    const BETA_LIST: &[&str] = &["claude", "codex", "beta-agent"];
    const ALPHA_AGENT: Profile = ("alpha", &["alpha-agent"], None);
    const PLAIN_ALPHA: Profile = ("alpha", &[], None);
    const PLAIN_BETA: Profile = ("beta", &[], None);

    #[test]
    #[serial_test::serial]
    fn the_agent_list_and_selection_follow_the_selected_profile() {
        let cases = [
            Case {
                name: "each profile lists its own custom agent",
                session_profile: "alpha",
                session_tool: "claude",
                profiles: &[ALPHA_AGENT, ("beta", &["beta-agent"], None)],
                steps: &[
                    (Act::Open, ALPHA_LIST, "claude"),
                    (RIGHT, BETA_LIST, "claude"),
                    (LEFT, ALPHA_LIST, "claude"),
                ],
            },
            Case {
                name: "an uninstalled built-in stays listed and selected in its own profile",
                session_profile: "alpha",
                session_tool: "gemini",
                profiles: &[PLAIN_ALPHA, PLAIN_BETA],
                steps: &[
                    (Act::Open, &["claude", "codex", "gemini"], "gemini"),
                    (RIGHT, CACHED, "claude"),
                    (LEFT, &["claude", "codex", "gemini"], "gemini"),
                ],
            },
            Case {
                name: "a removed custom agent stays listed and selected",
                session_profile: "alpha",
                session_tool: "removed-agent",
                profiles: &[ALPHA_AGENT, PLAIN_BETA],
                steps: &[(Act::Open, ALPHA_AND_REMOVED, "removed-agent")],
            },
            Case {
                name: "the agent stays when the session's profile no longer exists",
                session_profile: "gone",
                session_tool: "removed-agent",
                profiles: &[ALPHA_AGENT, PLAIN_BETA],
                steps: &[
                    (Act::Open, ALPHA_AND_REMOVED, "removed-agent"),
                    (RIGHT, CACHED, "claude"),
                    (LEFT, ALPHA_AND_REMOVED, "removed-agent"),
                ],
            },
            Case {
                name: "a default agent declared in the profile is selected",
                session_profile: "alpha",
                session_tool: "alpha-agent",
                profiles: &[ALPHA_AGENT, ("beta", &["beta-agent"], Some("beta-agent"))],
                steps: &[
                    (Act::Open, ALPHA_LIST, "alpha-agent"),
                    (RIGHT, BETA_LIST, "beta-agent"),
                ],
            },
            Case {
                name: "the profile's default wins over the agent selected before",
                session_profile: "alpha",
                session_tool: "alpha-agent",
                profiles: &[
                    ALPHA_AGENT,
                    ("beta", &["alpha-agent", "beta-agent"], Some("beta-agent")),
                ],
                steps: &[
                    (Act::Open, ALPHA_LIST, "alpha-agent"),
                    (
                        RIGHT,
                        &["claude", "codex", "alpha-agent", "beta-agent"],
                        "beta-agent",
                    ),
                ],
            },
            Case {
                name: "no default selects the first agent",
                session_profile: "alpha",
                session_tool: "alpha-agent",
                profiles: &[ALPHA_AGENT, PLAIN_BETA],
                steps: &[
                    (Act::Open, ALPHA_LIST, "alpha-agent"),
                    (RIGHT, CACHED, "claude"),
                ],
            },
            Case {
                name: "an unlisted default selects the first agent",
                session_profile: "alpha",
                session_tool: "alpha-agent",
                profiles: &[ALPHA_AGENT, ("beta", &[], Some("ghost"))],
                steps: &[
                    (Act::Open, ALPHA_LIST, "alpha-agent"),
                    (RIGHT, CACHED, "claude"),
                ],
            },
            Case {
                name: "a listed agent stays selected when its position changes",
                session_profile: "alpha",
                session_tool: "alpha-agent",
                profiles: &[ALPHA_AGENT, ("beta", &["aaa-extra", "alpha-agent"], None)],
                steps: &[
                    (Act::Open, ALPHA_LIST, "alpha-agent"),
                    (
                        RIGHT,
                        &["claude", "codex", "aaa-extra", "alpha-agent"],
                        "alpha-agent",
                    ),
                ],
            },
            Case {
                name: "away and back selects the session's agent, not the profile default",
                session_profile: "alpha",
                session_tool: "codex",
                profiles: &[("alpha", &[], Some("claude")), PLAIN_BETA],
                steps: &[
                    (Act::Open, CACHED, "codex"),
                    (RIGHT, CACHED, "codex"),
                    (LEFT, CACHED, "codex"),
                ],
            },
            Case {
                name: "click on Profile lists the next profile's agents and selects its default",
                session_profile: "alpha",
                session_tool: "alpha-agent",
                profiles: &[ALPHA_AGENT, ("beta", &["beta-agent"], Some("codex"))],
                steps: &[
                    (Act::Open, ALPHA_LIST, "alpha-agent"),
                    (Act::Click, BETA_LIST, "codex"),
                ],
            },
        ];

        let mut mismatches = Vec::new();
        for case in cases {
            let _home = isolate_app_dir();
            for (profile, agents, default_tool) in case.profiles {
                declare_profile_agents(profile, agents, *default_tool);
            }
            let mut d = RestartDialog::new(
                "S",
                case.session_profile,
                case.session_tool,
                "",
                "",
                case.profiles
                    .iter()
                    .map(|(profile, ..)| profile.to_string())
                    .collect(),
                AvailableTools::with_tools(CACHED),
            );
            d.profile_selector_area = Rect::new(2, 4, 50, 1);
            for (index, (act, listed, selected)) in case.steps.iter().enumerate() {
                match act {
                    Act::Open => {}
                    Act::Press(code) => {
                        d.handle_key(key(*code));
                    }
                    Act::Click => {
                        d.handle_click(4, 4);
                    }
                }
                let kept = *selected == case.session_tool;
                let submitted = submitted(d.handle_key(key(KeyCode::Enter)));
                let observed = (
                    d.available_tools.clone(),
                    d.selected_tool().map(str::to_string),
                    submitted.tool,
                );
                let expected = (
                    listed
                        .iter()
                        .map(|tool| tool.to_string())
                        .collect::<Vec<_>>(),
                    Some(selected.to_string()),
                    (!kept).then(|| selected.to_string()),
                );
                if observed != expected {
                    mismatches.push(format!(
                        "{} (step {index}): expected {expected:?}, got {observed:?}",
                        case.name
                    ));
                }
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    #[serial_test::serial]
    fn a_profile_with_no_agent_refuses_restart() {
        use crate::tui::dialogs::test_render::{draw, text};

        let _home = isolate_app_dir();
        declare_profile_agents("staffed", &["acct-agent"], None);
        declare_profile_agents("bare", &[], None);
        let mut d = RestartDialog::new(
            "S",
            "staffed",
            "acct-agent",
            "acct-agent-cmd",
            "--foo",
            vec!["staffed".to_string(), "bare".to_string()],
            AvailableTools::with_tools(&[]),
        );

        d.handle_key(key(KeyCode::Right));
        assert!(matches!(
            d.handle_key(key(KeyCode::Enter)),
            DialogResult::Continue
        ));
        let screen = text(&draw(80, 20, |f, theme| d.render(f, f.area(), theme)));
        assert!(
            screen.contains("No agent is available in profile \"bare\"."),
            "{screen}"
        );
        assert!(!screen.contains("(configured)"), "{screen}");

        d.handle_key(key(KeyCode::Left));
        let back = submitted(d.handle_key(key(KeyCode::Enter)));
        assert_eq!((back.profile, back.tool), (None, None));
        assert_eq!((back.command_override, back.extra_args), (None, None));
    }
}
