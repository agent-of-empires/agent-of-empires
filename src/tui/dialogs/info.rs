//! Info dialog.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::styles::Theme;

/// Which end of an overflowing message stays visible. `Top` by default; error
/// output puts its payload last and overrides to `Tail`.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollMode {
    #[default]
    Top,
    Tail,
}

pub struct InfoDialog {
    title: String,
    message: String,
    width: u16,
    height: u16,
    scroll_mode: ScrollMode,
    /// Rows scrolled past the top; `None` until a key moves it from `scroll_mode`'s end.
    scroll: Option<u16>,
    /// The overflow at the last render, which bounds `scroll`.
    max_scroll: u16,
    dialog_area: Rect,
    /// The `[OK]` button. A click anywhere dismisses, but the button takes
    /// the hover highlight so it reads as clickable.
    ok_button_area: Rect,
    hover: HoverState,
    /// Set by [`Self::requiring_read`]: dismissal waits until every row has been drawn.
    must_read: bool,
    /// Rows drawn so far at `seen_width`; a resize that rewraps the message starts over.
    seen: Vec<bool>,
    seen_width: usize,
    read: bool,
}

impl InfoDialog {
    pub fn new(title: &str, message: &str) -> Self {
        Self {
            title: title.to_string(),
            message: message.to_string(),
            width: 50,
            height: 9,
            scroll_mode: ScrollMode::Top,
            scroll: None,
            max_scroll: 0,
            dialog_area: Rect::default(),
            ok_button_area: Rect::default(),
            hover: HoverState::default(),
            must_read: false,
            seen: Vec::new(),
            seen_width: 0,
            read: false,
        }
    }

    /// For a notice that must not be dismissed unseen, as in a pane too short
    /// for it: a dismiss key scrolls to the first row not yet drawn instead,
    /// and closes only once every row has been on screen.
    pub fn requiring_read(mut self) -> Self {
        self.must_read = true;
        self
    }

    fn first_unread_row(&self) -> Option<u16> {
        if !self.must_read || self.read {
            return None;
        }
        let row = self.seen.iter().position(|seen| !seen).unwrap_or(0);
        Some(row as u16)
    }

    /// A dialog sized to fit `message` after wrapping, for content that would
    /// clip at the default 50x9. An over-tall message opens at its end, where
    /// error payloads sit, and scrolls back to its head.
    ///
    /// 96 wide, not 80: at a typical sidebar width a centered 80-wide dialog
    /// on a 150-column terminal lands its border exactly on the sidebar's, and
    /// the modal blends into the layout.
    pub fn sized_to_fit(title: &str, message: &str) -> Self {
        const WIDTH: u16 = 96;
        const MAX_HEIGHT: u16 = 35;
        // Borders, margin and the button row take 6 rows; one more is spare.
        let rows = wrap_to_width(message, WIDTH.saturating_sub(4) as usize).len() as u16;
        let height = rows.saturating_add(7).clamp(9, MAX_HEIGHT);
        Self::new(title, message)
            .with_size(WIDTH, height)
            .with_scroll_mode(ScrollMode::Tail)
    }

    /// Which end of an overflowing message stays visible.
    pub fn with_scroll_mode(mut self, mode: ScrollMode) -> Self {
        self.scroll_mode = mode;
        self
    }

    /// Read by the tick loop to pick an auto-dismiss path on a recovery edge.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Compared by the tick loop against the current `reload_failure_state`,
    /// so an open `Reload Failed` dialog refreshes only when the failing
    /// source set changes.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// A click anywhere inside dismisses, as any of Esc/Enter/Space does
    /// (a [`Self::requiring_read`] dialog only once read). `None` when the
    /// click landed outside the dialog area, so the caller can decide whether
    /// to swallow it anyway.
    pub fn handle_click(&self, col: u16, row: u16) -> Option<DialogResult<()>> {
        if !self
            .dialog_area
            .contains(ratatui::layout::Position::from((col, row)))
        {
            None
        } else if self.first_unread_row().is_some() {
            Some(DialogResult::Continue)
        } else {
            Some(DialogResult::Cancel)
        }
    }

