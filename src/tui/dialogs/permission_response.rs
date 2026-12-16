//! Answer a session's pending permission prompt.
//!
//! A terminal session gets the exact keystrokes a human would type, without
//! attaching: AoE never parses pane content to detect or validate the prompt,
//! and the user has already seen it on the pane. A structured session resolves
//! the daemon-reported approval nonce through ACP, showing the tool, target
//! and destructive flag from its projection. Allow Always is offered whenever
//! the agent's mapping has it, and always on the ACP path.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::components::text::{prefix_within_width, rendered_width, truncate_to_width};
use crate::tui::styles::{has_min_contrast, Theme};

/// Contrast floor for the focused choice against the dialog background. The
/// tightest builtin clears 2.64; a duller custom `accent` falls back to
/// `theme.text` rather than rendering illegibly.
const MIN_FOCUSED_CONTRAST_RATIO: f32 = 2.5;

/// Focused choice: bold `theme.accent`, the fg-only treatment `render_yes_no`
/// gives its focused button. `theme.selection` is a background token and as a
/// foreground would make the focused choice the dimmest item on the row, so
/// focus is carried by the gap to `theme.dimmed` instead.
fn focused_choice_style(theme: &Theme) -> Style {
    let fg = if has_min_contrast(theme.accent, theme.background, MIN_FOCUSED_CONTRAST_RATIO) {
        theme.accent
    } else {
        theme.text
    };
    Style::default().fg(fg).bold()
}

fn unfocused_choice_style(theme: &Theme) -> Style {
    Style::default().fg(theme.dimmed)
}

/// Which choice the user picked; not every agent offers `AllowAlways`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionResponseChoice {
    Allow,
    AllowAlways,
    Deny,
}

enum ApprovalDetail {
    Integration(String),
    Structured {
        tool_name: String,
        target: String,
        destructive: bool,
    },
}

struct TitleWindow {
    text: String,
    start: usize,
    content_width: usize,
    has_more: bool,
}

fn title_window(title: &str, offset: usize, width: usize) -> TitleWindow {
    let prefix = prefix_within_width(title, offset);
    let remaining = &title[prefix.len()..];
    let start = rendered_width(prefix);
    let left_width = if start > 0 { 2 } else { 0 };
    let available = width.saturating_sub(left_width);
    let has_more = rendered_width(remaining) > available;
    let content_width = available.saturating_sub(if has_more { 2 } else { 0 });
    let content = prefix_within_width(remaining, content_width);
    let mut text = String::with_capacity(content.len() + 4);
    if start > 0 {
        text.push_str("< ");
    }
    text.push_str(content);
    if has_more {
        text.push_str(" >");
    }
    TitleWindow {
        text,
        start,
        content_width: rendered_width(content),
        has_more,
    }
}

