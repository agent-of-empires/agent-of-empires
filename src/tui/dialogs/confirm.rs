//! Confirmation dialog

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::buttons::{render_buttons_with_focus, ButtonFocus};
use crate::tui::components::checkbox::{checkbox_line, CheckboxStyle};
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::components::text::wrapped_line_count;
use crate::tui::styles::Theme;

const DONT_ASK_AGAIN: &str = "dont_ask_again";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Checkbox(usize),
    Yes,
    No,
}

struct Checkbox {
    key: &'static str,
    label: String,
    checked: bool,
}

/// The dialog's emphasis color: destructive prompts alarm in red, routine
/// ones use a calmer amber so they do not read as data loss.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Destructive,
    Neutral,
}

pub struct ConfirmDialog {
    title: String,
    message: String,
    action: String,
    tone: Tone,
    /// Optional checkboxes the caller reads back by key on Submit.
    checkboxes: Vec<Checkbox>,
    /// Up/Down cycle through the checkboxes, then Yes, then No.
    focus: Focus,
    message_scroll: u16,
    message_scroll_max: u16,
    message_page: u16,
    message_unreadable: bool,
    /// An extra confirm key beside `y` and Enter, so the hotkey that opened
    /// the dialog also accepts it. Unset elsewhere, so no stray keystroke can
    /// fire an unrelated destructive confirm.
    confirm_char: Option<char>,
    /// Button labels, `("Yes", "No")` unless the caller names its verbs.
    buttons: (String, String),
    yes_button_area: Rect,
    no_button_area: Rect,
    checkbox_areas: Vec<Rect>,
    /// The hovered target. Visual only; never changes the focus.
    hover: HoverState,
}

impl ConfirmDialog {
    pub fn new(title: &str, message: &str, action: &str) -> Self {
        Self {
            title: title.to_string(),
            message: message.to_string(),
            action: action.to_string(),
            tone: Tone::Destructive,
            checkboxes: Vec::new(),
            focus: Focus::No,
            message_scroll: 0,
            message_scroll_max: 0,
            message_page: 1,
            message_unreadable: false,
            confirm_char: None,
            buttons: ("Yes".to_string(), "No".to_string()),
            yes_button_area: Rect::default(),
            no_button_area: Rect::default(),
            checkbox_areas: Vec::new(),
            hover: HoverState::default(),
        }
    }

    /// Use the calmer emphasis, for a confirm that is not about losing data.
    pub fn neutral(mut self) -> Self {
        self.tone = Tone::Neutral;
        self
    }

    /// Accept another key as confirm, so the hotkey that opened the dialog
    /// accepts it too. `Esc` / `n` still cancel.
    pub fn confirmed_by(mut self, c: char) -> Self {
        self.confirm_char = Some(c);
        self
    }

    /// Name what the buttons do, where "Yes" alone would not.
    pub fn buttons(mut self, yes: &str, no: &str) -> Self {
        self.buttons = (yes.to_string(), no.to_string());
        self
    }

    /// Offer a "don't warn me again" checkbox, unchecked to start.
    pub fn offering_dont_ask_again(self) -> Self {
        self.checkbox(DONT_ASK_AGAIN, "Don't warn me again")
    }

    /// Add a checkbox, unchecked to start, that `is_checked(key)` reads back.
    pub fn checkbox(mut self, key: &'static str, label: &str) -> Self {
        self.checkboxes.push(Checkbox {
            key,
            label: label.to_string(),
            checked: false,
        });
        self
    }

    pub fn is_checked(&self, key: &str) -> bool {
        self.checkboxes.iter().any(|c| c.key == key && c.checked)
    }

    pub fn dont_ask_again(&self) -> bool {
        self.is_checked(DONT_ASK_AGAIN)
    }