    /// Highlight the `[OK]` button when the cursor is over it. A click
    /// anywhere still dismisses via `handle_click`; this only signals the
    /// call to action. Returns `true` when the highlight changed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.hover.update(col, row, &[self.ok_button_area])
    }

    /// Customize the dialog's footprint. Useful for long, multi-paragraph
    /// messages (e.g. the startup config-warning) that would clip at the
    /// default 50x9.
    pub fn with_size(mut self, width: u16, height: u16) -> Self {
        self.width = width;
        self.height = height;
        self
    }

    /// What Enter or a click on the dialog does: dismiss it, or for a
    /// [`Self::requiring_read`] dialog not yet read, scroll to the first row
    /// not yet drawn.
    pub fn acknowledge(&mut self) -> DialogResult<()> {
        match self.first_unread_row() {
            Some(row) => {
                self.scroll = Some(row.min(self.max_scroll));
                DialogResult::Continue
            }
            None => DialogResult::Cancel,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        let at = self.scroll_position();
        let to = match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char(' ') => return self.acknowledge(),
            KeyCode::Down | KeyCode::Char('j') => at.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
            KeyCode::PageDown => at.saturating_add(5),
            KeyCode::PageUp => at.saturating_sub(5),
            KeyCode::Home => 0,
            KeyCode::End => self.max_scroll,
            _ => return DialogResult::Continue,
        };
        self.scroll = Some(to.min(self.max_scroll));
        DialogResult::Continue
    }

    fn mark_seen(&mut self, rows: usize, text: Rect) {
        // With no text cells nothing is drawn, whatever the wrapped rows say.
        if text.is_empty() {
            return;
        }
        if self.seen_width != text.width as usize || self.seen.len() != rows {
            // Rewrapped rows are new rows: read again from the start.
            self.seen = vec![false; rows];
            self.seen_width = text.width as usize;
            self.scroll = None;
        }
        let start = (self.scroll_position() as usize).min(rows);
        let end = (start + text.height as usize).min(rows);
        self.seen[start..end].fill(true);
        self.read = self.seen.iter().all(|seen| *seen);
    }

    fn scroll_position(&self) -> u16 {
        let start = match self.scroll_mode {
            ScrollMode::Top => 0,
            ScrollMode::Tail => self.max_scroll,
        };
        self.scroll.unwrap_or(start).min(self.max_scroll)
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block =
            super::toned_dialog_block(format!(" {} ", self.title), theme.border, theme.title);
        // A message the set height would clip at the drawn width grows the dialog, up to `area`.
        // Borders, margin and the button row take 6 rows.
        let text_width = self.width.min(area.width).saturating_sub(4) as usize;
        let rows = wrap_to_width(&self.message, text_width).len() as u16;
        let height = self.height.max(rows.saturating_add(6));
        let (dialog_area, inner) =
            super::render_dialog_frame(frame, area, self.width, height, block);
        self.dialog_area = dialog_area;

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([Constraint::Min(1), Constraint::Length(2)])
            .split(inner);

        // Wrap to the *rendered* width (centered_rect may have clamped below the requested
        // size on small terminals) so the row count is exact. An overflowing message opens at
        // `scroll_mode`'s end and scrolls with the keys.
        let rows = wrap_to_width(&self.message, chunks[0].width as usize);
        self.max_scroll = (rows.len() as u16).saturating_sub(chunks[0].height);
        if self.must_read && !self.read {
            self.mark_seen(rows.len(), chunks[0]);
        }
        let message = Paragraph::new(rows.join("\n"))
            .style(Style::default().fg(theme.text))
            .scroll((self.scroll_position(), 0));
        frame.render_widget(message, chunks[0]);

        // OK button. Click is handled by the whole-dialog hit region in
        // `handle_click`; the rect is captured only so hover can
        // highlight the button as the call to action.
        let hint = if self.max_scroll > 0 {
            "  j/k scroll"
        } else {
            ""
        };
        let button = Line::from(vec![
            Span::styled("[OK]", Style::default().fg(theme.accent).bold()),
            Span::styled(hint, Style::default().fg(theme.dimmed)),
        ]);
        let button_area = chunks[1];
        const OK_WIDTH: u16 = 4; // "[OK]"
        let line_width = OK_WIDTH + hint.len() as u16; // centered with the hint as one line
        self.ok_button_area = if button_area.width >= line_width {
            let ok_x = button_area.x + (button_area.width - line_width) / 2;
            Rect::new(ok_x, button_area.y, OK_WIDTH, 1)
        } else {
            Rect::default()
        };
        frame.render_widget(
            Paragraph::new(button).alignment(Alignment::Center),
            button_area,
        );

        if let Some(rect) = self.hover.current_in(&[self.ok_button_area]) {
            paint_hover_bg(frame, rect, theme.selection);
        }
    }
}