pub struct PermissionResponseDialog {
    session_title: String,
    choices: Vec<(&'static str, PermissionResponseChoice)>,
    focused: usize,
    detail: Option<ApprovalDetail>,
    /// Horizontal cell offset into an integration title.
    title_scroll: usize,
    /// Approximate page advance, set from the rendered header width.
    title_page_size: usize,
    /// Click rects parallel to `choices`.
    choice_rects: Vec<Rect>,
    /// The hovered choice. Visual only; never moves `focused`.
    hover: HoverState,
}

const ALL_CHOICES: [(&str, PermissionResponseChoice); 3] = [
    ("Allow", PermissionResponseChoice::Allow),
    ("Allow Always", PermissionResponseChoice::AllowAlways),
    ("Deny", PermissionResponseChoice::Deny),
];

fn retry_choices(accepted: &str) -> Vec<(&'static str, PermissionResponseChoice)> {
    match accepted {
        "Allow" => vec![("Allow", PermissionResponseChoice::Allow)],
        "AllowAlways" => vec![("Allow Always", PermissionResponseChoice::AllowAlways)],
        "Deny" => vec![("Deny", PermissionResponseChoice::Deny)],
        _ => ALL_CHOICES.to_vec(),
    }
}

impl PermissionResponseDialog {
    pub fn new(session_title: &str, allow_always: Option<&[crate::agents::KeyToken<'_>]>) -> Self {
        Self::build(session_title, allow_always.is_some(), None)
    }

    pub fn integration(session_title: &str, prompt_title: &str, allow_always: bool) -> Self {
        Self::build(
            session_title,
            allow_always,
            Some(ApprovalDetail::Integration(prompt_title.to_owned())),
        )
    }

    /// A wake retry for an integration prompt, offering only the accepted choice.
    pub fn integration_retry(session_title: &str, prompt_title: &str, accepted: &str) -> Self {
        let mut dialog = Self::build(
            session_title,
            false,
            Some(ApprovalDetail::Integration(prompt_title.to_owned())),
        );
        dialog.choices = retry_choices(accepted);
        dialog
    }

    /// Show the ACP tool, target and destructive flag before resolving its request.
    pub fn structured(
        session_title: &str,
        tool_name: &str,
        target: &str,
        destructive: bool,
    ) -> Self {
        Self::build(
            session_title,
            true,
            Some(ApprovalDetail::Structured {
                tool_name: tool_name.to_owned(),
                target: target.to_owned(),
                destructive,
            }),
        )
    }

    /// A wake retry for the decision already accepted, so only that choice is offered.
    pub fn structured_retry(
        session_title: &str,
        tool_name: &str,
        target: &str,
        destructive: bool,
        accepted: &str,
    ) -> Self {
        let mut dialog = Self::build(
            session_title,
            false,
            Some(ApprovalDetail::Structured {
                tool_name: tool_name.to_owned(),
                target: target.to_owned(),
                destructive,
            }),
        );
        dialog.choices = retry_choices(accepted);
        dialog
    }

    fn offers(&self, choice: PermissionResponseChoice) -> bool {
        self.choices.iter().any(|(_, offered)| *offered == choice)
    }

    fn build(
        session_title: &str,
        supports_allow_always: bool,
        detail: Option<ApprovalDetail>,
    ) -> Self {
        let choices = ALL_CHOICES
            .into_iter()
            .filter(|(_, choice)| {
                supports_allow_always || *choice != PermissionResponseChoice::AllowAlways
            })
            .collect();
        Self {
            session_title: session_title.to_string(),
            choices,
            focused: 0,
            detail,
            title_scroll: 0,
            title_page_size: 1,
            choice_rects: Vec::new(),
            hover: HoverState::default(),
        }
    }

    fn scroll_title(&mut self, down: bool) {
        let Some(ApprovalDetail::Integration(title)) = self.detail.as_ref() else {
            return;
        };
        let window = title_window(title, self.title_scroll, self.title_page_size + 4);
        if down {
            if window.has_more {
                self.title_scroll = window.start + window.content_width.saturating_sub(2).max(1);
            }
        } else {
            self.title_scroll = window.start.saturating_sub(self.title_page_size);
        }
    }

    /// The direct key for the clicked choice, for the caller to press.
    pub fn handle_click(&self, col: u16, row: u16) -> Option<KeyEvent> {
        let pos = Position::from((col, row));
        let idx = self.choice_rects.iter().position(|r| r.contains(pos))?;
        let key = match self.choices[idx].1 {
            PermissionResponseChoice::Allow => 'a',
            PermissionResponseChoice::AllowAlways => 'A',
            PermissionResponseChoice::Deny => 'd',
        };
        Some(KeyEvent::from(KeyCode::Char(key)))
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.hover.update(col, row, &self.choice_rects)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<PermissionResponseChoice> {
        match key.code {
            KeyCode::PageUp => {
                self.scroll_title(false);
                DialogResult::Continue
            }
            KeyCode::PageDown => {
                self.scroll_title(true);
                DialogResult::Continue
            }
            KeyCode::Esc => DialogResult::Cancel,
            KeyCode::Enter => DialogResult::Submit(self.choices[self.focused].1),
            KeyCode::Left | KeyCode::Up => {
                self.focused = (self.focused + self.choices.len() - 1) % self.choices.len();
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                self.focused = super::cycle_focus(self.focused, self.choices.len(), false);
                DialogResult::Continue
            }
            // a/d mirror structured_view/input.rs; A offered only when the
            // agent has allow_always, and a retry offers only its accepted choice.
            KeyCode::Char('a') if self.offers(PermissionResponseChoice::Allow) => {
                DialogResult::Submit(PermissionResponseChoice::Allow)
            }
            KeyCode::Char('A') if self.offers(PermissionResponseChoice::AllowAlways) => {
                DialogResult::Submit(PermissionResponseChoice::AllowAlways)
            }
            KeyCode::Char('d') | KeyCode::Char('D')
                if self.offers(PermissionResponseChoice::Deny) =>
            {
                DialogResult::Submit(PermissionResponseChoice::Deny)
            }
            _ => DialogResult::Continue,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block =
            super::toned_dialog_block(" Respond to Permission Prompt ", theme.accent, theme.accent);
        let (_, inner) = super::render_dialog_frame(frame, area, 56, 9, block);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(inner);

        let width = chunks[0].width as usize;
        self.title_page_size = width.saturating_sub(4).max(1);
        let mut header_lines = Vec::with_capacity(3);
        header_lines.push(Line::from(Span::styled(
            truncate_to_width(&self.session_title, width),
            Style::default().fg(theme.title).bold(),
        )));
        let mut can_page_title = false;
        match &self.detail {
            Some(ApprovalDetail::Integration(title)) => {
                let window = title_window(title, self.title_scroll, width);
                can_page_title = window.has_more || window.start > 0;
                header_lines.push(Line::from(Span::styled(
                    window.text,
                    Style::default().fg(theme.text),
                )));
            }
            Some(ApprovalDetail::Structured {
                tool_name,
                target,
                destructive,
            }) => {
                let warning = if *destructive { "destructive: " } else { "" };
                header_lines.push(Line::from(vec![
                    Span::styled(warning, Style::default().fg(theme.error).bold()),
                    Span::styled(
                        truncate_to_width(tool_name, width.saturating_sub(warning.len())),
                        Style::default().fg(theme.text),
                    ),
                ]));
                header_lines.push(Line::from(Span::styled(
                    truncate_to_width(target, width),
                    Style::default().fg(theme.text),
                )));
            }
            None => header_lines.push(Line::from(Span::styled(
                "AoE sends these as raw keystrokes; make sure the prompt is on screen.",
                Style::default().fg(theme.dimmed),
            ))),
        }
        let header = Paragraph::new(header_lines).wrap(Wrap { trim: false });
        frame.render_widget(header, chunks[0]);

        const GAP: u16 = 3;
        let mut spans = Vec::new();
        let mut offsets = Vec::with_capacity(self.choices.len());
        let mut used: u16 = 0;
        for (i, (label, _)) in self.choices.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw(" ".repeat(GAP as usize)));
                used += GAP;
            }
            let width = label.len() as u16 + 2;
            offsets.push((used, width));
            used += width;
            let style = if i == self.focused {
                focused_choice_style(theme)
            } else {
                unfocused_choice_style(theme)
            };
            spans.push(Span::styled(format!("[{}]", label), style));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).alignment(Alignment::Center),
            chunks[1],
        );
        let row = chunks[1];
        self.choice_rects.clear();
        if row.width >= used && row.height > 0 {
            let left = super::centered_x(row, used);
            self.choice_rects = offsets
                .into_iter()
                .map(|(x, w)| Rect::new(left + x, row.y, w, 1))
                .collect();
        }
        if let Some(rect) = self.hover.current_in(&self.choice_rects) {
            paint_hover_bg(frame, rect, theme.selection);
        }