    /// Keys of the checked boxes, for a caller that reads them after the dialog closes.
    pub fn checked_keys(&self) -> Vec<&'static str> {
        self.checkboxes
            .iter()
            .filter(|c| c.checked)
            .map(|c| c.key)
            .collect()
    }

    /// Route a left-click: `Submit` on `[Yes]`, `Cancel` on `[No]`, a toggle
    /// on the "don't warn me again" checkbox, `None` anywhere else.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<()>> {
        let pos = ratatui::layout::Position::from((col, row));
        if let Some(i) = self.checkbox_areas.iter().position(|a| a.contains(pos)) {
            self.focus = Focus::Checkbox(i);
            self.checkboxes[i].checked = !self.checkboxes[i].checked;
            return Some(DialogResult::Continue);
        }
        if self.yes_button_area.contains(pos) {
            return Some(self.submit());
        }
        if self.no_button_area.contains(pos) {
            return Some(DialogResult::Cancel);
        }
        None
    }

    /// Highlight the button under the cursor without changing the focus:
    /// a drift between reading the prompt and pressing Enter must not flip
    /// which action fires. True when the highlight changed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let mut targets = vec![self.yes_button_area, self.no_button_area];
        targets.extend_from_slice(&self.checkbox_areas);
        self.hover.update(col, row, &targets)
    }

    pub fn action(&self) -> &str {
        &self.action
    }

    /// The `[Yes]` button hit-rect, populated on `render`. Test-only so a
    /// click path can be exercised at the exact coordinates the dialog draws.
    #[cfg(test)]
    pub(crate) fn yes_button_area_for_test(&self) -> ratatui::layout::Rect {
        self.yes_button_area
    }

    #[cfg(test)]
    pub(crate) fn checkbox_labels_for_test(&self) -> Vec<&str> {
        self.checkboxes.iter().map(|c| c.label.as_str()).collect()
    }

    /// Whether `c` is the opt-in confirm key, ignoring ASCII case.
    fn is_confirm_char(&self, c: char) -> bool {
        self.confirm_char
            .is_some_and(|k| k.eq_ignore_ascii_case(&c))
    }

    /// Focus order: checkboxes top to bottom, then Yes, then No.
    fn focus_order(&self) -> Vec<Focus> {
        (0..self.checkboxes.len())
            .map(Focus::Checkbox)
            .chain([Focus::Yes, Focus::No])
            .collect()
    }

    fn move_focus(&mut self, forward: bool) {
        let order = self.focus_order();
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[super::cycle_focus(i, order.len(), !forward)];
    }

    fn step_focus(&mut self, forward: bool) {
        let order = self.focus_order();
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[super::step_focus(i, order.len(), forward)];
    }

    fn toggle_focused_checkbox(&mut self) {
        if let Focus::Checkbox(i) = self.focus {
            self.checkboxes[i].checked = !self.checkboxes[i].checked;
        }
    }

    fn submit(&self) -> DialogResult<()> {
        if self.message_unreadable {
            DialogResult::Continue
        } else {
            DialogResult::Submit(())
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        // A modified key (Alt+Y from a paste burst, say) is never a dialog
        // choice. Only unmodified keys, and Shift for capitals, decide here.
        if !(key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) {
            return DialogResult::Continue;
        }
        match key.code {
            KeyCode::PageUp => {
                self.message_scroll = self.message_scroll.saturating_sub(self.message_page);
                DialogResult::Continue
            }
            KeyCode::PageDown => {
                self.message_scroll = self
                    .message_scroll
                    .saturating_add(self.message_page)
                    .min(self.message_scroll_max);
                DialogResult::Continue
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => DialogResult::Cancel,
            KeyCode::Enter => match self.focus {
                Focus::Yes => self.submit(),
                Focus::No => DialogResult::Cancel,
                Focus::Checkbox(_) => {
                    self.toggle_focused_checkbox();
                    DialogResult::Continue
                }
            },
            KeyCode::Char('y') | KeyCode::Char('Y') => self.submit(),
            KeyCode::Char(c) if self.is_confirm_char(c) => self.submit(),
            KeyCode::Char(' ') => {
                self.toggle_focused_checkbox();
                DialogResult::Continue
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.move_focus(false);
                DialogResult::Continue
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.move_focus(true);
                DialogResult::Continue
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.step_focus(false);
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.step_focus(true);
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Grow with the wrapped message until the terminal is full.
        let rows = self.checkboxes.len() as u16;
        // Widen for the longest checkbox row: "[x] " + label + " (space)" + border and margin.
        let widest_checkbox = self
            .checkboxes
            .iter()
            .map(|c| unicode_width::UnicodeWidthStr::width(c.label.as_str()) as u16 + 16)
            .max();
        let width: u16 = widest_checkbox.map_or(50, |w| w.max(56)).min(area.width);
        let text_width = width.saturating_sub(4).max(1);
        // Match `Paragraph::new(&str)`, which splits the message on line
        // breaks; a single wrapped Line would drop every `\n` and undercount.
        let message_rows = self
            .message
            .lines()
            .map(|line| wrapped_line_count(&Line::from(line), text_width))
            .sum::<usize>()
            .max(1);
        // Border, margin and buttons, plus the checkbox rows and their spacers.
        let chrome: u16 = if rows > 0 { 8 + rows } else { 6 };
        let min_height: u16 = if rows > 0 { 10 + rows } else { 8 };
        let message_rows = u16::try_from(message_rows).unwrap_or(u16::MAX);
        let height = message_rows
            .saturating_add(chrome)
            .max(min_height)
            .min(area.height);
        let dialog_area = super::centered_rect(area, width, height);

        frame.render_widget(Clear, dialog_area);

        let emphasis = match self.tone {
            Tone::Destructive => theme.error,
            Tone::Neutral => theme.waiting,
        };
        let mut block = super::toned_dialog_block(format!(" {} ", self.title), emphasis, emphasis);

        let inner = block.inner(dialog_area);

        let constraints: &[Constraint] = if rows > 0 {
            &[
                Constraint::Min(1),       // message
                Constraint::Length(1),    // spacer
                Constraint::Length(rows), // checkboxes
                Constraint::Length(1),    // spacer
                Constraint::Length(2),    // buttons
            ]
        } else {
            &[Constraint::Min(1), Constraint::Length(2)]
        };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);

        let visible_rows = chunks[0].height;
        self.message_page = visible_rows.max(1);
        self.message_scroll_max = message_rows.saturating_sub(visible_rows);
        self.message_scroll = self.message_scroll.min(self.message_scroll_max);
        self.message_unreadable = chunks[0].is_empty();
        let hint = if self.message_unreadable {
            Some(" Resize terminal ")
        } else if self.message_scroll_max > 0 {
            Some(" PgUp/PgDn: scroll ")
        } else {
            None
        };
        if let Some(hint) = hint {
            block =
                block.title_bottom(Line::styled(hint, Style::default().fg(theme.hint)).centered());
        }
        frame.render_widget(block, dialog_area);
        self.render_message(frame, chunks[0], theme);
        self.checkbox_areas.clear();
        if rows > 0 {
            for (i, c) in self.checkboxes.iter().enumerate() {
                let focused = self.focus == Focus::Checkbox(i);
                let line = checkbox_line(
                    theme,
                    &c.label,
                    focused.then_some("space"),
                    0,
                    c.checked,
                    focused,
                    CheckboxStyle::confirm(theme),
                );
                let row = Rect {
                    y: chunks[2].y + i as u16,
                    height: 1,
                    width: (line.width() as u16).min(chunks[2].width),
                    ..chunks[2]
                };
                frame.render_widget(Paragraph::new(line), row);
                self.checkbox_areas.push(row);
            }
            if let Some(rect) = self.hover.current_in(&self.checkbox_areas) {
                paint_hover_bg(frame, rect, theme.selection);
            }
        }
        let button_focus = match self.focus {
            Focus::Yes => ButtonFocus::Yes,
            Focus::No => ButtonFocus::No,
            Focus::Checkbox(_) => ButtonFocus::Neither,
        };
        let footer = chunks[chunks.len() - 1];
        let (yes, no) = render_buttons_with_focus(
            frame,
            Rect {
                height: footer.height.min(1),
                ..footer
            },
            theme,
            (&self.buttons.0, &self.buttons.1),
            button_focus,
            self.hover.current(),
        );
        self.yes_button_area = yes;
        self.no_button_area = no;
        if rows > 0 && footer.height > 1 {
            frame.render_widget(
                super::checkbox_hint(theme, footer.width),
                Rect {
                    y: footer.y + 1,
                    height: 1,
                    ..footer
                },
            );
        }
    }

    fn render_message(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let message = Paragraph::new(&*self.message)
            .style(Style::default().fg(theme.text))
            .wrap(Wrap { trim: true })
            .scroll((self.message_scroll, 0));
        frame.render_widget(message, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;

    fn dialog() -> ConfirmDialog {
        ConfirmDialog::new("Test", "Message", "action")
    }

    /// Draw `dialog` and return the screen as one newline-joined string plus
    /// the buffer, for tests that need cell colors.
    fn render_to(
        dialog: &mut ConfirmDialog,
        width: u16,
        height: u16,
    ) -> (String, ratatui::buffer::Buffer, crate::tui::styles::Theme) {
        use crate::tui::styles::load_theme;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let theme = load_theme("empire");
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| dialog.render(f, f.area(), &theme))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let screen: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        (screen, buf, theme)
    }

    #[test]
    fn keys_decide_the_dialog_and_move_the_selection() {
        assert_eq!(dialog().action(), "action");
        assert_eq!(dialog().focus, Focus::No, "No is the default");

        for code in [
            KeyCode::Esc,
            KeyCode::Char('n'),
            KeyCode::Char('N'),
            KeyCode::Enter,
        ] {
            assert!(
                matches!(dialog().handle_key(key(code)), DialogResult::Cancel),
                "{code:?}"
            );
        }
        for code in [KeyCode::Char('y'), KeyCode::Char('Y')] {
            assert!(
                matches!(dialog().handle_key(key(code)), DialogResult::Submit(())),
                "{code:?}"
            );
        }
        assert!(matches!(
            dialog().handle_key(key(KeyCode::Char('x'))),
            DialogResult::Continue
        ));

        let mut d = dialog();
        d.focus = Focus::Yes;
        assert!(matches!(
            d.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(())
        ));

        // Left / h and Right / l step along checkboxes, Yes, No without wrapping,
        // so the arrows reach a checkbox the way Tab does.
        for (checkboxes, start, code, want) in [
            (0, Focus::No, KeyCode::Left, Focus::Yes),
            (0, Focus::Yes, KeyCode::Right, Focus::No),
            (0, Focus::No, KeyCode::Char('l'), Focus::No),
            (0, Focus::Yes, KeyCode::Char('h'), Focus::Yes),
            (1, Focus::Yes, KeyCode::Left, Focus::Checkbox(0)),
            (
                1,
                Focus::Checkbox(0),
                KeyCode::Char('h'),
                Focus::Checkbox(0),
            ),
            (1, Focus::Checkbox(0), KeyCode::Right, Focus::Yes),
        ] {
            let mut d = dialog();
            if checkboxes > 0 {
                d = d.offering_dont_ask_again();
            }
            d.focus = start;
            d.handle_key(key(code));
            assert_eq!(d.focus, want, "{checkboxes} {start:?} {code:?}");
        }
        // Up/Down, j/k and Tab cycle checkboxes, then Yes, then No, wrapping.
        let mut d = dialog().checkbox("a", "A").checkbox("b", "B");
        for (code, want) in [
            (KeyCode::Down, Focus::Checkbox(0)),
            (KeyCode::Char('j'), Focus::Checkbox(1)),
            (KeyCode::Tab, Focus::Yes),
            (KeyCode::Up, Focus::Checkbox(1)),
            (KeyCode::Char('k'), Focus::Checkbox(0)),
            (KeyCode::BackTab, Focus::No),
        ] {
            d.handle_key(key(code));
            assert_eq!(d.focus, want, "{code:?}");
        }
    }

    #[test]
    fn modified_keys_never_answer_the_dialog() {
        let mut d = dialog();
        for (code, modifiers) in [
            (KeyCode::Char('y'), KeyModifiers::ALT),
            (KeyCode::Char('Y'), KeyModifiers::ALT),
            (KeyCode::Char('y'), KeyModifiers::CONTROL),
            (KeyCode::Enter, KeyModifiers::ALT),
        ] {
            let key = KeyEvent::new(code, modifiers);
            assert!(
                matches!(d.handle_key(key), DialogResult::Continue),
                "{code:?} {modifiers:?}"
            );
        }
        assert_eq!(d.focus, Focus::No);
        assert!(matches!(
            d.handle_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT)),
            DialogResult::Submit(())
        ));
    }

    #[test]
    fn confirmed_by_accepts_the_opening_hotkey() {
        // Opted in, either case confirms.
        let mut opted_in =
            ConfirmDialog::new("Confirm Delete", "Message", "trash_session").confirmed_by('d');
        for code in [KeyCode::Char('d'), KeyCode::Char('D')] {
            assert!(
                matches!(opted_in.handle_key(key(code)), DialogResult::Submit(())),
                "{code:?}"
            );
        }

        // A cancel key still wins over an opt-in confirm char.
        let mut cancel_wins =
            ConfirmDialog::new("Confirm Delete", "Message", "trash_session").confirmed_by('n');
        assert!(matches!(
            cancel_wins.handle_key(key(KeyCode::Char('n'))),
            DialogResult::Cancel
        ));

        // Without the opt-in, `d` is inert, so no stray keystroke fires an
        // unrelated confirm.
        assert!(matches!(
            ConfirmDialog::new("Quit", "Quit?", "quit").handle_key(key(KeyCode::Char('d'))),
            DialogResult::Continue
        ));
    }

    #[test]
    fn space_and_enter_toggle_only_the_focused_checkbox() {
        let mut d = dialog();
        d.handle_key(key(KeyCode::Char(' ')));
        assert!(!d.dont_ask_again(), "space is inert without the checkbox");

        // Space is inert until the checkbox is focused.
        let mut d = ConfirmDialog::new("Quit", "Quit?", "quit").offering_dont_ask_again();
        d.handle_key(key(KeyCode::Char(' ')));
        assert!(!d.dont_ask_again(), "space on No must not toggle");
        d.handle_key(key(KeyCode::Down));
        for want in [true, false, true] {
            d.handle_key(key(KeyCode::Char(' ')));
            assert_eq!(d.dont_ask_again(), want);
        }
        // Enter on a checkbox toggles rather than submitting.
        assert!(matches!(
            d.handle_key(key(KeyCode::Enter)),
            DialogResult::Continue
        ));
        assert!(!d.dont_ask_again());
        d.handle_key(key(KeyCode::Enter));

        // And it survives into the submit the caller reads it on.
        assert!(matches!(
            d.handle_key(key(KeyCode::Char('y'))),
            DialogResult::Submit(())
        ));
        assert!(d.dont_ask_again());

        // With several, Space toggles only the focused one.
        let mut d = dialog().checkbox("a", "A").checkbox("b", "B");
        d.handle_key(key(KeyCode::Up));
        d.handle_key(key(KeyCode::Up));
        d.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(d.checked_keys(), vec!["b"]);
    }

    #[test]
    fn a_blank_line_between_body_and_warning_grows_the_dialog_instead_of_clipping() {
        // The Empty Trash prompt appends a \n\n warning; the message must be
        // counted per logical line or the warning row is cut off.
        let body = "Delete this session? It cannot be undone.\n\nRemoving from \
                    aoe skips cleanup: worktrees and branches stay on disk.";
        let mut dialog = ConfirmDialog::new("Empty trash", body, "empty_trash");
        let (screen, _buf, _theme) = render_to(&mut dialog, 80, 24);

        assert!(
            screen.contains("skips cleanup"),
            "warning tail clipped:\n{screen}"
        );
        let warning_row = screen
            .lines()
            .position(|l| l.contains("skips cleanup"))
            .expect("warning tail row");
        let yes_row = screen
            .lines()
            .position(|l| l.contains("Yes"))
            .expect("yes button row");
        assert!(
            yes_row > warning_row,
            "buttons must sit below the warning line, not over it"
        );
    }

    #[test]
    fn small_confirm_pages_the_warning_without_moving_the_buttons() {
        let body =
            "Docker cannot keep this session's sandbox container while the session's folders \
                    change, so AoE left the folders as they are. To go on, AoE has to stop and \
                    remove the container. That deletes the files the session wrote outside its \
                    mounted folders, including anything installed in the container.";
        let mut d = ConfirmDialog::new("Remove Sandbox Container", body, "remove_container")
            .buttons("Remove", "Keep");
        let (first, _, _) = render_to(&mut d, 26, 18);
        assert!(first.contains("PgUp/PgDn"), "scroll hint missing:\n{first}");
        let buttons = (d.yes_button_area, d.no_button_area);
        assert!(first.contains("[Remove]") && first.contains("[Keep]"));
        assert!(!buttons.0.is_empty() && !buttons.1.is_empty());
        assert!(matches!(
            d.handle_key(key(KeyCode::PageDown)),
            DialogResult::Continue
        ));
        let (last, _, _) = render_to(&mut d, 26, 18);
        assert!(
            last.contains("installed in the") && last.contains("container."),
            "warning tail clipped:\n{last}"
        );
        assert_eq!((d.yes_button_area, d.no_button_area), buttons);
        assert!(matches!(
            d.handle_key(key(KeyCode::PageUp)),
            DialogResult::Continue
        ));
        assert_eq!(render_to(&mut d, 26, 18).0, first);
        d.handle_key(key(KeyCode::PageDown));
        let (large, _, _) = render_to(&mut d, 80, 24);
        assert!(!large.contains("PgUp/PgDn"));
        assert!(large.contains("Docker cannot keep") && large.contains("in the container."));
        assert_eq!(render_to(&mut d, 26, 18).0, first);
        assert!(matches!(
            d.handle_key(key(KeyCode::Enter)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn confirm_cannot_submit_when_no_message_row_fits() {
        let mut d = ConfirmDialog::new("Remove", "This permanently removes files.", "remove")
            .confirmed_by('r');
        render_to(&mut d, 80, 24);
        let old_yes = d.yes_button_area;
        let (screen, _, _) = render_to(&mut d, 26, 4);
        assert!(!screen.contains("permanently"), "{screen}");
        d.focus = Focus::Yes;
        for code in [KeyCode::Char('y'), KeyCode::Char('r'), KeyCode::Enter] {
            assert!(
                matches!(d.handle_key(key(code)), DialogResult::Continue),
                "{code:?}"
            );
        }
        assert!(screen.contains("Resize terminal"), "{screen}");
        assert!(d.yes_button_area.is_empty());
        assert!(d.handle_click(old_yes.x, old_yes.y).is_none());
        assert!(matches!(
            d.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        let (large, _, _) = render_to(&mut d, 80, 24);
        assert!(large.contains("permanently removes files"), "{large}");
        assert!(!large.contains("Resize terminal"));
        assert!(matches!(
            d.handle_click(d.yes_button_area.x, d.yes_button_area.y),
            Some(DialogResult::Submit(()))
        ));
        assert!(matches!(
            d.handle_key(key(KeyCode::Char('y'))),
            DialogResult::Submit(())
        ));
    }
}