/// Wrap `message` to `width` display columns: break at the last space on
/// the row when there is one, mid-word otherwise (long paths in stack
/// traces exceed any width). Every output row fits in `width`, so the row
/// count is exact for sizing and scroll math; leading whitespace
/// (stack-trace indentation) is preserved.
pub(super) fn wrap_to_width(message: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in message.lines() {
        let mut row = String::new();
        let mut row_w = 0usize;
        for ch in line.chars() {
            let w = ch.width().unwrap_or(0);
            if row_w + w > width && !row.is_empty() {
                // Prefer a word boundary; carry the partial word over.
                if let Some(pos) = row.rfind(' ') {
                    let carry = row.split_off(pos + 1);
                    rows.push(std::mem::take(&mut row));
                    row_w = carry.chars().filter_map(|c| c.width()).sum();
                    row = carry;
                } else {
                    rows.push(std::mem::take(&mut row));
                    row_w = 0;
                }
            }
            row.push(ch);
            row_w += w;
        }
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADVICE: &str = "The Daemon is v1.30.0, AoE is v1.31.0. It's from before your last aoe \
        upgrade and must restart to match. Your Sessions keep running in tmux.";

    fn screen(dialog: &mut InfoDialog, width: u16, height: u16) -> String {
        let theme = crate::tui::styles::load_theme("empire");
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| dialog.render(f, f.area(), &theme))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .map(|cell| buf[cell].symbol())
            .collect()
    }

    /// A narrow terminal wraps a message into more rows than the dialog was sized for.
    #[test]
    fn a_narrow_terminal_shows_the_whole_message() {
        for mut dialog in [
            InfoDialog::new("Live send failed", ADVICE),
            InfoDialog::sized_to_fit("Could not open Release board", ADVICE),
        ] {
            let screen = screen(&mut dialog, 30, 24);
            for word in ["Daemon", "restart", "tmux."] {
                assert!(screen.contains(word), "{}: {word}", dialog.title());
            }
        }
    }

    /// A refusal shows first and the advice after it a scroll away, however long the message.
    #[test]
    fn a_message_taller_than_the_window_scrolls() {
        // Past the 28 rows a dialog fits on any terminal.
        let detail = "detail\n".repeat(30);
        let message = format!("The plugin's program ended.\n{detail}\n{ADVICE}");
        let mut dialog = InfoDialog::sized_to_fit("Could not open Release board", &message)
            .with_scroll_mode(ScrollMode::Top);
        let first = screen(&mut dialog, 30, 12);
        assert!(first.contains("ended.") && first.contains("j/k"));
        assert!(!first.contains("tmux."));
        let end = KeyEvent::from(KeyCode::End);
        assert!(matches!(dialog.handle_key(end), DialogResult::Continue));
        assert!(screen(&mut dialog, 30, 12).contains("tmux."));
    }

    /// A notice that must be read survives dismiss keys until each row was on screen.
    #[test]
    fn a_notice_that_must_be_read_closes_only_after_every_row_was_drawn() {
        let enter = || KeyEvent::from(KeyCode::Enter);
        let notice = || {
            InfoDialog::sized_to_fit("Warning", ADVICE)
                .with_scroll_mode(ScrollMode::Top)
                .requiring_read()
        };
        let mut dialog = notice();
        assert!(matches!(dialog.handle_key(enter()), DialogResult::Continue));

        // Too short for any text: nothing can be read, so nothing closes it.
        screen(&mut dialog, 80, 4);
        assert!(matches!(dialog.handle_key(enter()), DialogResult::Continue));
        let inside = (dialog.dialog_area.x + 1, dialog.dialog_area.y + 1);
        assert!(matches!(
            dialog.handle_click(inside.0, inside.1),
            Some(DialogResult::Continue)
        ));

        // Tall enough for rows but with no text columns: still nothing read.
        for _ in 0..20 {
            screen(&mut dialog, 4, 24);
            assert!(matches!(dialog.handle_key(enter()), DialogResult::Continue));
        }

        // Two rows at a time: a click pages like Enter, through the rows not
        // yet shown.
        let first = screen(&mut dialog, 30, 8);
        assert!(first.contains("The Daemon") && !first.contains("tmux."));
        let inside = (dialog.dialog_area.x + 1, dialog.dialog_area.y + 1);
        assert!(dialog.handle_click(inside.0, inside.1).is_some());
        assert!(matches!(dialog.acknowledge(), DialogResult::Continue));
        assert!(!screen(&mut dialog, 30, 8).contains("The Daemon"));
        let mut presses = 0;
        while matches!(dialog.handle_key(enter()), DialogResult::Continue) {
            screen(&mut dialog, 30, 8);
            presses += 1;
            assert!(presses < 20, "the notice never became dismissible");
        }
        assert!(presses >= 1);

        // A resize that fits the whole notice makes it readable at once.
        let mut resized = notice();
        screen(&mut resized, 80, 4);
        assert!(matches!(
            resized.handle_key(enter()),
            DialogResult::Continue
        ));
        assert!(screen(&mut resized, 120, 30).contains("tmux."));
        assert!(matches!(resized.handle_key(enter()), DialogResult::Cancel));
    }
}