        let mut keys = Vec::new();
        if self.offers(PermissionResponseChoice::Allow) {
            keys.push("a=allow");
        }
        if self.offers(PermissionResponseChoice::AllowAlways) {
            keys.push("A=always");
        }
        if self.offers(PermissionResponseChoice::Deny) {
            keys.push("d=deny");
        }
        keys.push("Esc=cancel");
        let mut hint = keys.join("  ");
        if can_page_title {
            hint.push_str("  PgUp/Dn:title");
        }
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(theme.dimmed),
            )))
            .alignment(Alignment::Center),
            chunks[2],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;

    /// Stand-in for a real agent's `allow_always` mapping. `Some(&[])` would
    /// also satisfy `.is_some()` but reads as "supported with zero
    /// keystrokes", a footgun if copy-pasted into a real `AgentDef`.
    const ALLOW_ALWAYS: Option<&[crate::agents::KeyToken<'static>]> =
        Some(&[crate::agents::KeyToken::Literal("2")]);

    fn dialog() -> PermissionResponseDialog {
        PermissionResponseDialog::new("test", ALLOW_ALWAYS)
    }

    #[test]
    fn each_choice_has_a_direct_key_and_a_focus_path() {
        // (key, the choice it submits outright)
        for (code, want) in [
            (KeyCode::Char('a'), PermissionResponseChoice::Allow),
            (KeyCode::Char('A'), PermissionResponseChoice::AllowAlways),
            (KeyCode::Char('d'), PermissionResponseChoice::Deny),
            // Allow is focused when the dialog opens.
            (KeyCode::Enter, PermissionResponseChoice::Allow),
        ] {
            assert!(
                matches!(dialog().handle_key(key(code)), DialogResult::Submit(got) if got == want),
                "{code:?}"
            );
        }

        // The arrows cycle focus in both directions, wrapping.
        for (code, want) in [
            (KeyCode::Right, PermissionResponseChoice::AllowAlways),
            (KeyCode::Left, PermissionResponseChoice::Deny),
        ] {
            let mut d = dialog();
            d.handle_key(key(code));
            assert!(
                matches!(d.handle_key(key(KeyCode::Enter)), DialogResult::Submit(got) if got == want),
                "{code:?}"
            );
        }

        assert!(matches!(
            dialog().handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn a_wake_retry_offers_only_its_accepted_choice() {
        let mut retry =
            PermissionResponseDialog::structured_retry("test", "Bash", "echo hi", false, "Deny");
        assert_eq!(retry.choices.len(), 1);
        assert_eq!(retry.choices[0].1, PermissionResponseChoice::Deny);
        assert!(matches!(
            retry.handle_key(key(KeyCode::Char('a'))),
            DialogResult::Continue
        ));
        assert!(matches!(
            retry.handle_key(key(KeyCode::Char('d'))),
            DialogResult::Submit(PermissionResponseChoice::Deny)
        ));
        assert!(matches!(
            retry.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(PermissionResponseChoice::Deny)
        ));

        let mut retry =
            PermissionResponseDialog::structured_retry("test", "Bash", "echo hi", false, "Allow");
        assert_eq!(retry.choices.len(), 1);
        assert!(matches!(
            retry.handle_key(key(KeyCode::Char('d'))),
            DialogResult::Continue
        ));
        assert!(matches!(
            retry.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(PermissionResponseChoice::Allow)
        ));
    }

    #[test]
    fn an_integration_wake_retry_offers_only_its_accepted_choice() {
        let mut retry =
            PermissionResponseDialog::integration_retry("test", "Run command?", "AllowAlways");
        assert_eq!(retry.choices.len(), 1);
        assert_eq!(retry.choices[0].1, PermissionResponseChoice::AllowAlways);
        assert!(matches!(
            retry.handle_key(key(KeyCode::Char('a'))),
            DialogResult::Continue
        ));
        assert!(matches!(
            retry.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(PermissionResponseChoice::AllowAlways)
        ));
    }

    #[test]
    fn an_agent_without_allow_always_neither_shows_nor_accepts_it() {
        let mut d = PermissionResponseDialog::new("test", None);
        assert_eq!(d.choices.len(), 2);
        assert!(matches!(
            d.handle_key(key(KeyCode::Char('A'))),
            DialogResult::Continue
        ));
        d.handle_key(key(KeyCode::Right));
        assert!(matches!(
            d.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(PermissionResponseChoice::Deny)
        ));
    }

    #[test]
    fn the_focused_choice_stays_legible_on_every_builtin_background() {
        // It paints a foreground on the dialog's own background, so its color
        // has to be a foreground token: every builtin's `accent` clears the
        // ratio, while a background surface token such as `theme.selection`
        // lands between 1.10:1 and 1.71:1 and would fail here.
        for name in crate::tui::styles::builtin_theme_names() {
            let theme = crate::tui::styles::load_theme(name);
            let style = focused_choice_style(&theme);
            let fg = style.fg.expect("focused choice must set a foreground");
            assert!(
                crate::tui::styles::has_min_contrast(
                    fg,
                    theme.background,
                    MIN_FOCUSED_CONTRAST_RATIO
                ),
                "{name}: focused choice fg is illegible on the theme background"
            );
            assert_eq!(style.bg, None, "{name}: focused choice must not set a bg");
            assert!(
                style.add_modifier.contains(ratatui::style::Modifier::BOLD),
                "{name}: focused choice must be bold"
            );
            assert_ne!(
                unfocused_choice_style(&theme).fg,
                style.fg,
                "{name}: focused and unfocused choices must differ"
            );
        }

        // A custom theme's `accent` is not contrast-checked on load, so one
        // too close to the background falls back to `theme.text`.
        let mut theme = crate::tui::styles::load_theme_with_mode("empire", false);
        theme.accent = theme.background;
        assert_eq!(focused_choice_style(&theme).fg, Some(theme.text));
    }

    #[test]
    fn the_approval_context_survives_labels_too_long_for_the_dialog() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let long_title = "session-one ".repeat(30);
        let long_tool = "Bash".repeat(30);
        let long_target = format!("rm -rf build/{}", "deep/".repeat(40));
        for (title, tool, target) in [
            ("session-one", "Bash", "rm -rf build"),
            (long_title.as_str(), "Bash", long_target.as_str()),
            ("session-one", long_tool.as_str(), "rm -rf build"),
        ] {
            let mut dialog = PermissionResponseDialog::structured(title, tool, target, true);
            let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
            terminal
                .draw(|f| dialog.render(f, f.area(), &theme))
                .unwrap();
            let out: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            for context in [
                "session-one",
                "Bash",
                "rm -rf build",
                "destructive",
                "[Allow]",
            ] {
                assert!(out.contains(context), "missing {context:?}:\n{out}");
            }
        }
    }

    #[test]
    fn provider_approval_renders_the_provider_prompt_title() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let mut dialog = PermissionResponseDialog::integration(
            "session-one",
            "Delete the production database?",
            false,
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme))
            .unwrap();
        let output: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(output.contains("session-one"));
        assert!(output.contains("Delete the production database?"));
    }

    #[test]
    fn integration_title_can_be_paged_before_submitting_allow() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let suffix = " [delete all customer records]";
        let title = format!(
            "Delete production data using{}{}",
            " with old backups".repeat(4),
            suffix
        );
        let mut dialog = PermissionResponseDialog::integration("session-one", &title, false);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let render = |dialog: &mut PermissionResponseDialog,
                      terminal: &mut Terminal<TestBackend>,
                      theme: &Theme| {
            terminal
                .draw(|frame| dialog.render(frame, frame.area(), theme))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };

        let first_page = render(&mut dialog, &mut terminal, &theme);
        assert!(first_page.contains("PgUp/Dn:title"));
        assert!(!first_page.contains(suffix));

        dialog.handle_key(key(KeyCode::PageDown));
        dialog.handle_key(key(KeyCode::PageDown));
        let last_page = render(&mut dialog, &mut terminal, &theme);
        assert!(last_page.contains(suffix));
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(PermissionResponseChoice::Allow)
        ));
    }
}
